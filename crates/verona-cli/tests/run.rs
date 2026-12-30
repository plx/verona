//! Execute the headless CLI against scripted Anthropic events (#118).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests run the verona binary, git and kill as child processes, and the opt-in tests and regression reports read their switches from the environment; the loopback servers end with the test's runtime, and read_begins opens a pipe on a thread that the runtime does not wait for"
)]

#[path = "run/agent_search.rs"]
mod agent_search;
#[path = "run/ask_user.rs"]
mod ask_user;
#[path = "run/chat.rs"]
mod chat;
#[path = "run/data_policy.rs"]
mod data_policy;
#[path = "run/documents.rs"]
mod documents;
#[path = "run/edit_tools.rs"]
mod edit_tools;
#[path = "run/escapes.rs"]
mod escapes;
#[path = "run/failed_turns.rs"]
mod failed_turns;
#[path = "run/file_changes.rs"]
mod file_changes;
#[path = "run/gemini.rs"]
mod gemini;
#[path = "run/git.rs"]
mod git;
#[cfg(unix)]
#[path = "run/hooks.rs"]
mod hooks;
#[path = "fixtures/hostile.rs"]
mod hostile;
#[cfg(unix)]
#[path = "run/ignored_sigchld.rs"]
mod ignored_sigchld;
#[cfg(unix)]
#[path = "run/interrupted_creation.rs"]
mod interrupted_creation;
#[cfg(unix)]
#[path = "run/login_environment.rs"]
mod login_environment;
#[path = "run/lsp_symbols.rs"]
mod lsp_symbols;
#[path = "run/mcp.rs"]
mod mcp;
#[path = "run/model_choice.rs"]
mod model_choice;
#[path = "run/nested_instructions.rs"]
mod nested_instructions;
#[path = "run/notices.rs"]
mod notices;
#[path = "run/plan.rs"]
mod plan;
#[path = "../../verona-testkit/tests/prompt-regressions/mod.rs"]
mod prompt_regressions;
#[path = "run/proxy_variables.rs"]
mod proxy_variables;
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "run/sandbox.rs"]
mod sandbox;
#[path = "fixtures/saved_catalog.rs"]
mod saved_catalog;
#[path = "run/secret_output.rs"]
mod secret_output;
#[path = "run/shadow.rs"]
mod shadow;
#[path = "run/telemetry.rs"]
mod telemetry;
#[cfg(unix)]
#[path = "run/tui/shell.rs"]
mod tui;
#[cfg(unix)]
#[path = "run/unread_output.rs"]
mod unread_output;
#[path = "run/unusable_rules.rs"]
mod unusable_rules;
#[path = "run/visibility.rs"]
mod visibility;
#[path = "run/web_fetch.rs"]
mod web_fetch;
#[path = "run/web_search.rs"]
mod web_search;

use serde_json::{Value, json};
use std::{
    path::PathBuf,
    process::{Output, Stdio},
};
use tokio::{io::AsyncWriteExt, process::Command};
use verona_model::event::{EventKind, RawEvent};
use verona_model::id::{IdGen, SessionId, SystemIdGen};
use verona_protocol::event::ClientEvent;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

/// A temporary directory for one test, removed on drop.
struct Fixture {
    root: PathBuf,
    _dir: tempfile::TempDir,
}

#[path = "run/activate_skill.rs"]
mod activate_skill;
#[cfg(unix)]
#[path = "fixtures/closed_output.rs"]
mod closed_output;
#[path = "run/commands.rs"]
mod commands;
#[path = "run/compaction.rs"]
mod compaction;
#[path = "run/skill_catalog.rs"]
mod skill_catalog;
#[path = "run/web_summary.rs"]
mod web_summary;

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("create fixture");
        let root = dir.path().to_path_buf();
        std::fs::write(root.join("AGENTS.md"), "Use the fixture greeting.")
            .expect("write instructions");
        Self { root, _dir: dir }
    }
    fn command(&self, url: &str) -> Command {
        self.subcommand(url, "run")
    }
    fn subcommand(&self, url: &str, subcommand: &str) -> Command {
        let mut command = self.process(
            url,
            std::ffi::OsStr::new(&verona_testkit::binary_path!("verona")),
        );
        command.arg(subcommand);
        command
    }
    fn process(&self, url: &str, program: &std::ffi::OsStr) -> Command {
        let mut command = Command::new(program);
        // A variable that no setting claims is logged at startup, so keep
        // the test runner's own `VERONA_*` switches away from the binary.
        for (name, _) in std::env::vars_os() {
            if name
                .to_string_lossy()
                .starts_with(verona_config::layer::ENV_PREFIX)
            {
                command.env_remove(name);
            }
        }
        command
            .current_dir(&self.root)
            .env("VERONA_HOME", self.root.join("home"))
            .env("HOME", self.root.join("user"))
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("ANTHROPIC_API_KEY", "fixture-only-key")
            .env_remove("OPENAI_API_KEY")
            .env_remove("GEMINI_API_KEY")
            .env("ANTHROPIC_BASE_URL", url)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }
    /// What `verona inspect context` shows for the latest session.
    async fn context(&self, url: &str) -> Value {
        self.inspect(url, "context").await
    }
    /// What a view of `verona inspect` shows for the latest session.
    async fn inspect(&self, url: &str, view: &str) -> Value {
        let mut command = self.subcommand(url, "inspect");
        let shown = command.args([view, "--json"]).output().await;
        let shown = shown.expect("inspect the session");
        assert!(
            shown.status.success(),
            "{}",
            String::from_utf8_lossy(&shown.stderr)
        );
        serde_json::from_slice(&shown.stdout).expect("view as JSON")
    }
    async fn run(&self, url: &str, format: &str) -> Output {
        let mut child = self
            .command(url)
            .args(["-", "--output-format", format])
            .spawn()
            .expect("start verona");
        let mut input = child.stdin.take().expect("child stdin");
        input
            .write_all(b"Read the greeting.")
            .await
            .expect("send prompt");
        drop(input);
        child.wait_with_output().await.expect("wait for CLI")
    }
}
fn response() -> String {
    response_with(
        &json!({"type":"text","text":""}),
        &json!({"type":"text_delta","text":"Hello."}),
        "end_turn",
    )
}

