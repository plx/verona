//! A new child of a resumed session starts like a child of a new session, and
//! a session that already has a preamble replays it (#1282). The preamble of a
//! child is for the model that the child starts on (#1294), and so is the
//! preamble of a session that a client starts on a server (#1329). A Claude agent with
//! `disallowedTools` loses only those and their guidance (#1328, #1383, #1403).

use super::catalog_resume::resume_and_send;
use super::search_epoch::{check, later_epochs};
use super::startup_instructions::{check as check_instructions, plant};
use super::{DEADLINE, Fixture, Mock, MockServer, ResponseTemplate, method, start_client, timeout};
use crate::chat::frame;
use crate::web_search::{completed, configure, search_tools};
use crate::{response_with, responses_reply, thinking_first};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf};
use tokio::process::Command;
use verona_core::api::Engine;
use verona_testkit::checkout::python;

/// The prompt that has a parent start a child and wait for it.
pub(super) const DELEGATE: &str = "Delegate the task.";
/// The task of a child that starts a child of its own.
const NEST: &str = "Delegate the rest.";
/// The task of the child that a test looks at.
pub(super) const TASK: &str = "Check the setup.";
/// The start of the instruction that `--output-schema` adds.
const INSTRUCTION: &str = "Your final response must be one JSON value";
/// The answer of a session that is not asked for JSON.
const DONE: &str = "Done.";
/// The answer to a request to correct [`DONE`].
const CORRECTED: &str = r#"{"count":42}"#;

pub(super) type Call = (&'static str, Value);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Wire {
    Anthropic,
    OpenAi,
    /// Chat Completions, which local servers use.
    Chat,
}

/// A request that a session sent.
pub(super) struct Sent {
    pub(super) wire: Wire,
    text: String,
    pub(super) body: Value,
}

impl Sent {
    fn new(request: &wiremock::Request) -> Self {
        let text = String::from_utf8(request.body.clone()).expect("UTF-8 request");
        let body = serde_json::from_str(&text).expect("JSON request");
        let wire = match request.url.path() {
            "/v1/messages" => Wire::Anthropic,
            "/v1/responses" => Wire::OpenAi,
            "/v1/chat/completions" => Wire::Chat,
            path => panic!("unexpected request to {path}"),
        };
        Self { wire, text, body }
    }

    /// The messages, on any wire.
    fn conversation(&self) -> &Vec<Value> {
        let field = match self.wire {
            Wire::Anthropic | Wire::Chat => "messages",
            Wire::OpenAi => "input",
        };
        self.body[field].as_array().expect("messages")
    }

    fn mentions(&self, prompt: &str) -> usize {
        let conversation = Value::from(self.conversation().clone()).to_string();
        conversation.matches(prompt).count()
    }

    /// Whether it asks for a corrected JSON value.
    fn is_correction(&self) -> bool {
        let last = self.conversation().last().expect("a message").to_string();
        last.contains("Return a corrected final JSON value")
    }

    /// The JSON Schema for the answer, on the Anthropic wire.
    fn schema(&self) -> &Value {
        &self.body["output_config"]["format"]["schema"]
    }

    /// Whether the child with [`TASK`] sent it.
    pub(super) fn is_child(&self) -> bool {
        self.mentions(TASK) > 0 && self.mentions(DELEGATE) + self.mentions(NEST) == 0
    }

    /// The result of each tool call so far, and whether it is an error.
    pub(super) fn results(&self) -> Vec<(String, bool)> {
        let items = self.conversation().iter();
        match self.wire {
            Wire::Anthropic => {}
            Wire::OpenAi => {
                return items
                    .filter(|item| item["type"] == "function_call_output")
                    .map(|item| (item["output"].to_string(), false))
                    .collect();
            }
            Wire::Chat => {
                return items
                    .filter(|message| message["role"] == "tool")
                    .map(|message| (message["content"].to_string(), false))
                    .collect();
            }
        }
        let blocks = self.conversation().iter();
        blocks
            .filter_map(|message| message["content"].as_array())
            .flatten()
            .filter(|block| block["type"] == "tool_result")
            .map(|block| (block["content"].to_string(), block["is_error"] == true))
            .collect()
    }

    fn tools(&self) -> Vec<&str> {
        let tools = self.body["tools"].as_array().expect("tools").iter();
        let names = tools.map(|tool| match self.wire {
            Wire::Anthropic | Wire::OpenAi => &tool["name"],
            Wire::Chat => &tool["function"]["name"],
        });
        names.filter_map(Value::as_str).collect()
    }

    /// The installed guide and the scoped way to load it travel together
    /// when the agent has both scope tools (#1403).
    fn check_skills(&self, allowed: bool) {
        let prefix = self.preamble().concat();
        assert_eq!(prefix.contains("guide: First guide."), allowed);
        assert_eq!(prefix.contains("Available capabilities:"), allowed);
        let mut tools = self.body["tools"].as_array().expect("tools").iter();
        let enter = tools.find_map(|tool| {
            let (tool, schema) = match self.wire {
                Wire::Anthropic => (tool, "input_schema"),
                Wire::OpenAi => (tool, "parameters"),
                Wire::Chat => (&tool["function"], "parameters"),
            };
            (tool["name"] == "scope_enter").then_some(&tool[schema]["properties"])
        });
        let properties = enter.expect("scope_enter");
        assert!(properties.get("goal").is_some());
        assert_eq!(properties.get("skill").is_some(), allowed);
    }

    /// The bytes of the tools and of each part of the system prompt.
    fn preamble(&self) -> Vec<String> {
        let fields: &[&str] = match self.wire {
            Wire::Anthropic => &["system", "tools"],
            Wire::OpenAi => &["instructions", "tools"],
            Wire::Chat => &["tools"],
        };
        let values = fields.iter().map(|field| {
            let name = format!("\"{field}\":");
            let (_, rest) = self.text.split_once(&name).expect("a preamble field");
            let mut values = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
            values.next().expect("a value").expect("JSON");
            rest[..values.byte_offset()].to_owned()
        });
        let mut parts: Vec<_> = values.collect();
        if self.wire != Wire::Anthropic {
            // `instructions` holds only the first block of the prompt.
            let items = self.conversation().iter();
            let blocks = items.take_while(|item| item["role"] == "system");
            parts.extend(blocks.map(Value::to_string));
        }
        parts
    }

    /// The preamble without the time at which it was assembled.
    fn undated_preamble(&self) -> String {
        let text = self.preamble().concat();
        // Only the prompt for a Claude model has these tags.
        let (start, end) = if text.contains("<date>") {
            ("<date>", "</date>")
        } else {
            ("- Date: ", "\\n")
        };
        let (before, rest) = text.split_once(start).expect("a date");
        let (_, after) = rest.split_once(end).expect("the end of the date");
        format!("{before}{after}")
    }

    /// The body without the time at which the preamble was assembled.
    fn undated(&self) -> Value {
        // Only the prompt for a Claude model has these tags.
        let (before, rest) = self.text.split_once("<date>").expect("a Claude prompt");
        let (_, after) = rest.split_once("</date>").expect("a Claude prompt");
        serde_json::from_str(&format!("{before}{after}")).expect("JSON request")
    }

    /// The next step of a session that has a child do `spawn` for each
    /// `prompt`.
    fn delegate(&self, prompt: &str, spawn: &Value) -> Option<Call> {
        let results = self.results();
        match &results[2 * (self.mentions(prompt) - 1)..] {
            [] => Some(("child_spawn", spawn.clone())),
            [(started, _)] => Some(("child_wait", json!({"task_id":task_id(started)}))),
            _ => None,
        }
    }

    /// Answers with `call`, or ends the turn, on the wire of this request.
    fn answer(&self, call: Option<Call>) -> ResponseTemplate {
        let id = format!("call-{}", self.results().len());
        if self.wire == Wire::Chat {
            let reply = match call {
                Some((tool, arguments)) => frame(
                    &json!({"tool_calls":[{"index":0,"id":id,"type":"function","function":{
                        "name":tool,"arguments":arguments.to_string()
                    }}]}),
                    Some("tool_calls"),
                ),
                None => frame(&json!({"content":DONE}), Some("stop")),
            };
            return ResponseTemplate::new(200)
                .set_body_raw(reply + "data: [DONE]\n\n", "text/event-stream");
        }
        if self.wire == Wire::OpenAi {
            return responses_reply(&match call {
                Some((tool, arguments)) => json!({
                    "type":"function_call","id":format!("fc_{id}"),"call_id":id,"name":tool,
                    "arguments":arguments.to_string(),"status":"completed"
                }),
                None => json!({
                    "type":"message","id":"msg_done","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":DONE,"annotations":[]}]
                }),
            });
        }
        let mut reply = if let Some((tool, arguments)) = call {
            response_with(
                &json!({"type":"tool_use","id":id,"name":tool,"input":{}}),
                &json!({"type":"input_json_delta","partial_json":arguments.to_string()}),
                "tool_use",
            )
        } else {
            let corrected = self.is_correction();
            let text = if corrected { CORRECTED } else { DONE };
            response_with(
                &json!({"type":"text","text":""}),
                &json!({"type":"text_delta","text":text}),
                "end_turn",
            )
        };
        if !self.is_child() {
            // Anthropic refuses thinking that follows another preamble.
            let (valid, signature) = check(&self.body);
            if !valid {
                return ResponseTemplate::new(400);
            }
            reply = thinking_first(&reply, &signature);
        }
        ResponseTemplate::new(200).set_body_raw(reply, "text/event-stream")
    }
}

/// The task id in the result of `child_spawn`.
fn task_id(started: &str) -> String {
    let text = started.replace('\\', "");
    let (_, id) = text.split_once(r#""task_id":""#).expect("task id");
    let (id, _) = id.split_once('"').expect("end of the task id");
    id.to_owned()
}

/// A provider for each wire. A session delegates when its prompt says so,
/// with the arguments `spawn`. The child makes the calls in `steps`.
async fn provider(spawn: Value, steps: Vec<Call>) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(move |request: &wiremock::Request| {
            let sent = Sent::new(request);
            let call = if sent.mentions(DELEGATE) > 0 {
                sent.delegate(DELEGATE, &spawn)
            } else if sent.mentions(NEST) > 0 {
                sent.delegate(NEST, &json!({"task":TASK}))
            } else if sent.is_child() {
                steps.get(sent.results().len()).cloned()
            } else {
                None
            };
            sent.answer(call)
        })
        .mount(&server)
        .await;
    server
}