/// The same answer, ended by the stop sequence `</answer>`.
fn stop_sequence_response() -> String {
    let stream = response_with(
        &json!({"type":"text","text":""}),
        &json!({"type":"text_delta","text":"Hello."}),
        "stop_sequence",
    );
    let unreported = r#""stop_sequence":null"#;
    assert_eq!(stream.matches(unreported).count(), 1);
    stream.replace(unreported, r#""stop_sequence":"</answer>""#)
}

fn response_with(block: &Value, delta: &Value, stop: &str) -> String {
    let events = [
        json!({"type":"message_start","message":{"id":"m1","model":"claude-opus-5-6","role":"assistant","content":[],"usage":{"input_tokens":8,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":block}),
        json!({"type":"content_block_delta","index":0,"delta":delta}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ];
    let mut stream = String::new();
    for data in events {
        use std::fmt::Write;
        writeln!(
            stream,
            "event: {}\ndata: {data}\n",
            data["type"].as_str().expect("event type")
        )
        .expect("write String");
    }
    stream
}

/// `reply`, which holds one block, with a signed thinking block ahead of it.
fn thinking_first(reply: &str, signature: &str) -> String {
    let thinking = json!({"type":"thinking","thinking":"","signature":signature});
    let start = json!({"type":"content_block_start","index":0,"content_block":thinking});
    let stop = json!({"type":"content_block_stop","index":0});
    reply.replace("\"index\":0", "\"index\":1").replacen(
        "event: content_block_start",
        &format!(
            "event: content_block_start\ndata: {start}\n\n\
             event: content_block_stop\ndata: {stop}\n\nevent: content_block_start"
        ),
        1,
    )
}

#[tokio::test]
async fn stdin_tools_instructions_and_all_three_outputs_use_the_real_binary() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "fixture-only-key"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(3)
        .mount(&server)
        .await;
    let f = Fixture::new();
    let agents = f.root.join(".claude/agents");
    std::fs::create_dir_all(&agents).unwrap();
    std::fs::write(
        agents.join("agent.md"),
        "---\nname: fixture-reader\ndescription: Read the fixture\ntools: Read\n---\nInspect it.",
    )
    .unwrap();
    for mode in ["text", "json", "stream-json"] {
        let out = f.run(&server.uri(), mode).await;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        match mode {
            "text" => assert_eq!(stdout, "Hello.\n"),
            "json" => {
                let final_result: Value = serde_json::from_str(&stdout).unwrap();
                assert_eq!(final_result["status"], "completed");
                assert_eq!(final_result["text"], "Hello.");
                assert!(
                    final_result["session"]
                        .as_str()
                        .unwrap()
                        .parse::<SessionId>()
                        .is_ok()
                );
            }
            _ => {
                let events: Vec<ClientEvent> = stdout
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                assert_eq!(events.first().unwrap().kind(), "session_started");
                assert_eq!(events.last().unwrap().kind(), "invocation_finished");
                assert!(events.iter().any(|e| e.kind() == "text_delta"));
                let seq: Vec<_> = events.iter().filter_map(ClientEvent::seq).collect();
                assert!(seq.windows(2).all(|pair| pair[0] < pair[1]));
            }
        }
    }
    for request in server.received_requests().await.unwrap() {
        let body: Value = request.body_json().unwrap();
        assert!(
            body["system"]
                .to_string()
                .contains("Use the fixture greeting.")
        );
        assert!(body["messages"].to_string().contains("Read the greeting."));
        assert!(body["tools"].as_array().unwrap().iter().any(|tool| {
            tool["name"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("child_spawn"))
                && tool["description"]
                    .as_str()
                    .is_some_and(|s| s.contains("fixture-reader"))
        }));
        let tools: Vec<_> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_ascii_lowercase())
            .collect();
        for expected in [
            "read",
            "edit",
            "write",
            "glob",
            "list",
            "grep",
            "shell",
            "scope_enter",
            "scope_finish",
            "archive_search",
            "archive_load",
            "child_spawn",
            "child_send",
            "child_wait",
        ] {
            assert!(tools.iter().any(|t| t == expected), "{tools:?}");
        }
    }
}

#[tokio::test]
async fn a_stop_sequence_completes_the_headless_turn() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(stop_sequence_response(), "text/event-stream"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let f = Fixture::new();
    let out = f.run(&server.uri(), "json").await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["status"], "completed");
    assert_eq!(result["text"], "Hello.");
    assert_eq!(result["error"], Value::Null);
}

#[tokio::test]
async fn context_inspection_subtracts_the_claude_frame_before_estimating_the_entry() {
    let server = MockServer::start().await;
    let fixture = Fixture::new();
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let run = fixture
        .command(&server.uri())
        .args([
            "--model",
            "claude-opus-5-5",
            "--output-format",
            "json",
            "hello, world",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let session: Value = serde_json::from_slice(&run.stdout).unwrap();
    let inspect = std::process::Command::new(verona_testkit::binary_path!("verona"))
        .current_dir(&fixture.root)
        .env("VERONA_HOME", fixture.root.join("home"))
        .args([
            "inspect",
            "context",
            "--session",
            session["session"].as_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        inspect.status.success(),
        "{}",
        String::from_utf8_lossy(&inspect.stderr)
    );
    let context: Value = serde_json::from_slice(&inspect.stdout).unwrap();
    assert_eq!(context["estimator"], "ctok-0.1.3-v4.8");
    let user = context["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["content"]["role"] == "user")
        .unwrap();
    assert_eq!(
        user["estimated_tokens"],
        4 + verona_tokens::heuristic::MESSAGE_OVERHEAD_TOKENS
    );
}

#[tokio::test]
async fn imported_shell_rules_obey_host_and_project_authority_at_dispatch() {
    let server = MockServer::start().await;
    Mock::given(method("POST")).and(path("/v1/messages"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = req.body_json().unwrap();
            let messages = body["messages"].as_array().unwrap();
            let text = if messages.len() == 1 {
                response_with(
                    &json!({"type":"tool_use","id":"shell-case","name":"shell","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":r#"{"command":"printf 'fixture allowed'"}"#}),
                    "tool_use",
                )
            } else {
                response()
            };
            ResponseTemplate::new(200).set_body_raw(text, "text/event-stream")
        }).expect(12).mount(&server).await;
    for (user, project, trusted, permitted) in [
        ("allow", "ask", false, false),
        ("ask", "allow", false, false),
        ("absent", "allow", false, false),
        ("allow", "unrelated", false, true),
        ("absent", "allow", true, true),
        ("allow", "ask", true, false),
    ] {
        let fixture = Fixture::new();
        let host = fixture.root.join("home/config");
        let workspace = fixture.root.join(".verona");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            host.join("config.toml"),
            if user == "absent" {
                String::new()
            } else {
                format!("[permissions]\n{user} = ['Bash(printf:*)']\n")
            },
        )
        .unwrap();
        let rule = if project == "unrelated" {
            "[permissions]\ndeny=['Bash(git status)']\n".to_owned()
        } else {
            format!("[permissions]\n{project}=['Bash(printf:*)']\n")
        };
        std::fs::write(workspace.join("config.toml"), rule).unwrap();
        if trusted {
            let decision = std::process::Command::new(verona_testkit::binary_path!("verona"))
                .env("VERONA_HOME", fixture.root.join("home"))
                .arg("trust")
                .arg("-C")
                .arg(&fixture.root)
                .arg("--yes")
                .output()
                .unwrap();
            assert!(decision.status.success(), "{decision:?}");
        }
        let run = fixture
            .command(&server.uri())
            .env("SHELL", "/bin/sh")
            .args(["Call the fixture shell.", "--output-format", "json"])
            .output()
            .await
            .unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let requests = server.received_requests().await.unwrap();
        let sent: Value = requests.last().unwrap().body_json().unwrap();
        let block = &sent["messages"].as_array().unwrap().last().unwrap()["content"][0];
        assert_eq!(block["type"], "tool_result", "{block}");
        assert_eq!(
            !block["is_error"].as_bool().unwrap_or(false),
            permitted,
            "{user}/{project}: {block}"
        );
        if permitted {
            assert!(block["content"].to_string().contains("fixture allowed"));
        }
    }
}

#[tokio::test]
async fn provider_failure_returns_a_structured_result_and_exit_one() {
    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(401).set_body_json(json!({"type":"error","error":{"type":"authentication_error","message":"Fixture rejected \u{1b}[2J\u{9b}\u{202e}é."}}))).mount(&server).await;
    let out = Fixture::new().run(&server.uri(), "json").await;
    assert_eq!(out.status.code(), Some(1));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["status"], "failed");
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("Fixture rejected \u{1b}[2J\u{9b}\u{202e}é.")
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(r"Fixture rejected \u001B[2J\u009B\u202Eé."),
        "{stderr}"
    );
    assert!(!stderr.contains("fixture-only-key"));
}

#[test]
#[ignore = "requires an explicitly supplied Anthropic API key"]
fn live_anthropic_smoke() {
    if std::env::var_os("ANTHROPIC_API_KEY").is_none() {
        return;
    }
    let f = Fixture::new();
    let out = std::process::Command::new(verona_testkit::binary_path!("verona"))
        .args([
            "run",
            "Reply with the word hello.",
            "--output-format",
            "json",
        ])
        .current_dir(&f.root)
        .env("VERONA_HOME", f.root.join("home"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["status"],
        "completed"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ctrl_c_during_streaming_records_interruption_and_returns_130() {
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use verona_protocol::event::{Durable, InvocationOutcome};
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(30))
                .set_body_raw(response(), "text/event-stream"),
        )
        .mount(&server)
        .await;
    let fixture = Fixture::new();
    let mut child = fixture
        .command(&server.uri())
        .args(["Wait.", "-o", "stream-json"])
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    tokio::time::timeout(Duration::from_secs(8), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            let event: ClientEvent = serde_json::from_str(&line).unwrap();
            if event.kind() == "invocation_started" {
                return;
            }
        }
        panic!("CLI ended before preparing its invocation");
    })
    .await
    .unwrap();
    let status = std::process::Command::new("kill")
        .args(["-INT", &child.id().unwrap().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let mut finish = false;
    tokio::time::timeout(Duration::from_secs(8),async{
        while let Some(line)=lines.next_line().await.unwrap(){
            let event:ClientEvent=serde_json::from_str(&line).unwrap();
            finish|=matches!(event,ClientEvent::Durable(row) if matches!(row.event,Durable::InvocationFinished {outcome:InvocationOutcome::Interrupted,..}));
        }
    }).await.unwrap();
    assert!(finish);
    assert_eq!(child.wait().await.unwrap().code(), Some(130));
}

#[tokio::test]
async fn project_credentials_cannot_execute_a_helper_or_replace_the_user_key() {
    let server = MockServer::start().await;
    Mock::given(header("x-api-key", "fixture-only-key"))
        .respond_with(|request: &wiremock::Request| {
            let body: Value = request.body_json().unwrap();
            let reply = if body["messages"].as_array().unwrap().len() == 1 {
                response_with(
                    &json!({"type":"tool_use","id":"write-fixture","name":"write","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":r#"{"path":"private-note","content":"fixture"}"#}),
                    "tool_use",
                )
            } else {
                response()
            };
            ResponseTemplate::new(200).set_body_raw(reply, "text/event-stream")
        })
        .expect(2)
        .mount(&server)
        .await;
    let fixture = Fixture::new();
    std::fs::create_dir(fixture.root.join(".verona")).unwrap();
    std::fs::write(fixture.root.join(".verona/config.toml"),"[credentials.anthropic]\nenv=[]\nhelper=['invalid-headless-helper']\n[permissions]\ndefault_mode='bypass'\n").unwrap();
    let out = fixture.run(&server.uri(), "stream-json").await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let client: Vec<ClientEvent> = std::str::from_utf8(&out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    // A default derived from checkout configuration must not become a user
    // control that would outlive a later change of trust or configuration.
    assert!(
        !client
            .iter()
            .any(|event| matches!(event, ClientEvent::Durable(row)
            if matches!(row.event, verona_protocol::event::Durable::ControlChanged {
                control: verona_protocol::command::Control::PermissionMode { .. }
            })))
    );
    assert!(!fixture.root.join("private-note").exists());
    let requests = server.received_requests().await.unwrap();
    let second: Value = requests[1].body_json().unwrap();
    let result = &second["messages"].as_array().unwrap().last().unwrap()["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["is_error"], true, "{result}");
}

#[tokio::test]
async fn a_model_tool_call_reads_the_selected_workspace_before_the_next_request() {
    let server = MockServer::start().await;
    let cwd = Fixture::new();
    std::fs::write(cwd.root.join("greeting.txt"), "file-backed greeting").unwrap();
    Mock::given(method("POST"))
        .respond_with(|request: &wiremock::Request| {
            let body: Value = request.body_json().unwrap();
            let response = if body["messages"].to_string().contains("tool_result") {
                response()
            } else {
                response_with(
                    &json!({"type":"tool_use","id":"t1","name":"read","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":"{\"path\":\"greeting.txt\"}"}),
                    "tool_use",
                )
            };
            ResponseTemplate::new(200).set_body_raw(response, "text/event-stream")
        })
        .expect(2)
        .mount(&server)
        .await;
    let elsewhere = tempfile::tempdir().unwrap();
    let result = cwd
        .command(&server.uri())
        .current_dir(elsewhere.path())
        .arg("-C")
        .arg(&cwd.root)
        .args([
            "--role",
            "utility",
            "--model",
            "claude-opus-5-5",
            "--output-format",
            "stream-json",
            "Read greeting.txt.",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let events: Vec<ClientEvent> = std::str::from_utf8(&result.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(events.iter().any(|e|matches!(e,ClientEvent::Durable(row) if matches!(&row.event,
        verona_protocol::event::Durable::InvocationStarted{role,model,..} if role.as_str()=="utility" && model.as_str()=="claude-opus-5-5"))));
    let requests = server.received_requests().await.unwrap();
    let second: Value = requests[1].body_json().unwrap();
    assert!(
        second["messages"]
            .to_string()
            .contains("file-backed greeting"),
        "{}",
        second["messages"]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn after_edit_check_opens_a_repair_scope_and_inspects_its_passing_headline() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let server = MockServer::start().await;
    let fixture = Fixture::new();
    let turn = AtomicUsize::new(0);
    Mock::given(method("POST")).respond_with(move |_: &wiremock::Request| {
        let response = match turn.fetch_add(1, Ordering::SeqCst) {
            n @ 0..=2 => {
                let path = ["draft", "second draft", "fixed flag"][n];
                response_with(&json!({"type":"tool_use","id":format!("w{n}"),"name":"write","input":{}}),
                              &json!({"type":"input_json_delta","partial_json":json!({"path":path,"content":"ok"}).to_string()}), "tool_use")
            }
            _ => response()
        };
        ResponseTemplate::new(200).set_body_raw(response,"text/event-stream")
    }).expect(4).mount(&server).await;
    let check = "test -f 'fixed flag' || { echo missing-marker; exit 1; }";
    let out = fixture
        .command(&server.uri())
        .args([
            "--permission-mode",
            "bypass",
            "-c",
            &format!("checks.after_edit={check}"),
            "Make the check pass.",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = server.received_requests().await.unwrap();
    for (i, request) in requests.iter().enumerate().skip(1) {
        let messages = request.body_json::<Value>().unwrap()["messages"].to_string();
        if i < 3 {
            assert!(
                messages.contains("Repair the failed check") && messages.contains("missing-marker"),
                "{messages}"
            );
        } else {
            assert!(messages.contains("Check passed:"), "{messages}");
            assert!(!messages.contains("Repair the failed check"), "{messages}");
        }
    }
    let inspect = |view| {
        std::process::Command::new(verona_testkit::binary_path!("verona"))
            .current_dir(&fixture.root)
            .env("VERONA_HOME", fixture.root.join("home"))
            .args(["inspect", view, "--json"])
            .output()
            .unwrap()
    };
    let scopes = inspect("scopes");
    assert!(
        scopes.status.success(),
        "{}",
        String::from_utf8_lossy(&scopes.stderr)
    );
    let value: Value = serde_json::from_slice(&scopes.stdout).unwrap();
    let attempts = value["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 1);
    let attempt = &attempts[0];
    assert_eq!(attempt["scope"]["goal_authority"]["type"], "harness");
    assert_eq!(attempt["closure"]["disposition"], "completed");
    let outcome = &attempt["outcome"];
    assert_eq!(outcome["contract_check"]["result"], "met");
    let projections = outcome["projections"].as_array().unwrap();
    assert_eq!(
        projections.iter().map(|p| &p["rung"]).collect::<Vec<_>>(),
        [&json!("result"), &json!("headline")]
    );
    let context = inspect("context");
    assert!(context.status.success());
    let value: Value = serde_json::from_slice(&context.stdout).unwrap();
    let selected = &value["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["entry"]["kind"] == "scope_result")
        .unwrap()["entry"]["projection_id"];
    assert_eq!(selected, &projections[1]["id"]);
    let session = value["session_id"].as_str().expect("context session");
    let rows = session_events(&fixture, session);
    assert_check_journal(&rows, attempt);
    serve::scope_inspection::check_repair_display(&fixture, session, attempt, check).await;
}

fn project_store(fixture: &Fixture) -> verona_store::layout::ProjectStore {
    store_under(&fixture.root.join("home"), &fixture.root)
}

/// The store of the project at `root`, with `home` as `VERONA_HOME`.
fn store_under(
    home: &std::path::Path,
    root: &std::path::Path,
) -> verona_store::layout::ProjectStore {
    use std::sync::Arc;
    use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
    use verona_store::{catalog::ModelIndexer, layout::ProjectStore};
    let layout = StorageLayout::under_home(home);
    let project = layout
        .project_data(&ProjectIdentity::resolve(root).expect("fixture project"))
        .expect("project data");
    ProjectStore::open(project.dir(), Arc::new(ModelIndexer)).expect("open fixture store")
}

fn session_events(fixture: &Fixture, session: &str) -> Vec<RawEvent> {
    use verona_model::id::Seq;
    use verona_store::journal::Journal;
    project_store(fixture)
        .read_events(&session.parse().expect("fixture session"), Seq::ZERO)
        .expect("recorded events")
}

// Check the real stored payload and its position before any model work (#655).
fn policy_selections(rows: &[RawEvent]) -> Vec<&RawEvent> {
    let selections: Vec<_> = rows
        .iter()
        .filter(|row| row.kind == EventKind::PolicySelected)
        .collect();
    let initial = selections.first().expect("initial policy selection");
    let epoch = rows
        .iter()
        .find(|e| e.kind == EventKind::EpochStarted)
        .expect("first epoch");
    assert!(initial.seq < epoch.seq);
    assert_eq!(initial.actor, verona_model::refs::ActorRef::Harness);
    assert_eq!(
        initial.data,
        json!({
            "scope_regime": "pol_hierarchical-goals@1",
            "approval": "pol_scope.approval@1",
            "signal_resolution": "pol_scope.nearest_receiver@1",
            "projection": "pol_projection.default@1",
            "relief": "pol_context.pressure_handoff@1",
            "capability": "pol_capability.default@1"
        })
    );
    selections
}

#[cfg(unix)]
fn assert_check_journal(rows: &[RawEvent], attempt: &Value) {
    let selected = policy_selections(rows);
    assert_eq!(selected.len(), 2);
    let mut check = selected[0].data.clone();
    check["scope_regime"] = json!("pol_scope.after_edit_check@1");
    check["projection"] = json!("pol_scope.check_headline@1");
    assert_eq!(selected[1].data, check);
    let mut commands = Vec::new();
    let mut transitions = Vec::new();
    for event in rows {
        let name = event.kind.as_str();
        if name == "operation.requested"
            && event
                .attribution
                .as_ref()
                .and_then(|a| a.policy_id.as_ref())
                .is_some_and(|id| id.name() == "scope.after_edit_check")
        {
            assert!(event.data.get("origin_invocation_id").is_none());
            commands.push(&event.data);
        }
        if name == "context.transition_committed" && event.data.get("trigger").is_some() {
            assert!(event.data["cost"]["tokens_billed_again"].is_u64());
            assert_eq!(
                event.data["trigger"]["evidence"]
                    .as_array()
                    .expect("check trigger evidence")
                    .len(),
                1
            );
            transitions.push(
                event.data["trigger"]["kind"]
                    .as_str()
                    .expect("trigger kind"),
            );
        }
    }
    assert_eq!(commands.len(), 3);
    for op in &commands[1..] {
        assert_eq!(op["origin_attempt_id"], attempt["attempt"]["id"]);
        assert_eq!(op["anchor"], attempt["attempt"]["id"]);
    }
    assert_eq!(transitions, ["check_failed", "check_passed"]);
}

#[cfg(unix)]
#[tokio::test]
async fn denied_check_is_a_diagnostic_and_creates_no_repair_attempt() {
    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(|request:&wiremock::Request| {
        let body:Value=request.body_json().unwrap();
        let stream=if body["messages"].to_string().contains("tool_result") { response() } else {
            response_with(&json!({"type":"tool_use","id":"write","name":"write","input":{}}), &json!({"type":"input_json_delta","partial_json":json!({"path":"draft","content":"ok"}).to_string()}), "tool_use")
        };
        ResponseTemplate::new(200).set_body_raw(stream,"text/event-stream")
    }).expect(2).mount(&server).await;
    let fixture = Fixture::new();
    let out = fixture
        .command(&server.uri())
        .args([
            "--permission-mode",
            "accept-edits",
            "-c",
            "checks.after_edit=touch unintended",
            "Please write a draft.",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(fixture.root.join("draft").is_file());
    assert!(!fixture.root.join("unintended").exists());
    let requests = server.received_requests().await.unwrap();
    let messages = requests[1].body_json::<Value>().unwrap()["messages"].to_string();
    assert!(
        messages.contains("Permission denied") && messages.contains("did not produce an exit code"),
        "{messages}"
    );
    assert!(!messages.contains("Repair the failed check"));
}

#[tokio::test]
async fn structured_cli_retries_against_the_original_schema_and_returns_valid_json() {
    let server = MockServer::start().await;
    let fixture = Fixture::new();
    let schema = json!({"type":"object","properties":{"count":{"type":"integer","minimum":1}},"required":["count"]});
    std::fs::write(fixture.root.join("contract.json"), schema.to_string()).unwrap();
    Mock::given(method("POST"))
        .respond_with(|request: &wiremock::Request| {
            let body: Value = request.body_json().unwrap();
            let correcting = body["messages"].to_string().contains("result/count");
            let text = if correcting {
                r#"{"count":42}"#
            } else {
                r#"{"count":0}"#
            };
            ResponseTemplate::new(200).set_body_raw(
                response_with(
                    &json!({"type":"text","text":""}),
                    &json!({"type":"text_delta","text":text}),
                    "end_turn",
                ),
                "text/event-stream",
            )
        })
        .expect(4)
        .mount(&server)
        .await;
    for format in ["text", "json"] {
        let out = fixture
            .command(&server.uri())
            .args([
                "Find the count.",
                "--output-schema",
                "contract.json",
                "--schema-retries",
                "1",
                "-o",
                format,
            ])
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let actual: Value = serde_json::from_slice(&out.stdout).unwrap();
        let value = if format == "json" {
            assert_eq!(actual["status"], "completed");
            &actual["structured_output"]
        } else {
            &actual
        };
        verona_tools::validate::CompiledSchema::compile(&schema)
            .unwrap()
            .validate(value)
            .unwrap();
        assert_eq!(*value, json!({"count":42}));
    }
    for request in server.received_requests().await.unwrap() {
        let body: Value = request.body_json().unwrap();
        assert_eq!(
            body["output_config"]["format"],
            json!({"type":"json_schema","schema":{
            "type":"object","properties":{"count":{"type":"integer"}},"required":["count"],"additionalProperties":false}})
        );
        assert!(body["output_config"].get("effort").is_some());
        assert!(body["system"].to_string().contains("minimum"));
    }
}

#[tokio::test]
async fn structured_cli_emits_no_invalid_result_on_exhaustion_and_rejects_bad_setup() {
    let server = MockServer::start().await;
    let fixture = Fixture::new();
    let path = fixture.root.join("schema.json");
    std::fs::write(
        &path,
        r#"{"type":"object","additionalProperties":{"type":"string"}}"#,
    )
    .unwrap();
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(2)
        .mount(&server)
        .await;
    for format in ["text", "json"] {
        let out = fixture
            .command(&server.uri())
            .args([
                "answer",
                "--output-schema",
                "schema.json",
                "--schema-retries",
                "0",
                "-o",
                format,
            ])
            .output()
            .await
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains("invalid JSON"));
        if format == "text" {
            assert_eq!(out.stdout, Vec::<u8>::new());
        } else {
            let envelope: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(envelope["status"], "failed");
            assert_eq!(envelope["text"], "");
            assert!(envelope.get("structured_output").is_none());
        }
    }
    for request in server.received_requests().await.unwrap() {
        let body: Value = request.body_json().unwrap();
        assert!(body["output_config"].get("format").is_none());
        assert!(body["system"].to_string().contains("additionalProperties"));
    }
    for (schema, expected) in [
        ("not-json", "parsing output schema"),
        (r#"{"type":12}"#, "invalid output schema"),
    ] {
        std::fs::write(&path, schema).unwrap();
        let out = fixture
            .command(&server.uri())
            .env_remove("ANTHROPIC_API_KEY")
            .args(["answer", "--output-schema", "schema.json"])
            .output()
            .await
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&out.stderr).contains(expected));
    }
}

/// A mock of OpenAI's Responses API that refuses an assistant message as the
/// real one does (#1260). Mount the replies on it.
async fn responses_server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(|request: &wiremock::Request| !refused_parts(request).is_empty())
        .respond_with(|request: &wiremock::Request| {
            let (param, kind) = &refused_parts(request)[0];
            ResponseTemplate::new(400).set_body_json(json!({"error":{
                "message":format!(
                    "Invalid value: '{kind}'. Supported values are: 'output_text' and 'refusal'."
                ),
                "type":"invalid_request_error","param":param,"code":"invalid_value"
            }}))
        })
        .with_priority(1)
        .mount(&server)
        .await;
    server
}

/// The parts that the API refuses in assistant messages, each as its path in
/// the request and its type.
fn refused_parts(request: &wiremock::Request) -> Vec<(String, String)> {
    let body: Value = request.body_json().expect("Responses body");
    let items = body["input"].as_array().expect("input array");
    let mut refused = Vec::new();
    for (i, item) in items.iter().enumerate() {
        if item["role"] != "assistant" {
            continue;
        }
        for (n, part) in item["content"].as_array().into_iter().flatten().enumerate() {
            let kind = part["type"].as_str().expect("part type");
            if !matches!(kind, "output_text" | "refusal") {
                refused.push((format!("input[{i}].content[{n}]"), kind.to_owned()));
            }
        }
    }
    refused
}

fn responses_reply(body: &Value) -> ResponseTemplate {
    responses_reply_with(std::slice::from_ref(body))
}

/// A completed response with these output items.
fn responses_reply_with(output: &[Value]) -> ResponseTemplate {
    let created = json!({"type":"response.created","sequence_number":0,"response":{
        "id":"resp-fixture","object":"response","status":"in_progress","model":"gpt-6.2-astra","output":[]
    }});
    let completed = json!({"type":"response.completed","sequence_number":1,"response":{
        "id":"resp-fixture","object":"response","status":"completed","model":"gpt-6.2-astra",
        "output":output,"usage":{"input_tokens":11,"output_tokens":7,"total_tokens":18}
    }});
    ResponseTemplate::new(200).set_body_raw(
        format!("data: {created}\n\ndata: {completed}\n\n"),
        "text/event-stream",
    )
}

#[tokio::test]
async fn session_cost_budget_stops_before_a_proposed_write_and_reports_its_reason() {
    let server = MockServer::start().await;
    let response = response_with(
        &json!({"type":"tool_use","id":"write-after-budget","name":"write","input":{}}),
        &json!({"type":"input_json_delta","partial_json":r#"{"path":"late","content":"late"}"#}),
        "tool_use",
    );
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let f = Fixture::new();
    for limit in [0, 2] {
        let out = f
            .command(&server.uri())
            .args([
                "--permission-mode",
                "bypass",
                "-c",
                &format!("budgets.session.cost_microusd={limit}"),
                "-o",
                "json",
                "write late",
            ])
            .output()
            .await
            .unwrap();
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(out.status.code(), Some(1), "{result}");
        assert_eq!(result["status"], "budget_limit", "{result}");
        assert!(result["error"].as_str().unwrap().contains(&format!(
            "budget session/cost_microusd reached its limit of {limit}"
        )));
        assert!(!f.root.join("late").exists());
    }
}

/// Checks that a usage report has each project under the id that names its
/// directory in `root`, and that each of its sessions recorded.
fn check_project_ids(report: &Value, root: &std::path::Path) {
    use verona_model::id::Seq;
    use verona_store::journal::{Journal, SqliteJournal};
    for (project, usage) in report["projects"].as_object().unwrap() {
        let sessions = usage["sessions"].as_object().unwrap();
        assert!(!sessions.is_empty(), "{report}");
        for session in sessions.keys() {
            let session: SessionId = session.parse().unwrap();
            let file = verona_store::layout::session_file(&session);
            let assigned = SqliteJournal::open(&root.join(project).join(file))
                .unwrap()
                .read_events(&session, Seq::ZERO)
                .unwrap()
                .into_iter()
                .find(|event| event.kind == EventKind::SessionProjectAssigned)
                .unwrap();
            assert_eq!(assigned.data["project_id"], **project);
        }
    }
}

#[tokio::test]
async fn usage_reports_read_existing_projects_and_sessions_offline() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(3)
        .mount(&server)
        .await;
    let f = Fixture::new();
    let other = f.root.join("other");
    std::fs::create_dir(&other).unwrap();
    let usage = |args: &[&str]| {
        std::process::Command::new(verona_testkit::binary_path!("verona"))
            .current_dir(&f.root)
            .env("VERONA_HOME", f.root.join("home"))
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .arg("usage")
            .args(args)
            .output()
            .unwrap()
    };
    let json = |args: &[&str]| {
        let output = usage(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    assert_eq!(json(&["--all", "--json"])["total"]["cost_usd"], 0.0);
    assert!(!f.root.join("home").exists());
    let mut sessions = Vec::new();
    for cwd in [&f.root, &other, &f.root] {
        let out = f
            .command(&server.uri())
            .arg("-C")
            .arg(cwd)
            .args(["--output-format", "json", "hello"])
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        sessions.push(result["session"].as_str().unwrap().to_owned());
    }
    // A crash may leave a valid database without its first session event.
    let root = f.root.join("home/data/projects");
    let project = std::fs::read_dir(&root)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let empty = SystemIdGen.next_id::<SessionId>();
    let unused = project.join(verona_store::layout::session_file(&empty));
    drop(verona_store::journal::SqliteJournal::open(&unused).unwrap());
    let aggregate = json(&["--all", "--json"]);
    assert_eq!(aggregate["projects"].as_object().unwrap().len(), 2);
    check_project_ids(&aggregate, &root);
    assert_eq!(aggregate["total"]["invocations"], 3);
    assert_eq!(aggregate["total"]["input_tokens"], 24);
    assert_eq!(aggregate["total"]["output_tokens"], 6);
    assert!(aggregate["total"]["cost_usd"].as_f64().unwrap() > 0.0);
    assert_eq!(aggregate["roles"]["main"], aggregate["total"]);
    assert_eq!(
        aggregate["models"]["anthropic"]["claude-opus-5-6"],
        aggregate["total"]
    );
    assert_eq!(aggregate["providers"]["anthropic"], aggregate["total"]);
    assert_eq!(json(&["--json"])["total"]["invocations"], 2);
    assert_eq!(
        json(&["--session", &sessions[0], "--json"])["total"]["input_tokens"],
        8
    );
    assert!(!usage(&["--session", &sessions[1]]).status.success());
    assert_eq!(
        json(&["-C", other.to_str().unwrap(), "--json"])["total"]["invocations"],
        1
    );
    let text = usage(&[]);
    assert!(text.status.success());
    assert!(
        String::from_utf8(text.stdout)
            .unwrap()
            .contains("Role main\t2\t16\t4")
    );
    // Corrupt journals are distinct from empty ones. Refuse a partial report.
    let corrupt = project.join(verona_store::layout::session_file(&SystemIdGen.next_id()));
    std::fs::write(corrupt, b"damaged database").unwrap();
    let failed = usage(&["--all", "--json"]);
    assert!(!failed.status.success());
    assert_eq!(failed.stdout, b"");
    assert!(
        String::from_utf8(failed.stderr)
            .unwrap()
            .contains("reading session")
    );
}

/// The first failure ends the report, so the order decides which one a person
/// sees. A directory lists its entries in no fixed order.
#[test]
fn usage_of_all_projects_reads_them_in_the_order_of_their_ids() {
    let f = Fixture::new();
    let root = f.root.join("home/data/projects");
    let session = verona_store::layout::session_file(&SystemIdGen.next_id());
    let damaged = |project: &str| root.join(project).join(&session);
    for project in ["c", "a", "d", "b"] {
        let file = damaged(project);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "damaged").unwrap();
    }
    for project in ["a", "b", "c", "d"] {
        let out = std::process::Command::new(verona_testkit::binary_path!("verona"))
            .current_dir(&f.root)
            .env("VERONA_HOME", f.root.join("home"))
            .args(["usage", "--all"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1));
        let stderr = String::from_utf8(out.stderr).unwrap();
        let named = damaged(project).display().to_string();
        assert!(stderr.contains(&named), "{named} is not in {stderr}");
        std::fs::remove_dir_all(root.join(project)).unwrap();
    }
}

/// A project id is UTF-8, so no project has such a directory. Only Linux lets
/// a test make one on every file system.
#[cfg(target_os = "linux")]
#[test]
fn usage_of_all_projects_refuses_a_directory_name_that_is_not_utf_8() {
    use std::os::unix::ffi::OsStrExt;

    let f = Fixture::new();
    let root = f.root.join("home/data/projects");
    let name = std::ffi::OsStr::from_bytes(b"verona-\xff");
    std::fs::create_dir_all(root.join(name)).unwrap();
    let out = std::process::Command::new(verona_testkit::binary_path!("verona"))
        .current_dir(&f.root)
        .env("VERONA_HOME", f.root.join("home"))
        .args(["usage", "--all", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(out.stdout, b"");
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        format!(
            "verona usage: invalid project directory name in {}\n",
            root.display()
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn usage_prices_each_session_from_its_pinned_catalog_after_refresh() {
    let fixture = Fixture::new();
    let models = MockServer::start().await;
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(2)
        .mount(&provider)
        .await;
    let offline = |args: &[&str]| {
        let out = std::process::Command::new(verona_testkit::binary_path!("verona"))
            .current_dir(&fixture.root)
            .env("VERONA_HOME", fixture.root.join("home"))
            .env_remove("OPENAI_API_KEY")
            .env_remove("ANTHROPIC_API_KEY")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let mut versions = Vec::new();
    let mut sessions = Vec::new();
    for price in [1_000_000, 2_000_000] {
        let mut feed: Value =
            serde_json::from_str(verona_catalog::snapshot::SNAPSHOT_JSON).unwrap();
        feed["anthropic"]["models"]["claude-opus-5-6"]["cost"] = json!({"input":price,"output":0});
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(feed))
            .expect(1)
            .mount(&models)
            .await;
        let fresh = offline(&["models", "refresh", "--json", "--source", &models.uri()]);
        versions.push(fresh["version"].clone());
        let run = fixture
            .command(&provider.uri())
            .args(["--output-format", "json", "hello"])
            .output()
            .await
            .unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let result: Value = serde_json::from_slice(&run.stdout).unwrap();
        sessions.push(result["session"].as_str().unwrap().to_owned());
        models.verify().await;
        models.reset().await;
    }
    assert_ne!(versions[0], versions[1]);
    assert_eq!(offline(&["usage", "--json"])["total"]["cost_usd"], 24.0);
    for (session, cost) in sessions.iter().zip([8.0, 16.0]) {
        assert_eq!(
            offline(&["usage", "--json", "--session", session])["total"]["cost_usd"],
            cost
        );
    }
}

#[tokio::test]
async fn openai_only_role_calls_a_real_tool_then_resumes_with_its_output() {
    let server = responses_server().await;
    let file_value = "contents from the executed fixture tool";
    let fixture = Fixture::new();
    std::fs::write(fixture.root.join("greeting.txt"), file_value).unwrap();
    let first = responses_reply(
        &json!({"type":"function_call","id":"fc_fixture","call_id":"call-read",
        "name":"read","arguments":r#"{"path":"greeting.txt"}"#,"status":"completed"}),
    );
    let second = responses_reply(
        &json!({"type":"message","id":"msg_fixture","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":"Read the file.","annotations":[]}]}),
    );
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer fixture-openai-key"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = req.body_json().expect("Responses body");
            if body["input"]
                .as_array()
                .expect("input array")
                .iter()
                .any(|item| {
                    item["type"] == "function_call_output"
                        && item["call_id"] == "call-read"
                        && item["output"].to_string().contains(file_value)
                })
            {
                second.clone()
            } else {
                first.clone()
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    let result = fixture
        .command("http://127.0.0.1:1")
        .env_remove("ANTHROPIC_API_KEY")
        .env("OPENAI_API_KEY", "fixture-openai-key")
        .env("OPENAI_BASE_URL", format!("{}/v1", server.uri()))
        .args([
            "--role",
            "main",
            "--model",
            "gpt-6.2-astra",
            "--output-format",
            "json",
            "Read the greeting.",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let answer: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(answer["text"], "Read the file.");
    assert_eq!(answer["status"], "completed");
    for req in server.received_requests().await.unwrap() {
        let body: Value = req.body_json().unwrap();
        assert_eq!(body["model"], "gpt-6.2-astra");
        assert_eq!(body["store"], false);
        assert!(
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "read")
        );
        assert!(!body.to_string().contains("fixture-openai-key"));
    }
}

/// A finished message of an OpenAI answer.
fn openai_message(id: &str, text: &str) -> Value {
    json!({"type":"message","id":id,"role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":text,"annotations":[]}]})
}

/// Run a turn on OpenAI that reads `AGENTS.md`, then resume the session in a
/// new process for a second turn. `replies` holds the output of the call that
/// asks for the file and of the two final answers. Return the assistant
/// messages in the last request.
async fn openai_answers_after_resume(replies: [&[Value]; 3]) -> Vec<Value> {
    let server = responses_server().await;
    let replies = replies.map(responses_reply_with);
    let step = std::sync::atomic::AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(move |_: &wiremock::Request| {
            replies[step.fetch_add(1, std::sync::atomic::Ordering::SeqCst)].clone()
        })
        .expect(3)
        .mount(&server)
        .await;
    let fixture = Fixture::new();
    for (subcommand, args) in [
        (
            "run",
            ["--model", "gpt-6.2-astra", "Read AGENTS.md.", "-o", "json"].as_slice(),
        ),
        (
            "sessions",
            &["resume", "--latest", "--prompt", "Greet me.", "--json"],
        ),
    ] {
        let out = fixture
            .subcommand("http://127.0.0.1:1", subcommand)
            .env_remove("ANTHROPIC_API_KEY")
            .env("OPENAI_API_KEY", "fixture-only")
            .env("OPENAI_BASE_URL", format!("{}/v1", server.uri()))
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let requests = server.received_requests().await.unwrap();
    let last: Value = requests[2].body_json().unwrap();
    last["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["role"] == "assistant")
        .cloned()
        .collect()
}

#[tokio::test]
async fn an_openai_session_repeats_its_earlier_answers_as_output_text() {
    // The first response has text and a call, so the first turn already
    // repeats an answer.
    let answers = openai_answers_after_resume([
        &[openai_message("msg_1", "Reading it."), read_agents_md()],
        &[openai_message("msg_2", "It asks for a greeting.")],
        &[openai_message("msg_3", "Hello.")],
    ])
    .await;
    assert_eq!(
        answers,
        [
            json!({"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":"Reading it."}]}),
            json!({"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":"It asks for a greeting."}]}),
        ]
    );
}

#[tokio::test]
async fn a_resumed_openai_session_sends_back_the_phase_of_each_answer() {
    let labeled = |id, phase, text| {
        let mut message = openai_message(id, text);
        message["phase"] = json!(phase);
        message
    };
    let answers = openai_answers_after_resume([
        &[
            labeled("msg_1", "commentary", "Reading it."),
            read_agents_md(),
        ],
        &[labeled("msg_2", "final_answer", "It asks for a greeting.")],
        &[labeled("msg_3", "final_answer", "Hello.")],
    ])
    .await;
    assert_eq!(
        answers,
        [
            json!({"type":"message","role":"assistant","phase":"commentary",
                "content":[{"type":"output_text","text":"Reading it."}]}),
            json!({"type":"message","role":"assistant","phase":"final_answer",
                "content":[{"type":"output_text","text":"It asks for a greeting."}]}),
        ]
    );
}

/// OpenAI's call of the read tool for `AGENTS.md`.
fn read_agents_md() -> Value {
    json!({"type":"function_call","id":"fc_1","call_id":"call-read","name":"read",
        "arguments":r#"{"path":"AGENTS.md"}"#,"status":"completed"})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refreshed_catalog_decides_openai_reasoning_support() {
    let fixture = Fixture::new();
    let models = MockServer::start().await;
    let provider = responses_server().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(responses_reply(&json!({
            "type":"message","id":"msg_fixture","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"Done.","annotations":[]}]
        })))
        .expect(2)
        .mount(&provider)
        .await;
    let run = || async {
        let out = fixture
            .command("http://127.0.0.1:1")
            .env_remove("ANTHROPIC_API_KEY")
            .env("OPENAI_API_KEY", "fixture-openai-key")
            .env("OPENAI_BASE_URL", format!("{}/v1", provider.uri()))
            .args(["--model", "gpt-4.1", "--output-format", "json", "hello"])
            .output()
            .await
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    // The bundled snapshot describes gpt-4.1 as a nonreasoning model.
    run().await;
    let mut feed: Value = serde_json::from_str(verona_catalog::snapshot::SNAPSHOT_JSON).unwrap();
    feed["openai"]["models"]["gpt-4.1"]["reasoning"] = json!(true);
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(feed))
        .expect(1)
        .mount(&models)
        .await;
    let refresh = fixture
        .subcommand("http://127.0.0.1:1", "models")
        .args(["refresh", "--json", "--source", &models.uri()])
        .output()
        .await
        .unwrap();
    assert!(
        refresh.status.success(),
        "{}",
        String::from_utf8_lossy(&refresh.stderr)
    );
    run().await;
    let requests = provider.received_requests().await.unwrap();
    let include = |index: usize| requests[index].body_json::<Value>().unwrap()["include"].clone();
    assert_eq!(include(0), Value::Null);
    assert_eq!(include(1), json!(["reasoning.encrypted_content"]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refreshed_catalog_decides_anthropic_image_support() {
    use base64::prelude::{BASE64_STANDARD, Engine as _};
    const MODEL: &str = "claude-fixture-9";
    // A 1x1 PNG.
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";
    let fixture = Fixture::new();
    std::fs::write(
        fixture.root.join("pixel.png"),
        BASE64_STANDARD.decode(PNG).unwrap(),
    )
    .unwrap();
    let models = MockServer::start().await;
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(1)
        .mount(&provider)
        .await;
    // The bundled snapshot does not list the model, so an adapter that read
    // it would refuse the model's image input. A refresh lists it.
    let bundled = verona_catalog::snapshot::bundled().unwrap();
    assert!(bundled.get("anthropic", MODEL).is_none());
    let mut feed: Value = serde_json::from_str(verona_catalog::snapshot::SNAPSHOT_JSON).unwrap();
    let mut entry = feed["anthropic"]["models"]["claude-haiku-4-5"].clone();
    entry["id"] = json!(MODEL);
    entry["name"] = json!("Claude Fixture 9");
    entry["modalities"]["input"] = json!(["text", "image"]);
    feed["anthropic"]["models"][MODEL] = entry;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(feed))
        .expect(1)
        .mount(&models)
        .await;
    let refresh = fixture
        .subcommand(&provider.uri(), "models")
        .args(["refresh", "--json", "--source", &models.uri()])
        .output()
        .await
        .unwrap();
    assert!(
        refresh.status.success(),
        "{}",
        String::from_utf8_lossy(&refresh.stderr)
    );
    let out = fixture
        .command(&provider.uri())
        .args(["--model", MODEL, "--output-format", "json"])
        .args(["Describe the image.", "--attach", "pixel.png"])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = provider.received_requests().await.unwrap();
    let [request] = &requests[..] else {
        panic!("expected one Messages request, got {}", requests.len());
    };
    let body: Value = request.body_json().unwrap();
    assert_eq!(body["model"], MODEL);
    let images = body["messages"][0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| block["type"] == "image")
        .map(|block| &block["source"])
        .collect::<Vec<_>>();
    assert_eq!(
        images,
        [&json!({"type":"base64","media_type":"image/png","data":PNG})]
    );
}

#[tokio::test]
async fn context_inspection_counts_fragments_with_the_frozen_openai_model() {
    let server = responses_server().await;
    let fixture = Fixture::new();
    Mock::given(method("POST")).and(path("/v1/responses")).respond_with(responses_reply(
        &json!({"type":"message","id":"reply","role":"assistant","status":"completed","content":[{"type":"output_text","text":"done","annotations":[]}]})
    )).expect(1).mount(&server).await;
    let run = fixture
        .command("http://127.0.0.1:1")
        .env_remove("ANTHROPIC_API_KEY")
        .env("OPENAI_API_KEY", "fixture-only")
        .env("OPENAI_BASE_URL", format!("{}/v1", server.uri()))
        .args([
            "--model",
            "gpt-4o",
            "--output-format",
            "json",
            "お誕生日おめでとう",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let result: Value = serde_json::from_slice(&run.stdout).unwrap();
    let inspected = std::process::Command::new(verona_testkit::binary_path!("verona"))
        .current_dir(&fixture.root)
        .env("VERONA_HOME", fixture.root.join("home"))
        .args([
            "inspect",
            "context",
            "--session",
            result["session"].as_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        inspected.status.success(),
        "{}",
        String::from_utf8_lossy(&inspected.stderr)
    );
    let context: Value = serde_json::from_slice(&inspected.stdout).unwrap();
    assert_eq!(context["estimator"], "tiktoken-0.12.1-o200k_base");
    let entry = context["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["content"]["role"] == "user")
        .unwrap();
    assert_eq!(
        entry["estimated_tokens"],
        8 + verona_tokens::heuristic::MESSAGE_OVERHEAD_TOKENS
    );
}

#[tokio::test]
async fn explicit_model_replaces_a_stale_preference_before_transport_selection() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(wiremock::matchers::body_partial_json(
            json!({"model": "claude-opus-5-5"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let out = Fixture::new()
        .command(&server.uri())
        .env("OPENAI_API_KEY", "openai-fixture")
        .env("OPENAI_BASE_URL", "http://127.0.0.1:1")
        .args([
            "-c",
            "providers.priority.global=['openai','anthropic']",
            "-c",
            "providers.anthropic.roles.main.model=unknown-model",
            "--model",
            "claude-opus-5-5",
            "Say hello.",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("Hello."));
}

#[tokio::test]
async fn ordered_attachments_reach_the_headless_adapter_and_the_client_receipt() {
    use verona_protocol::{command::InputPart, event::Durable};

    let server = responses_server().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(responses_reply(
            &json!({"type":"message","id":"msg_inputs","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"Accepted.","annotations":[]}]}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = Fixture::new();
    std::fs::write(
        fixture.root.join("input.txt"),
        "excluded before\nselected line\nexcluded after\n",
    )
    .unwrap();
    std::fs::write(fixture.root.join("image.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    std::fs::write(fixture.root.join("file.pdf"), b"%PDF-1.4\n").unwrap();
    let refs = ["input.txt#L2-L2", "image.png", "file.pdf"];
    let configured = || {
        let mut command = fixture.command("http://127.0.0.1:1");
        command
            .env_remove("ANTHROPIC_API_KEY")
            .env("OPENAI_API_KEY", "fixture-openai-key")
            .env("OPENAI_BASE_URL", format!("{}/v1", server.uri()))
            .args(["--model", "gpt-6.2-astra"]);
        command
    };
    let mut command = configured();
    command.args(["Compare the inputs.", "-o", "stream-json"]);
    for reference in refs {
        command.args(["--attach", reference]);
    }
    let out = command.output().await.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let events: Vec<ClientEvent> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let content = events
        .iter()
        .find_map(|e| match e {
            ClientEvent::Durable(e) => match &e.event {
                Durable::MessageReceived { content, .. } => Some(content),
                _ => None,
            },
            _ => None,
        })
        .unwrap();
    let expected = std::iter::once(InputPart::text("Compare the inputs."))
        .chain(refs.iter().map(|r| InputPart::Attachment {
            reference: (*r).into(),
        }))
        .collect::<Vec<_>>();
    assert_eq!(content, &expected);
    let requests = server.received_requests().await.unwrap();
    let body: Value = requests[0].body_json().unwrap();
    let user_message = body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["role"] == "user")
        .unwrap();
    let blocks = user_message["content"].as_array().unwrap();
    assert_eq!(blocks[0]["text"], "Compare the inputs.");
    assert_eq!(blocks[2]["text"].as_str().unwrap().trim(), "selected line");
    assert_eq!(
        blocks[4],
        json!({"type":"input_image","detail":"auto","image_url":"data:image/png;base64,iVBORw0KGgo="})
    );
    assert_eq!(
        blocks[6],
        json!({"type":"input_file","filename":"document.pdf","file_data":"data:application/pdf;base64,JVBERi0xLjQK"})
    );
    assert!(!user_message.to_string().contains("excluded"));

    let failed = configured()
        .args(["Try missing input.", "--attach", "absent.txt"])
        .output()
        .await
        .unwrap();
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("absent.txt"));
}

fn configure_diagnostic_fixture(fixture: &Fixture, mode: &str, deny_read: bool, patch: bool) {
    let dir = fixture.root.join("home/config");
    std::fs::create_dir_all(&dir).expect("host configuration directory");
    let python = json!(verona_testkit::checkout::python());
    let script = verona_testkit::package_path!("../verona-lsp/tests/server.py");
    std::fs::write(dir.join("config.toml"), format!("[lsp.diagnostics]\nmode='{mode}'\nlimit=1\nquiet_ms=10\n[lsp.servers.fixture]\ncommand={python}\nargs=['{script}','--edit-diagnostics']\nlanguages={{fixture=['diag']}}\n")).expect("host diagnostic config");
    if patch {
        use std::io::Write;
        let mut config = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join("config.toml"))
            .expect("editing config");
        writeln!(config, "[editing.families]\nclaude='patch'").expect("configure patch");
    }
    if deny_read {
        use std::io::Write;
        let mut config = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join("config.toml"))
            .expect("configure read denial");
        writeln!(
            config,
            "[[permissions.rules]]\neffect='deny'\ntool={{name='read'}}"
        )
        .expect("configure read denial");
    }
}

async fn diagnostic_round(mode: &str, deny_read: bool, patch: bool) {
    let server = MockServer::start().await;
    let fixture = Fixture::new();
    configure_diagnostic_fixture(&fixture, mode, deny_read, patch);
    let requested = mode == "on_request";
    Mock::given(method("POST"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = req.body_json().expect("request body");
            let history = body["messages"].to_string();
            let call = if patch && !history.contains("write-fixture") {
                Some((
                    "write-fixture",
                    "apply_patch",
                    json!({"patch": concat!(
                        "*** Begin Patch\n*** Add File: clean.diag\n+good\n",
                        "*** Add File: new/nested/created.diag\n+bad_type x\n+bad_type y\n",
                        "*** Update File: missing.diag\n@@\n-absent\n+other\n*** End Patch"
                    )}),
                ))
            } else if !history.contains("write-fixture") {
                Some((
                    "write-fixture",
                    "write",
                    json!({"path":"new/nested/created.diag","content":"bad_type x\nbad_type y\n"}),
                ))
            } else if requested && !history.contains("query-fixture") {
                Some((
                    "query-fixture",
                    "lsp_diagnostics",
                    json!({"path":"new/nested/created.diag"}),
                ))
            } else {
                None
            };
            let data = call.map_or_else(response, |(id, tool, args)| {
                response_with(
                    &json!({"type":"tool_use","id":id,"name":tool,"input":{}}),
                    &json!({"type":"input_json_delta","partial_json":args.to_string()}),
                    "tool_use",
                )
            });
            ResponseTemplate::new(200).set_body_raw(data, "text/event-stream")
        })
        .expect(if requested { 3 } else { 2 })
        .mount(&server)
        .await;
    let out = fixture
        .command(&server.uri())
        .args(["--permission-mode", "accept-edits", "Write the fixture."])
        .output()
        .await
        .expect("run diagnostic session");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = server.received_requests().await.expect("captured requests");
    let bodies: Vec<Value> = requests
        .iter()
        .map(|r| r.body_json().expect("request body"))
        .collect();
    let final_turn = &bodies.last().expect("completed round")["messages"];
    let displayed = final_turn.to_string();
    if patch {
        assert!(fixture.root.join("clean.diag").is_file());
        assert!(fixture.root.join("new/nested/created.diag").is_file());
        assert!(displayed.contains("missing.diag"));
    }
    if deny_read {
        assert!(!displayed.contains("type mismatch in edited file"));
        assert!(!displayed.contains("Language-server output"));
        if requested {
            assert!(displayed.contains("requires read access"));
        }
        return;
    }
    assert_eq!(
        displayed.matches("type mismatch in edited file").count(),
        1,
        "{displayed}"
    );
    assert!(displayed.contains("1 additional diagnostics omitted"));
    if requested {
        assert!(
            !bodies[1]["messages"]
                .to_string()
                .contains("type mismatch in edited file")
        );
        assert!(displayed.contains("query-fixture"));
    } else {
        assert!(displayed.contains("Language-server output"));
    }
}

#[tokio::test]
async fn post_edit_diagnostics_deliver_one_capped_notice_or_wait_for_the_model_request() {
    for mode in ["auto", "on_request"] {
        for patch in [false, true] {
            diagnostic_round(mode, false, patch).await;
            diagnostic_round(mode, true, patch).await;
        }
    }
}

#[tokio::test]
async fn instruction_imports_reach_the_frozen_request_under_host_authority() {
    let server = MockServer::start().await;
    let project = Fixture::new();
    let personal = Fixture::new();
    std::fs::write(personal.root.join("personal.md"), "Outside import fixture.").unwrap();
    std::fs::write(
        project.root.join("CLAUDE.md"),
        format!(
            "Read @inside.md and @{}",
            personal.root.join("personal.md").display()
        ),
    )
    .unwrap();
    std::fs::write(project.root.join("inside.md"), "Imported project fixture.").unwrap();
    std::fs::create_dir(project.root.join(".verona")).unwrap();
    std::fs::write(
        project.root.join(".verona/config.toml"),
        format!(
            "[instructions]\nprecedence='agents_last'\nexternal_imports=['{}']\n",
            personal.root.join("personal.md").display()
        ),
    )
    .unwrap();
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(2)
        .mount(&server)
        .await;
    for allow in [false, true] {
        if allow {
            std::fs::create_dir_all(project.root.join("home/config")).unwrap();
            std::fs::write(
                project.root.join("home/config/config.toml"),
                format!(
                    "[instructions]\nexternal_imports=['{}']\n",
                    personal.root.join("personal.md").display()
                ),
            )
            .unwrap();
        }
        let output = project
            .command(&server.uri())
            .arg("Describe the project.")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let req = server.received_requests().await.unwrap().pop().unwrap();
        let body: Value = req.body_json().unwrap();
        let system = body["system"].to_string();
        assert!(
            system.find("Imported project fixture.").unwrap()
                < system.find("Use the fixture greeting.").unwrap()
        );
        assert_eq!(system.contains("Outside import fixture."), allow);
    }
}

#[tokio::test]
async fn a_claude_only_project_loads_its_instructions_and_can_disable_that_source() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(2)
        .mount(&server)
        .await;
    let fixture = Fixture::new();
    std::fs::create_dir(fixture.root.join(".claude")).unwrap();
    std::fs::rename(
        fixture.root.join("AGENTS.md"),
        fixture.root.join(".claude/CLAUDE.md"),
    )
    .unwrap();
    for enabled in [true, false] {
        let output = fixture
            .command(&server.uri())
            .args([
                "fixture prompt",
                "-c",
                &format!("instructions.sources.claude={enabled}"),
            ])
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let requests = server.received_requests().await.unwrap();
    for (request, enabled) in requests.iter().zip([true, false]) {
        let body: Value = request.body_json().unwrap();
        assert_eq!(
            body["system"]
                .to_string()
                .contains("Use the fixture greeting."),
            enabled
        );
    }
}

async fn image_tool_round(tool: &'static str, deny_read: bool) {
    let server = responses_server().await;
    let fixture = Fixture::new();
    std::fs::write(
        fixture.root.join("capture"),
        include_bytes!("fixtures/image-read/two-pixels.png"),
    )
    .expect("extensionless screenshot");
    if deny_read {
        let dir = fixture.root.join("home/config");
        std::fs::create_dir_all(&dir).expect("host config");
        std::fs::write(
            dir.join("config.toml"),
            "[[permissions.rules]]\neffect='deny'\ntool={name='read'}\n",
        )
        .expect("deny reads");
    }
    let first = responses_reply(
        &json!({"type":"function_call","id":"fc_img","call_id":"call-img","name":tool,"arguments":r#"{"path":"capture"}"#,"status":"completed"}),
    );
    let last = responses_reply(
        &json!({"type":"message","id":"msg_img","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Done.","annotations":[]}]}),
    );
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(move |request: &wiremock::Request| {
            let value: Value = request.body_json().expect("Responses body");
            if value["input"]
                .as_array()
                .expect("input")
                .iter()
                .any(|item| item["type"] == "function_call_output")
            {
                last.clone()
            } else {
                first.clone()
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    let out = fixture
        .command(&server.uri())
        .env_remove("ANTHROPIC_API_KEY")
        .env("OPENAI_API_KEY", "fixture-image-key")
        .env("OPENAI_BASE_URL", format!("{}/v1", server.uri()))
        .args(["Look at capture."])
        .output()
        .await
        .expect("run CLI");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requests = server.received_requests().await.expect("captured requests");
    let first: Value = requests[0].body_json().expect("first turn");
    assert!(
        first["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .any(|t| t["name"] == tool)
    );
    let followup: Value = requests[1].body_json().expect("following turn");
    let output = &followup["input"]
        .as_array()
        .expect("input")
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .expect("tool output")["output"];
    if deny_read {
        assert!(output.to_string().contains("Permission denied"));
        assert!(!output.to_string().contains("data:image"));
    } else {
        assert!(
            output
                .as_array()
                .expect("native blocks")
                .iter()
                .any(|part| part["type"] == "input_image"
                    && part["image_url"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("data:image/png;base64,"))),
            "{output}"
        );
    }
}

#[tokio::test]
async fn image_tools_reach_the_next_responses_request_and_respect_read_denials() {
    image_tool_round("read", false).await;
    image_tool_round("view_image", false).await;
    image_tool_round("view_image", true).await;
}

#[path = "run/cache.rs"]
mod cache;

#[path = "run/sessions.rs"]
mod sessions;

#[path = "run/serve.rs"]
mod serve;

#[cfg(unix)]
#[path = "run/interrupt.rs"]
mod interrupt;

#[path = "run/acp.rs"]
mod acp;