/// The commands that can start a child.
#[derive(Debug, Clone, Copy)]
pub(super) enum Start<'a> {
    Run,
    /// `verona run` with these arguments.
    With(&'a [&'a str]),
    Resume(&'a str),
    /// `verona serve`, and how many answers the turn takes.
    Serve(&'a str, usize),
}

pub(super) struct Project {
    pub(super) fixture: Fixture,
    server: MockServer,
    /// Leave out the key for Anthropic.
    pub(super) without_anthropic: bool,
}

impl Project {
    pub(super) async fn new(spawn: Value, steps: Vec<Call>) -> Self {
        Self {
            fixture: Fixture::new(),
            server: provider(spawn, steps).await,
            without_anthropic: false,
        }
    }

    pub(super) fn write(&self, file: &str, text: impl AsRef<[u8]>) {
        let file = self.fixture.root.join(file);
        std::fs::create_dir_all(file.parent().expect("a directory")).expect("create directory");
        std::fs::write(file, text).expect("write fixture");
    }

    fn command(&self, subcommand: &str) -> Command {
        let url = self.server.uri();
        let mut command = self.fixture.subcommand(&url, subcommand);
        command
            .env("SHELL", "/bin/sh")
            .env("OPENAI_API_KEY", "fixture-only-key")
            .env("OPENAI_BASE_URL", format!("{url}/v1"));
        if self.without_anthropic {
            command.env_remove("ANTHROPIC_API_KEY");
        }
        command
    }

    /// Has a session answer `prompt`. Returns its id and what it and its
    /// children sent.
    pub(super) async fn send(&self, start: Start<'_>, prompt: &str) -> (String, Vec<Sent>) {
        let earlier = self.sent().await.len();
        let session = match start {
            Start::Run | Start::With(_) => {
                let mut run = self.command("run");
                run.args([prompt, "-o", "json", "--permission-mode", "accept-edits"]);
                if let Start::With(arguments) = start {
                    run.args(arguments);
                }
                let result = completed(&run.output().await.expect("run"));
                result["session"].as_str().expect("session id").to_owned()
            }
            Start::Resume(session) => {
                let mut resume = self.command("sessions");
                resume.args(["resume", session, "--prompt", prompt, "--json"]);
                completed(&resume.output().await.expect("resume"));
                session.to_owned()
            }
            Start::Serve(session, answers) => {
                let content = json!([{"kind":"text","text":prompt}]);
                resume_and_send(
                    &self.fixture,
                    self.command("serve"),
                    session,
                    content,
                    answers,
                )
                .await;
                session.to_owned()
            }
        };
        (session, self.sent().await.split_off(earlier))
    }

    /// Has one server start a session with each of these `controls`. Returns the
    /// request that each session sends for its first message.
    async fn serve_new(&self, controls: &[&Value]) -> Vec<Sent> {
        let earlier = self.sent().await.len();
        let (mut server, mut client) = start_client(&mut self.command("serve"));
        client.initialize().await;
        for (index, controls) in controls.iter().enumerate() {
            // A repeated id would open the session of an earlier server.
            let id = format!("start-{}", earlier + index);
            let start = json!({"command_id":id,"controls":controls});
            client.send(2, "session/start_session", start).await;
            let session = client.until(|n| n["id"] == 2).await["result"]["session"].clone();
            let subscribe = json!({"session":session});
            client.send(3, "session/subscribe", subscribe).await;
            client.until(|n| n["id"] == 3).await;
            let content = json!([{"kind":"text","text":"Hello."}]);
            let ask = json!({"command_id":"ask","session":session,"content":content});
            client.send(4, "session/send_message", ask).await;
            client
                .until(|n| {
                    n["params"]["session"] == session
                        && n["params"]["event"]["type"] == "invocation_finished"
                })
                .await;
        }
        drop(client);
        let status = timeout(DEADLINE, server.wait()).await.expect("exits");
        assert!(status.expect("wait for the server").success());
        let sent = self.sent().await.split_off(earlier);
        assert_eq!(sent.len(), controls.len());
        sent
    }

    async fn sent(&self) -> Vec<Sent> {
        let requests = self.server.received_requests().await.expect("requests");
        requests.iter().map(Sent::new).collect()
    }

    /// The child that `session` started last.
    fn child(&self, session: &str) -> String {
        let events = crate::session_events(&self.fixture, session);
        let mut children = events
            .iter()
            .filter_map(|event| event.data["child_session_id"].as_str());
        children.next_back().expect("a child session").to_owned()
    }
}

/// The user settings of a session that starts today. The default permission
/// mode is wider than the mode of each parent.
const CURRENT: &str = "
    web_search.hosted = true
    [permissions]
    default_mode = 'bypass'
    approval_timeout_ms = 200
    deny = ['Edit(private/**)']
    allow = ['mcp__local__echo']
    [[permissions.rules]]
    effect = 'allow'
    tool = { glob = 'child_*' }
    [providers.anthropic.roles]
    main.model = 'claude-opus-5-6'
    child.model = 'claude-sonnet-5-6'
";

/// The settings when a session on OpenAI started.
const ON_OPENAI: &str = "
    web_search.hosted = true
    providers.priority.global = ['openai']
    providers.openai.roles.main.model = 'gpt-6.2-astra'
";

/// The settings when a session started that had other edit tools.
const ON_ANTHROPIC: &str = "
    web_search.hosted = true
    editing.families.claude-sonnet = 'patch'
    providers.anthropic.roles.main.model = 'claude-sonnet-5-5'
";

/// Adds an MCP server to the checkout, which has to be trusted.
fn add_mcp_server(project: &Project) {
    add_mcp_fixture(project, "server.py", "legacy");
}

/// Adds the MCP server `script`, one of the fixtures of `verona-mcp`, in `mode`.
fn add_mcp_fixture(project: &Project, script: &str, mode: &str) {
    let fixtures = PathBuf::from(verona_testkit::package_path!(
        "../verona-mcp/tests/fixtures"
    ));
    let server = json!({"command":python(),"args":[fixtures.join(script),mode]});
    project.write(
        ".mcp.json",
        json!({"mcpServers":{"local":server}}).to_string(),
    );
}

/// Writes the files that a session which starts today reads. The server and
/// the hook need a trusted checkout.
fn upgrade(project: &Project) {
    configure(&project.fixture, CURRENT);
    project.write("AGENTS.md", "Follow the current instructions.");
    let skill = "---\nname: guide\ndescription: Current guide.\n---\nGuide.";
    project.write(".verona/skills/guide/SKILL.md", skill);
    add_mcp_server(project);
    let hook = json!({"type":"command","command":"echo hooked >&2; exit 2"});
    project.write(
        ".claude/settings.json",
        json!({"hooks":{"PreToolUse":[{"matcher":"^glob$","hooks":[hook]}]}}).to_string(),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_starts_the_same_under_run_resume_and_serve() {
    for (older, trusted) in [(ON_OPENAI, true), (ON_ANTHROPIC, false)] {
        let steps = vec![
            ("write", json!({"path":"allowed","content":"text"})),
            ("write", json!({"path":"private/denied","content":"text"})),
            ("glob", json!({"pattern":"*.md"})),
            ("mcp__local__echo", json!({"value":1})),
            ("shell", json!({"command":"echo ran > shell-effect"})),
        ];
        let project = Project::new(json!({"task":TASK}), steps).await;
        configure(&project.fixture, older);
        let (resumed, first) = project.send(Start::Run, "Hello.").await;
        let (served, second) = project.send(Start::Run, "Hello.").await;
        upgrade(&project);
        if trusted {
            let trust = project.command("trust").arg("--yes").output().await;
            assert!(trust.expect("trust").status.success());
        }

        let mut children = Vec::new();
        for (start, original) in [
            (Start::Run, None),
            (Start::Resume(&resumed), Some(first)),
            (Start::Serve(&served, 1), Some(second)),
        ] {
            let case = format!("{start:?}, trusted: {trusted}");
            let (session, sent) = project.send(start, DELEGATE).await;
            let (child, parent): (Vec<_>, Vec<_>) = sent.into_iter().partition(Sent::is_child);
            assert_eq!(parent.len(), 3, "{case}");
            if let Some(original) = original {
                // A new session has `edit` instead.
                assert!(original[0].tools().contains(&"apply_patch"), "{case}");
                assert_eq!(search_tools(&original[0].body).len(), 1, "{case}");
                let preamble = original[0].preamble();
                assert!(preamble.concat().contains("fixture greeting"), "{case}");
                for request in &parent {
                    assert_eq!(request.preamble(), preamble, "{case}");
                }
                assert_eq!(later_epochs(&project.fixture, &session), [], "{case}");
            }

            // The child has the mode of its parent, not the wider default, so
            // nobody approves the command.
            let [.., last] = &child[..] else {
                panic!("the child sent nothing, {case}");
            };
            let errors: Vec<_> = last.results().iter().map(|(_, error)| *error).collect();
            assert_eq!(errors, [false, true, trusted, !trusted, true], "{case}");
            assert!(!project.fixture.root.join("shell-effect").exists());
            assert!(project.fixture.root.join("allowed").exists(), "{case}");
            std::fs::remove_file(project.fixture.root.join("allowed")).expect("reset");
            children.push((project.child(&session), child));
        }

        let [(_, run), (existing, resume), (_, serve)] = &children[..] else {
            panic!("three children");
        };
        let system = run[0].body["system"].to_string();
        for part in ["You are Verona", "current instructions", "Current guide"] {
            assert!(system.contains(part), "{system}");
        }
        let tools = run[0].tools();
        for tool in ["read", "edit", "write", "shell", "grep", "load_skill"] {
            assert!(tools.contains(&tool), "{tools:?}");
        }
        assert_eq!(tools.contains(&"mcp__local__echo"), trusted, "{tools:?}");
        assert_eq!(search_tools(&run[0].body).len(), 1);
        // A server asks its client before it denies the last call, so only
        // the requests before that are the same.
        let undated = |child: &[Sent]| -> Vec<_> { child[..5].iter().map(Sent::undated).collect() };
        assert_eq!(undated(resume), undated(run), "trusted: {trusted}");
        assert_eq!(undated(serve), undated(run), "trusted: {trusted}");

        project.write("AGENTS.md", "Follow the later instructions.");
        let (_, again) = project.send(Start::Resume(existing), "Go on.").await;
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].preamble(), resume[0].preamble());
    }
}

/// Also when the parent recorded its own instructions before the files changed.
#[tokio::test(flavor = "multi_thread")]
async fn a_child_goes_without_files_that_read_could_not_show_unasked() {
    let project = Project::new(json!({"task":TASK}), vec![]).await;
    let allow = "[[permissions.rules]]\neffect = 'allow'\ntool = { glob = 'child_*' }\n";
    configure(&project.fixture, allow);
    let (resumed, _) = project.send(Start::Run, "Hello.").await;
    let outside = tempfile::tempdir().expect("create a directory");
    plant(&project.fixture.root, outside.path());
    for start in [Start::Run, Start::Resume(&resumed)] {
        let (_, sent) = project.send(start, DELEGATE).await;
        let child = sent.iter().find(|sent| sent.is_child()).expect("a child");
        check_instructions(&child.body);
    }
}

/// The end of a child's turn is a `Stop` too (#1382).
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_stop_script_costs_neither_a_session_nor_its_child_a_turn() {
    for (arguments, extra) in [
        (json!(["missing-stop-hook.py"]), 0),
        (json!(["-c", "import sys; sys.exit(2)"]), 1),
    ] {
        let project = Project::new(json!({"task":TASK}), vec![]).await;
        configure(&project.fixture, CURRENT);
        let hook = json!({"type":"command","command":python(),"args":arguments});
        project.write(
            "user/.claude/settings.json",
            json!({"hooks":{"Stop":[{"hooks":[hook]}]}}).to_string(),
        );
        let (_, sent) = project.send(Start::Run, DELEGATE).await;
        let (child, parent): (Vec<_>, Vec<_>) = sent.into_iter().partition(Sent::is_child);
        // The parent starts the child, waits for it and answers.
        assert_eq!(child.len(), 1 + extra, "{arguments}");
        assert_eq!(parent.len(), 3 + extra, "{arguments}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_resumes_when_no_provider_can_serve_a_new_one() {
    let project = Project::new(json!({}), vec![]).await;
    configure(&project.fixture, ON_OPENAI);
    let (session, _) = project.send(Start::Run, "Hello.").await;
    configure(
        &project.fixture,
        "providers.priority.global = ['anthropic']",
    );
    let command = |subcommand: &str| {
        let mut command = project.command(subcommand);
        command.env_remove("ANTHROPIC_API_KEY");
        command
    };
    let new = command("run").arg("Hello.").output().await.expect("run");
    assert!(!new.status.success(), "{new:?}");
    let mut resume = command("sessions");
    resume.args(["resume", &session, "--prompt", "Go on.", "--json"]);
    completed(&resume.output().await.expect("resume"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_of_a_child_gets_the_tools_that_its_parent_may_pass_on() {
    let project = Project::new(json!({"task":NEST,"agent":"nester"}), vec![]).await;
    let agent =
        "---\ndescription: Delegate\ntools: [read, child_spawn, child_wait]\n---\nDelegate.";
    project.write(".verona/agents/nester.md", agent);
    configure(&project.fixture, ON_ANTHROPIC);
    let (resumed, _) = project.send(Start::Run, "Hello.").await;
    let (served, _) = project.send(Start::Run, "Hello.").await;
    upgrade(&project);

    let (session, run) = project.send(Start::Run, DELEGATE).await;
    let (_, resume) = project.send(Start::Resume(&resumed), DELEGATE).await;
    let (_, serve) = project.send(Start::Serve(&served, 1), DELEGATE).await;
    // The first child of the new session is resumed on its own.
    let child = project.child(&session);
    let (_, resumed_child) = project.send(Start::Resume(&child), NEST).await;

    let last = |sent: &[Sent]| {
        let children: Vec<_> = sent.iter().filter(|sent| sent.is_child()).collect();
        assert_eq!(children.len(), 1);
        children[0].undated()
    };
    let new = last(&run);
    assert!(!new["system"].to_string().contains("Current guide."));
    let tools = new["tools"].as_array().expect("tools").iter();
    let tools: Vec<_> = tools.map(|tool| &tool["name"]).collect();
    assert_eq!(tools, ["read", "child_spawn", "child_wait"]);
    for (case, sent) in [
        ("resume", resume),
        ("serve", serve),
        ("child", resumed_child),
    ] {
        assert_eq!(last(&sent), new, "{case}");
    }
}

/// `--output-schema` is for the session that the command starts (#1292).
#[tokio::test(flavor = "multi_thread")]
async fn an_output_schema_applies_to_no_child_or_grandchild() {
    let schema = json!({
        "type":"object","properties":{"count":{"type":"integer"}},
        "required":["count"],"additionalProperties":false
    });
    let project = Project::new(json!({"task":NEST}), vec![]).await;
    configure(&project.fixture, CURRENT);
    project.write("schema.json", schema.to_string());
    let start = Start::With(&["--output-schema", "schema.json"]);
    let (resumed, _) = project.send(start, "Hello.").await;
    let (served, _) = project.send(start, "Hello.").await;

    for start in [start, Start::Resume(&resumed), Start::Serve(&served, 2)] {
        let (_, sent) = project.send(start, DELEGATE).await;
        let (parent, children): (Vec<_>, Vec<_>) = sent
            .into_iter()
            .partition(|sent| sent.mentions(DELEGATE) > 0);

        // The child spawns the grandchild, waits for it and answers.
        let grandchild = children.iter().filter(|sent| sent.is_child()).count();
        assert_eq!((children.len(), grandchild), (4, 1), "{start:?}");
        for request in &children {
            assert_eq!(request.schema(), &Value::Null, "{start:?}");
            assert!(!request.preamble().concat().contains(INSTRUCTION));
        }

        // The parent gets the plain text, and its own plain text is refused.
        let [spawn, _, answer, correction] = &parent[..] else {
            panic!("{} requests, {start:?}", parent.len());
        };
        for request in &parent {
            assert_eq!(request.schema(), &schema, "{start:?}");
            assert_eq!(request.preamble(), spawn.preamble(), "{start:?}");
        }
        assert!(spawn.preamble().concat().contains(INSTRUCTION));
        let (result, failed) = &answer.results()[1];
        assert!(result.contains(DONE) && !failed, "{start:?}: {result}");
        assert!(correction.is_correction(), "{start:?}");
    }
}

/// A local server, on whose model Verona defers some tools, because its window
/// is so small.
const LOCAL: &str = "lab";

impl Project {
    /// Puts `main` and `child` on the models of these providers. Each message
    /// to a session then changes what the preamble of a new session is built
    /// from.
    fn split(&self, main: &str, child: &str) {
        let settings = format!(
            "
            [[permissions.rules]]
            effect = 'allow'
            tool = {{ glob = 'child_*' }}
            [providers.priority]
            global = ['{main}']
            roles.child = ['{child}']
            [providers.anthropic.roles]
            main.model = 'claude-opus-5-6'
            child.model = 'claude-opus-5-6'
            [providers.openai.roles]
            main.model = 'gpt-6.2-astra'
            child.model = 'gpt-6.2-astra'
            [providers.lab.roles]
            main = {{ model = 'demo', params.max_output_tokens = 512 }}
            child = {{ model = 'demo', params.max_output_tokens = 512 }}
            [chat_completions.lab]
            base_url = '{}/v1'
            profile = 'ollama'
            auth = 'none'
            models.demo = {{ context_window = 16384, tools = true }}
            [[hooks.handlers]]
            name = 'change'
            point = 'user_message'
            type = 'command'
            command = 'rm -r AGENTS.md .verona && git symbolic-ref HEAD refs/heads/later'
            timeout_secs = 30",
            self.server.uri()
        );
        configure(&self.fixture, &settings);
    }

    /// Undoes the changes that a message made.
    fn restore(&self) {
        self.write("AGENTS.md", "Follow the first instructions.");
        let skill = "---\nname: guide\ndescription: First guide.\n---\nGuide.";
        self.write(".verona/skills/guide/SKILL.md", skill);
        self.git(&["symbolic-ref", "HEAD", "refs/heads/first"]);
    }

    fn git(&self, arguments: &[&str]) {
        let mut git = std::process::Command::new("git");
        let git = git.args(arguments).current_dir(&self.fixture.root);
        assert!(git.status().expect("run git").success(), "{arguments:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_gets_the_prompt_for_its_own_model() {
    for (main, child) in [
        ("openai", "anthropic"),
        ("anthropic", LOCAL),
        (LOCAL, "openai"),
    ] {
        // The child starts a child of its own, in the same role.
        let project = Project::new(json!({"task":NEST}), vec![]).await;
        project.git(&["init", "--quiet"]);
        project.write(".gitignore", "/home/");
        project.split(main, child);
        // What a new session on either model gets.
        let mut sessions = Vec::new();
        let mut prompts = Vec::new();
        for role in ["main", "main", "child"] {
            project.restore();
            let start = Start::With(&["--role", role]);
            let (session, sent) = project.send(start, "Hello.").await;
            let prompt = sent[0].undated_preamble();
            for part in ["first instructions", "First guide."] {
                assert!(prompt.contains(part), "{prompt}");
            }
            let branch = ["- Git branch: first", "<branch>first"];
            assert!(branch.iter().any(|b| prompt.contains(b)), "{prompt}");
            sessions.push(session);
            prompts.push(prompt);
        }

        for start in [
            Start::Run,
            Start::Resume(&sessions[0]),
            Start::Serve(&sessions[1], 1),
        ] {
            let case = format!("{main}, {child}, {start:?}");
            project.restore();
            let (_, sent) = project.send(start, DELEGATE).await;
            let (parent, children): (Vec<_>, Vec<_>) = sent
                .into_iter()
                .partition(|sent| sent.mentions(DELEGATE) > 0);
            // The child spawns the grandchild, waits for it and answers.
            assert_eq!((parent.len(), children.len()), (3, 4), "{case}");
            assert!(!project.fixture.root.join("AGENTS.md").exists(), "{case}");
            for request in &parent {
                assert_eq!(request.undated_preamble(), prompts[0], "{case}");
            }
            for request in &children {
                assert_eq!(request.undated_preamble(), prompts[2], "{case}");
                // The provider's cache needs the same date too.
                assert_eq!(request.preamble(), children[0].preamble(), "{case}");
                let tools = request.tools();
                assert_eq!(tools.contains(&"grep"), child != LOCAL, "{case}");
                assert_eq!(tools.contains(&"tool_search"), child == LOCAL, "{case}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_child_on_a_model_chosen_for_its_parent_gets_the_prompt_for_that_model() {
    let project = Project::new(json!({"task":TASK,"role":"main"}), vec![]).await;
    configure(&project.fixture, CURRENT);
    let start = Start::With(&["--model", "gpt-6.2-astra"]);
    let (resumed, _) = project.send(start, "Hello.").await;
    let (served, _) = project.send(start, "Hello.").await;
    // A new session in `main` is on a Claude model.
    for start in [start, Start::Resume(&resumed), Start::Serve(&served, 1)] {
        let (_, sent) = project.send(start, DELEGATE).await;
        let (child, parent): (Vec<_>, Vec<_>) = sent.into_iter().partition(Sent::is_child);
        assert_eq!((parent.len(), child.len()), (3, 1), "{start:?}");
        assert_eq!(child[0].body["model"], "gpt-6.2-astra", "{start:?}");
        let prompt = child[0].undated_preamble();
        assert_eq!(prompt, parent[0].undated_preamble(), "{start:?}");
    }
}

/// The client of a server can choose the model of a session that it starts.
#[tokio::test(flavor = "multi_thread")]
async fn a_served_session_gets_the_prompt_for_the_model_that_its_client_chose() {
    let project = Project::new(json!({}), vec![]).await;
    project.git(&["init", "--quiet"]);
    project.write(".gitignore", "/home/");
    // What `verona run` sends on the model of each provider.
    let mut prompts = BTreeMap::new();
    for provider in ["anthropic", "openai", LOCAL] {
        project.split(provider, provider);
        project.restore();
        let (_, sent) = project.send(Start::Run, "Hello.").await;
        prompts.insert(provider, sent[0].undated_preamble());
    }

    let none = json!([]);
    let role = json!([{"kind":"role","role":"child"}]);
    let pin = |provider, model| json!([{"kind":"model_override","role":"main","provider":provider,"model":model}]);
    let claude = pin("anthropic", "claude-opus-5-6");
    let gpt = pin("openai", "gpt-6.2-astra");
    let local = pin(LOCAL, "demo");
    for (main, child) in [("anthropic", LOCAL), (LOCAL, "openai")] {
        project.split(main, child);
        project.restore();
        let starts = [
            (&none, main),
            (&role, child),
            (&claude, "anthropic"),
            (&gpt, "openai"),
            (&local, LOCAL),
            (&none, main),
        ];
        let sent = project
            .serve_new(&starts.map(|(controls, _)| controls))
            .await;
        let mut sent_by = BTreeMap::new();
        for ((controls, provider), sent) in starts.into_iter().zip(sent) {
            let case = format!("{main}, {controls}");
            assert_eq!(sent.undated_preamble(), prompts[provider], "{case}");
            let tools = sent.tools();
            assert_eq!(tools.contains(&"grep"), provider != LOCAL, "{case}");
            assert_eq!(tools.contains(&"tool_search"), provider == LOCAL, "{case}");
            // The provider's cache needs the same date too.
            let first = sent_by.entry(provider).or_insert_with(|| sent.preamble());
            assert_eq!(sent.preamble(), *first, "{case}");
        }
    }
}

/// The steps of a child that calls `grep`, loads it and calls it again.
fn use_grep() -> Vec<Call> {
    let pattern = json!({"pattern":"needle"});
    vec![
        ("grep", pattern.clone()),
        ("tool_search", json!({"query":"grep"})),
        ("call_tool", json!({"name":"grep","arguments":pattern})),
    ]
}

/// A profile that limits a child to `tools` limits what the prompt describes
/// too. The model of the child decides which of these it loads first (#1330).
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_gets_only_the_tools_that_its_profile_lists_on_any_model() {
    let mut steps = use_grep();
    steps.extend([
        ("tool_search", json!({"query":"web_fetch"})),
        (
            "call_tool",
            json!({"name":"web_fetch","arguments":{"url":"https://example.com"}}),
        ),
    ]);
    for (agent, tools) in [
        ("reader", "read, grep"),
        ("searcher", "read, grep, tool_search, call_tool"),
    ] {
        let spawn = json!({"task":TASK,"agent":agent});
        let project = Project::new(spawn, steps.clone()).await;
        project.git(&["init", "--quiet"]);
        project.write(".gitignore", "/home/");
        project.write("notes", "needle");
        let profile = format!("---\ndescription: Search\ntools: [{tools}]\n---\nSearch.");
        let mut prompts = BTreeMap::new();
        for (main, child) in [
            ("anthropic", "anthropic"),
            (LOCAL, "anthropic"),
            ("anthropic", LOCAL),
            (LOCAL, LOCAL),
        ] {
            let case = format!("{agent}, {main}, {child}");
            project.split(main, child);
            project.restore();
            project.write(&format!(".verona/agents/{agent}.md"), &profile);
            let (session, sent) = project.send(Start::Run, DELEGATE).await;
            let (children, parent): (Vec<_>, Vec<_>) = sent.into_iter().partition(Sent::is_child);
            let [first, .., last] = &children[..] else {
                panic!("{} requests, {case}", children.len());
            };
            let deferred = child == LOCAL;
            let expected: &[&str] = if deferred {
                &["read", "tool_search", "call_tool"]
            } else {
                &["grep", "read"]
            };
            assert_eq!(first.tools(), expected, "{case}");
            let prompt = first.undated_preamble();
            for tool in parent[0].tools() {
                let named = tool.contains('_') && prompt.contains(tool);
                let described = named || prompt.contains(&format!("## {tool}\\n"));
                assert!(expected.contains(&tool) || !described, "{tool}, {case}");
            }
            assert_eq!(prompt.contains("tool_search"), deferred, "{case}");

            let results = last.results();
            let results: Vec<_> = results.iter().map(|(text, _)| text.as_str()).collect();
            let [direct, search, loaded, other_search, other] = results[..] else {
                panic!("{} results, {case}", results.len());
            };
            assert_eq!(direct.contains("notes"), !deferred, "{case}: {direct}");
            assert_eq!(loaded.contains("notes"), deferred, "{case}: {loaded}");
            if deferred {
                assert!(direct.contains("has not been loaded"), "{case}: {direct}");
                assert!(search.contains("Loaded tools: grep"), "{case}: {search}");
                assert!(
                    other_search.contains("No matching"),
                    "{case}: {other_search}"
                );
                assert!(
                    other.contains("requires a deferred tool"),
                    "{case}: {other}"
                );
            }

            // The model of the parent makes no difference.
            let same = prompts.entry(child).or_insert_with(|| prompt.clone());
            assert_eq!(prompt, *same, "{case}");
            if deferred {
                let child = project.child(&session);
                let (_, again) = project.send(Start::Resume(&child), "Go on.").await;
                assert_eq!(again[0].preamble(), first.preamble(), "{case}");
            }
        }
    }
}

/// The window in the example of `docs/roles.md` has no room for the definitions
/// of all these tools.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_lists_most_tools_works_on_a_window_of_8192_tokens() {
    let inline = [
        "ask_user",
        "edit",
        "multi_edit",
        "read",
        "submit_plan",
        "update_plan",
        "read_spill",
        "load_skill",
    ];
    let deferred = [
        "glob",
        "grep",
        "list",
        "shell",
        "view_image",
        "web_fetch",
        "write",
    ];
    let tools = [&inline[..], &deferred].concat().join(", ");
    let profile = format!("---\ndescription: Work\ntools: [{tools}]\n---\nWork.");
    let project = Project::new(json!({"task":TASK,"agent":"worker"}), use_grep()).await;
    project.git(&["init", "--quiet"]);
    project.write("notes", "needle");
    for main in ["anthropic", LOCAL] {
        project.split(main, LOCAL);
        project.restore();
        project.write(".verona/agents/worker.md", &profile);
        let window = "chat_completions.lab.models.demo.context_window=8192";
        let (_, sent) = project.send(Start::With(&["-c", window]), DELEGATE).await;
        let (children, parent): (Vec<_>, Vec<_>) = sent.into_iter().partition(Sent::is_child);
        let [first, .., last] = &children[..] else {
            panic!("{} requests, {main}", children.len());
        };
        let expected = [&inline[..], &["tool_search", "call_tool"]].concat();
        assert_eq!(first.tools(), expected, "{main}");
        let (found, _) = &last.results()[2];
        assert!(found.contains("notes"), "{main}: {found}");
        let (result, _) = &parent.last().expect("a request").results()[1];
        assert!(result.contains(DONE), "{main}: {result}");
    }
}

/// On a small window, Verona holds back every MCP tool. A child can load the one
/// on its list, and no other tool of that server (#1330).
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_loads_a_listed_mcp_tool_on_a_small_window() {
    let echo = json!({"name":"mcp__local__echo","arguments":{"value":1}});
    let steps = vec![
        ("tool_search", json!({"query":"mcp__local__"})),
        ("call_tool", echo),
    ];
    let project = Project::new(json!({"task":TASK,"agent":"caller"}), steps).await;
    project.git(&["init", "--quiet"]);
    add_mcp_server(&project);
    let trust = project.command("trust").arg("--yes").output().await;
    assert!(trust.expect("trust").status.success());
    let profile = "---\ndescription: Call\ntools: [read, mcp__local__echo]\n---\nCall.";
    let allow = Start::With(&["-c", "permissions.allow=['mcp__local__echo']"]);
    for (child, expected) in [
        ("anthropic", &["read", "mcp__local__echo"][..]),
        (LOCAL, &["read", "tool_search", "call_tool"]),
    ] {
        project.split("anthropic", child);
        project.restore();
        project.write(".verona/agents/caller.md", profile);
        let (_, sent) = project.send(allow, DELEGATE).await;
        let sent: Vec<_> = sent.iter().filter(|sent| sent.is_child()).collect();
        assert_eq!(sent[0].tools(), expected, "{child}");
        let prompt = sent[0].undated_preamble();
        assert_eq!(prompt.contains("tool_search"), child == LOCAL, "{child}");
        if child == LOCAL {
            let results = sent.last().expect("a request").results();
            let [(search, _), (called, _)] = &results[..] else {
                panic!("{results:?}");
            };
            assert!(search.contains("mcp__local__echo"), "{search}");
            assert!(!search.contains("mcp__local__change"), "{search}");
            assert!(called.contains("from fixture"), "{called}");
        }
    }
}

/// A Claude agent with `disallowedTools` starts with the same tools as one
/// without it, except those. On this window Verona holds back every MCP tool,
/// and the agent can still load one (#1328).
#[tokio::test(flavor = "multi_thread")]
async fn a_claude_agent_loses_only_the_tools_that_it_disallows() {
    let steps = vec![
        ("tool_search", json!({"query":"mcp__local__echo"})),
        (
            "call_tool",
            json!({"name":"mcp__local__echo","arguments":{"value":1}}),
        ),
        ("load_skill", json!({"name":"guide"})),
    ];
    let project = Project::new(json!({"task":TASK,"agent":"worker"}), steps).await;
    project.git(&["init", "--quiet"]);
    add_mcp_server(&project);
    let trust = project.command("trust").arg("--yes").output().await;
    assert!(trust.expect("trust").status.success());
    let start = Start::With(&["-c", "permissions.allow=['mcp__local__echo']"]);

    let mut unlimited: Vec<String> = Vec::new();
    let edit = &["edit", "multi_edit"][..];
    let neither = &["tool_search", "call_tool"][..];
    for (main, child, denial, denied) in [
        // On a larger window, Verona holds nothing back from this child.
        ("anthropic", "anthropic", "", &[][..]),
        ("anthropic", "anthropic", "Edit", edit),
        ("anthropic", "anthropic", "Skill", &["load_skill"]),
        ("anthropic", LOCAL, "", &[]),
        ("anthropic", LOCAL, "Edit", edit),
        ("anthropic", LOCAL, "archive_load", &["archive_load"]),
        ("anthropic", LOCAL, "load_skill", &["load_skill"]),
        ("anthropic", LOCAL, "Skill", &["load_skill"]),
        ("anthropic", LOCAL, "call_tool", &["call_tool"]),
        ("anthropic", LOCAL, "tool_search", &["tool_search"]),
        ("anthropic", LOCAL, "ToolSearch", &["tool_search"]),
        ("anthropic", LOCAL, "[tool_search, call_tool]", neither),
        // The window of the parent's model does not matter.
        (LOCAL, LOCAL, "[tool_search, call_tool]", neither),
    ] {
        project.split(main, child);
        let limit = if denial.is_empty() {
            String::new()
        } else {
            format!("disallowedTools: {denial}")
        };
        project.restore();
        let agent = format!("---\nname: worker\ndescription: Work\n{limit}\n---\nWork.");
        project.write(".claude/agents/worker.md", agent);
        let (_, sent) = project.send(start, DELEGATE).await;
        sent[0].check_skills(true);
        let sent: Vec<_> = sent.iter().filter(|sent| sent.is_child()).collect();
        let [first, .., last] = &sent[..] else {
            panic!("{} requests, {denial}", sent.len());
        };
        if denial.is_empty() {
            unlimited = first.tools().into_iter().map(str::to_owned).collect();
            for tool in Engine::TOOLS {
                assert!(unlimited.iter().any(|name| name == tool), "{tool}");
            }
        }
        let tools = first.tools();
        assert!(denied.iter().all(|tool| !tools.contains(tool)), "{denial}");
        first.check_skills(!denied.contains(&"load_skill"));
        let searches = !["tool_search", "call_tool"]
            .iter()
            .any(|tool| denied.contains(tool));
        if searches {
            let expected = unlimited.iter().map(String::as_str);
            let expected: Vec<_> = expected.filter(|name| !denied.contains(name)).collect();
            assert_eq!(tools, expected, "{denial}");
        } else {
            // Verona holds nothing back from an agent that can't load it.
            let kept = unlimited.iter().map(String::as_str);
            let kept = kept.filter(|name| !denied.contains(name));
            for tool in kept.chain(["mcp__local__echo", "grep", "shell"]) {
                assert!(tools.contains(&tool), "{tool}, {main}, {denial}");
            }
        }
        if child != LOCAL {
            continue;
        }
        let results = last.results();
        let [_, (called, _), (skill, _)] = &results[..] else {
            panic!("{results:?}, {denial}");
        };
        assert_eq!(
            called.contains("from fixture"),
            searches,
            "{denial}: {called}"
        );
        let refused = skill.contains("unknown tool");
        assert_eq!(refused, denied.contains(&"load_skill"), "{denial}: {skill}");
    }
}

/// Claude Code's `Skill` and `ToolSearch` stand for Verona's tools in `tools`
/// too (#1383). On this window Verona holds back tools that these lists leave
/// out, so it adds `tool_search` only for the list that has it.
#[tokio::test(flavor = "multi_thread")]
async fn a_claude_agent_gets_the_skill_and_search_tools_that_it_lists() {
    let steps = vec![("load_skill", json!({"name":"guide"}))];
    let project = Project::new(json!({"task":TASK,"agent":"worker"}), steps).await;
    project.git(&["init", "--quiet"]);
    project.split("anthropic", LOCAL);
    for (listed, expected) in [
        ("Edit", &["edit", "multi_edit"][..]),
        ("Edit, Skill", &["edit", "multi_edit", "load_skill"]),
        (
            "Edit, Skill, ToolSearch",
            &["edit", "multi_edit", "load_skill", "tool_search"],
        ),
    ] {
        project.restore();
        let agent = format!("---\nname: worker\ndescription: Work\ntools: {listed}\n---\nWork.");
        project.write(".claude/agents/worker.md", agent);
        let (_, sent) = project.send(Start::Run, DELEGATE).await;
        let sent: Vec<_> = sent.iter().filter(|sent| sent.is_child()).collect();
        assert_eq!(sent[0].tools(), expected, "{listed}");
        let (loaded, _) = &sent.last().expect("a request").results()[0];
        let refused = loaded.contains("unknown tool");
        assert_eq!(refused, listed == "Edit", "{listed}: {loaded}");
    }
}

/// On any window, Verona holds back what an MCP server offers beyond its first 64
/// tools. An agent that can't load tools gets these inline too (#1328).
#[tokio::test(flavor = "multi_thread")]
async fn a_claude_agent_that_cannot_load_tools_gets_all_tools_of_a_large_server() {
    let project = Project::new(json!({"task":TASK,"agent":"worker"}), vec![]).await;
    project.git(&["init", "--quiet"]);
    // This server has 73 tools.
    add_mcp_fixture(&project, "catalog.py", "large");
    let trust = project.command("trust").arg("--yes").output().await;
    assert!(trust.expect("trust").status.success());
    project.split("anthropic", "anthropic");
    for (denial, count) in [("Edit", 64), ("tool_search", 73), ("call_tool", 73)] {
        project.restore();
        let agent =
            format!("---\nname: worker\ndescription: Work\ndisallowedTools: {denial}\n---\nWork.");
        project.write(".claude/agents/worker.md", agent);
        let (_, sent) = project.send(Start::Run, DELEGATE).await;
        let child = sent.iter().find(|sent| sent.is_child()).expect("a child");
        let tools = child.tools();
        let served = tools.iter().filter(|name| name.starts_with("mcp__local__"));
        assert_eq!(served.count(), count, "{denial}: {tools:?}");
        assert!(!tools.contains(&denial), "{denial}");
    }
}
