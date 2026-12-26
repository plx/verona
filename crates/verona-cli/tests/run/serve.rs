//! Real process pipes, shutdown, read-only replay and Unix clients (#295, #1066, #1071).
#[cfg(unix)]
#[path = "agent_model.rs"]
mod agent_model;
#[path = "approval_timeout.rs"]
mod approval_timeout;
#[path = "catalog_resume.rs"]
pub(super) mod catalog_resume;
#[path = "child_catalog.rs"]
mod child_catalog;
#[cfg(unix)]
#[path = "child_setup.rs"]
mod child_setup;
#[path = "edit_epoch.rs"]
mod edit_epoch;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "sandbox/network.rs"]
mod egress_sandbox;
#[path = "mcp_elicitation.rs"]
mod elicitation;
#[path = "interrupted_answer.rs"]
mod interrupted_answer;
#[path = "mcp_provenance.rs"]
mod mcp_provenance;
#[path = "missing_instructions.rs"]
mod missing_instructions;
#[path = "model_overrides.rs"]
mod model_overrides;
#[path = "plan_handoff.rs"]
mod plan_handoff;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "sandbox/retry.rs"]
mod sandbox;
#[path = "scope_inspection.rs"]
pub(super) mod scope_inspection;
#[path = "search_epoch.rs"]
mod search_epoch;
#[path = "search_withdrawal.rs"]
mod search_withdrawal;
#[path = "serve_errors.rs"]
mod serve_errors;
#[cfg(unix)]
#[path = "serve_resume.rs"]
mod serve_resume;
#[path = "serve_setup_errors.rs"]
pub(super) mod setup_errors;
#[cfg(unix)]
#[path = "startup_instructions.rs"]
pub(super) mod startup_instructions;
#[path = "telemetry/content.rs"]
mod telemetry_content;
#[cfg(unix)]
#[path = "tool_progress.rs"]
mod tool_progress;
#[path = "web_summary_events.rs"]
mod web_summary_events;

use super::{
    Fixture, Mock, MockServer, ResponseTemplate, method, response,
    telemetry::{host_only, setup_warnings},
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
    time::timeout,
};

pub(super) const DEADLINE: Duration = Duration::from_secs(20);

struct Client<R, W> {
    input: W,
    lines: Lines<R>,
}

impl<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin> Client<R, W> {
    async fn send(&mut self, id: u32, method: &str, params: Value) {
        let frame = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        self.input
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .expect("write request frame");
    }

    async fn until(&mut self, mut predicate: impl FnMut(&Value) -> bool) -> Value {
        self.matching(|json| {
            assert!(json.get("error").is_none(), "{json}");
            predicate(json)
        })
        .await
    }

    /// Reads the reply to request `id`, which may be an error.
    async fn reply(&mut self, id: u32) -> Value {
        self.matching(|n| n["id"] == id).await
    }

    /// Reads frames, errors included, until one matches.
    async fn matching(&mut self, mut predicate: impl FnMut(&Value) -> bool) -> Value {
        timeout(DEADLINE, async {
            loop {
                let line = self
                    .lines
                    .next_line()
                    .await
                    .expect("read server stdout")
                    .expect("server closed");
                let json: Value =
                    serde_json::from_str(&line).expect("stdout is exclusively JSON-RPC");
                assert_eq!(json["jsonrpc"], "2.0", "{json}");
                if predicate(&json) {
                    return json;
                }
            }
        })
        .await
        .expect("server response deadline")
    }

    async fn initialize(&mut self) {
        self.send(
            1,
            "initialize",
            json!({"version":1,"capabilities":["pending_approvals","live_previews"]}),
        )
        .await;
        let hello = self.until(|n| n["id"] == 1).await;
        assert_eq!(
            hello["result"]["capabilities"],
            json!(["live_previews", "pending_approvals"])
        );
    }

    async fn prompt(&mut self) -> Value {
        self.initialize().await;
        self.send(2, "session/start_session", json!({"command_id":"start"}))
            .await;
        let session = self.until(|n| n["id"] == 2).await["result"]["session"].clone();
        assert!(session.is_string());
        self.send(3, "session/subscribe", json!({"session":session}))
            .await;
        self.until(|n| n["id"] == 3).await;
        self.send(4, "session/send_message", json!({"command_id":"ask","session":session,"content":[{"kind":"text","text":"Greet me."}]})).await;
        session
    }
}

fn stdio(
    fixture: &Fixture,
    url: &str,
    credentials: bool,
) -> (Child, Client<BufReader<ChildStdout>, ChildStdin>) {
    let mut command = fixture.subcommand(url, "serve");
    if !credentials {
        command.env_remove("ANTHROPIC_API_KEY");
    }
    start_client(&mut command)
}

fn start_client(
    command: &mut tokio::process::Command,
) -> (Child, Client<BufReader<ChildStdout>, ChildStdin>) {
    let mut child = command.spawn().expect("start verona serve");
    let client = Client {
        input: child.stdin.take().expect("piped stdin"),
        lines: BufReader::new(child.stdout.take().expect("piped stdout")).lines(),
    };
    (child, client)
}

async fn open_stdio_session(command: &mut tokio::process::Command) -> std::process::Output {
    let start = json!({"command_id":"start"});
    open_stdio(command, "session/start_session", start).await
}

/// Serves one client that opens a session with `method` and then leaves.
async fn open_stdio(
    command: &mut tokio::process::Command,
    method: &str,
    params: Value,
) -> std::process::Output {
    let (child, mut client) = start_client(command);
    client.initialize().await;
    client.send(2, method, params).await;
    let opened = client.until(|n| n["id"] == 2).await;
    assert!(opened["result"]["session"].is_string(), "{opened}");
    drop(client);
    let output = timeout(DEADLINE, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    output
}

/// Serves one client whose first session fails to open and whose second opens
/// after `fix`, and returns the JSON log.
async fn retried_build(fixture: &Fixture, fix: impl FnOnce()) -> String {
    let mut command = fixture.subcommand("http://127.0.0.1:1", "serve");
    let (child, mut client) = start_client(command.args(["--stdio", "--log-format=json"]));
    client.initialize().await;
    client
        .send(2, "session/start_session", json!({"command_id":"start"}))
        .await;
    let failed = client.reply(2).await;
    assert_eq!(
        failed["error"]["data"]["error"]["kind"], "internal",
        "{failed}"
    );
    fix();
    client
        .send(3, "session/start_session", json!({"command_id":"retry"}))
        .await;
    let opened = client.until(|n| n["id"] == 3).await;
    assert!(opened["result"]["session"].is_string(), "{opened}");
    drop(client);
    let output = timeout(DEADLINE, child.wait_with_output())
        .await
        .expect("the server exits when its input closes")
        .expect("wait for the server");
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stderr).unwrap()
}

#[tokio::test]
#[cfg(unix)]
async fn terminal_stderr_never_opts_a_service_into_private_logging() {
    let fixture = Fixture::new();
    let mut command = super::telemetry::terminal(&fixture, "http://127.0.0.1:1");
    let output = open_stdio_session(command.args(["serve", "--stdio", "--quiet"])).await;
    assert!(output.stderr.is_empty(), "{output:?}");
}

#[tokio::test]
async fn telemetry_profile_warnings_reach_stderr_outside_the_stdio_protocol() {
    let fixture = super::telemetry::profile_fixture();
    let mut command = fixture.subcommand("http://127.0.0.1:1", "serve");
    command.env(verona_types::LOG_PRIVATE_ENV_VAR, "1");
    let output = open_stdio_session(command.args(["--stdio", "--log-level", "warn"])).await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    for message in super::telemetry::PROFILE_WARNINGS {
        assert!(stderr.contains(message), "{stderr}");
    }
    assert_eq!(stderr.lines().count(), 3, "{stderr}");
    assert!(
        !stderr.contains("WARN fake event") && !stderr.contains("fixture-native.md"),
        "{stderr}"
    );
}

#[tokio::test]
async fn automatic_discovery_respects_the_service_sink_and_explicit_inspection_keeps_details() {
    let fixture = Fixture::new();
    let url = "http://127.0.0.1:1";
    for name in [
        ".verona/commands/private-command.md",
        ".verona/skills/private-skill/SKILL.md",
    ] {
        let path = fixture.root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "---\ndescription: broken\nrejected-source-text").unwrap();
    }
    let list = fixture
        .subcommand(url, "commands")
        .args(["list", "--json"])
        .output()
        .await
        .unwrap();
    assert!(list.status.success(), "{list:?}");
    assert!(
        serde_json::from_slice::<Value>(&list.stdout)
            .unwrap()
            .is_array()
    );
    assert!(
        String::from_utf8(list.stderr)
            .unwrap()
            .contains("private-command.md")
    );

    for sink in ["stderr", "file", "quiet"] {
        let mut command = fixture.subcommand(url, "serve");
        command.args(["--stdio", "--log-format=json"]);
        if sink == "file" {
            command.args(["--log-file", "discovery.jsonl"]);
        }
        let level = if sink == "quiet" {
            "--quiet"
        } else {
            "--log-level=warn"
        };
        let output = open_stdio_session(command.arg(level)).await;
        let stderr = String::from_utf8(output.stderr).unwrap();
        if sink == "quiet" {
            assert!(stderr.is_empty(), "{stderr}");
            continue;
        }
        let log = if sink == "file" {
            assert!(stderr.is_empty(), "{stderr}");
            std::fs::read_to_string(fixture.root.join("discovery.jsonl")).unwrap()
        } else {
            stderr
        };
        let events: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len(), 2, "{log}");
        for event in &events {
            assert_eq!(event["target"], "verona::run::setup");
            assert_eq!(event["level"], "WARN");
        }
        assert_eq!(events[0]["fields"]["message"], "skipping invalid skill");
        assert_eq!(events[0]["fields"]["failure"], "Invalid");
        assert_eq!(events[0]["fields"]["path"], verona_types::secret::REDACTED);
        assert_eq!(
            events[1]["fields"]["message"],
            "command discovery reported problems; run `verona commands list` for details"
        );
        assert_eq!(events[1]["fields"]["count"], 1);
        for hidden in ["private-command", "private-skill", "rejected-source-text"] {
            assert!(!log.contains(hidden), "{log}");
        }
    }
}

#[tokio::test]
async fn a_host_only_section_in_the_project_file_is_logged_outside_the_stdio_protocol() {
    let fixture = Fixture::new();
    std::fs::create_dir_all(fixture.root.join(".verona")).unwrap();
    std::fs::write(
        fixture.root.join(".verona/config.toml"),
        "[sandbox]\nenabled = true\n",
    )
    .unwrap();
    let mut command = fixture.subcommand("http://127.0.0.1:1", "serve");
    let output = open_stdio_session(command.args(["--stdio", "--log-format=json"])).await;
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        setup_warnings(&stderr),
        [host_only("project", "sandbox")],
        "{stderr}"
    );
}

#[tokio::test]
async fn a_retried_build_logs_only_the_configuration_warnings_the_process_has_not_shown() {
    let fixture = Fixture::new();
    let config = fixture.root.join(".verona/config.toml");
    std::fs::create_dir_all(fixture.root.join(".verona")).unwrap();
    // The build reads `editing` after it installs the log.
    std::fs::write(
        &config,
        "[web_search]\nhosted = true\n[editing]\ndefault = 1\n",
    )
    .unwrap();
    let stderr = retried_build(&fixture, || {
        // The edit moves the section to another line and adds a second one.
        // One build warns in name order, so `web_search` leads only if the
        // failed build logged it.
        std::fs::write(&config, "[sandbox]\n\n[web_search]\nhosted = true\n").unwrap();
    })
    .await;
    assert_eq!(
        setup_warnings(&stderr),
        [
            host_only("project", "web_search"),
            // Why the first build failed.
            setup_errors::could_not_open("project"),
            host_only("project", "sandbox")
        ],
        "{stderr}"
    );
}

#[tokio::test]
async fn stdio_runs_a_prompt_and_replays_the_recorded_result_without_credentials() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = Fixture::new();
    let (mut child, mut client) = stdio(&fixture, &server.uri(), true);
    let session = client.prompt().await;
    let receipt = client.until(|n| n["params"]["command"] == "ask").await;
    let finished = |n: &Value| n["params"]["event"]["type"] == "invocation_finished";
    let final_event = client.until(finished).await;
    assert!(
        final_event["params"]["event"]["output"]
            .to_string()
            .contains("Hello.")
    );
    drop(client);
    assert!(
        timeout(DEADLINE, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let (mut offline, mut replay) = stdio(&fixture, &server.uri(), false);
    replay.initialize().await;
    replay
        .send(
            2,
            "session/subscribe",
            json!({"session":session,"after":receipt["params"]["seq"]}),
        )
        .await;
    assert_eq!(replay.until(finished).await, final_event);
    replay
        .until(|n| n["method"] == "session/subscription_closed")
        .await;
    drop(replay);
    assert!(
        timeout(DEADLINE, offline.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[tokio::test]
async fn a_batch_that_sets_plan_mode_applies_it_before_its_message() {
    const ROUNDS: usize = 40;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .mount(&server)
        .await;
    let fixture = Fixture::new();
    let (mut child, mut client) = stdio(&fixture, &server.uri(), true);
    let session = client.prompt().await;
    let finished = |n: &Value| n["params"]["event"]["type"] == "invocation_finished";
    client.until(finished).await;
    let mut late = Vec::new();
    for round in 0..ROUNDS {
        let mode = |name: &str, mode: &str| {
            json!({"command_id":format!("{name}/{round}"),"session":session,
                "control":{"kind":"permission_mode","mode":mode}})
        };
        let reset = mode("reset", "default");
        client.send(5, "session/set_control", reset).await;
        client.until(|n| n["id"] == 5).await;
        // Without request IDs, the batch gets no reply. Its events show it.
        let batch = json!([
            {"jsonrpc":"2.0","method":"session/set_control","params":mode("plan", "plan")},
            {"jsonrpc":"2.0","method":"session/send_message","params":{
                "command_id":format!("message/{round}"),"session":session,
                "content":[{"kind":"text","text":"Plan it."}]}},
        ]);
        let frame = format!("{batch}\n");
        client.input.write_all(frame.as_bytes()).await.unwrap();
        let mut order = Vec::new();
        client
            .until(|n| {
                order.extend(n["params"]["command"].as_str().map(str::to_owned));
                finished(n)
            })
            .await;
        // The event of the reset can follow its reply.
        order.retain(|command| *command != format!("reset/{round}"));
        if order != [format!("plan/{round}"), format!("message/{round}")] {
            late.push(order);
        }
    }
    assert!(late.is_empty(), "applied in another order: {late:?}");
    drop(client);
    let status = timeout(DEADLINE, child.wait()).await.unwrap().unwrap();
    assert!(status.success());
}

#[cfg(unix)]
async fn delayed_provider() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(60))
                .set_body_raw(response(), "text/event-stream"),
        )
        .mount(&server)
        .await;
    server
}

#[cfg(unix)]
pub(super) fn signal(child: &Child, name: &str) {
    assert!(
        std::process::Command::new("kill")
            .arg(name)
            .arg(child.id().expect("live process ID").to_string())
            .status()
            .expect("send the signal")
            .success()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sigint_with_an_open_stdin_pipe_settles_an_active_turn_before_exit() {
    let server = delayed_provider().await;
    let fixture = Fixture::new();
    let (mut child, mut client) = stdio(&fixture, &server.uri(), true);
    let session = client.prompt().await;
    client
        .until(|n| n["params"]["event"]["type"] == "invocation_started")
        .await;
    signal(&child, "-INT");
    assert_eq!(
        timeout(DEADLINE, child.wait())
            .await
            .unwrap()
            .unwrap()
            .code(),
        Some(130)
    );
    drop(client);

    let (mut offline, mut replay) = stdio(&fixture, &server.uri(), false);
    replay.initialize().await;
    replay
        .send(2, "session/subscribe", json!({"session":session}))
        .await;
    let event = replay
        .until(|n| n["params"]["event"]["type"] == "invocation_finished")
        .await;
    assert_eq!(event["params"]["event"]["outcome"]["kind"], "interrupted");
    drop(replay);
    assert!(
        timeout(DEADLINE, offline.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_stops_the_server_while_the_first_open_waits_for_an_mcp_handshake() {
    let fixture = Fixture::new();
    let started = fixture.root.join("mcp-started");
    let config = fixture.root.join("home/config");
    std::fs::create_dir_all(&config).expect("host configuration directory");
    // The MCP server reads its input but never answers `initialize`.
    let silent = "import pathlib, sys; pathlib.Path(sys.argv[1]).touch(); sys.stdin.read()";
    std::fs::write(
        config.join("config.toml"),
        format!(
            "[mcp.servers.silent]\ncommand='python3'\nargs=['-c','{silent}','{}']\n",
            started.display()
        ),
    )
    .expect("configure a silent MCP server");
    let (mut child, mut client) = stdio(&fixture, "http://127.0.0.1:1", true);
    client.initialize().await;
    client
        .send(2, "session/start_session", json!({"command_id":"start"}))
        .await;
    timeout(DEADLINE, async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the first open starts the configured MCP server");
    // The connection keeps answering while the engine is built.
    let other = verona_model::id::IdGen::next_id::<verona_model::id::SessionId>(
        &verona_model::id::SystemIdGen,
    );
    client
        .send(3, "session/unsubscribe", json!({"session":other}))
        .await;
    assert_eq!(
        client.until(|n| n["id"] == 3).await["result"]["session"],
        json!(other)
    );
    signal(&child, "-TERM");
    // The handshake would time out after 30 seconds.
    let status = timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("SIGTERM stops the server during the MCP handshake")
        .expect("wait for the server");
    assert_eq!(status.code(), Some(0));
    drop(client);
}

/// A credential helper that is still running when a test stops Verona.
/// It leads a process group of its own.
#[cfg(unix)]
pub(super) struct SlowHelper {
    /// Holds the helper's process ID once it runs.
    started: std::path::PathBuf,
}

#[cfg(unix)]
impl SlowHelper {
    /// Configures the helper as the only source of the provider's key.
    pub(super) fn configure(fixture: &Fixture) -> Self {
        let started = fixture.root.join("helper-started");
        let helper = fixture.root.join("helper.sh");
        // The helper records its process ID, then sleeps past the tests'
        // bounds before it prints a key.
        std::fs::write(
            &helper,
            "echo $$ > \"$1.partial\" && mv \"$1.partial\" \"$1\"\nsleep 60\necho helper-key\n",
        )
        .expect("write the credential helper");
        let config = fixture.root.join("home/config");
        std::fs::create_dir_all(&config).expect("host configuration directory");
        std::fs::write(
            config.join("config.toml"),
            format!(
                "[credentials.anthropic]\nhelper=['sh','{}','{}']\nhelper_timeout_secs=120\n",
                helper.display(),
                started.display()
            ),
        )
        .expect("configure a slow credential helper");
        Self { started }
    }

    /// Waits until the helper runs and returns the ID of its process group.
    pub(super) async fn group(&self) -> String {
        timeout(DEADLINE, async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(&self.started) {
                    break pid.trim().to_owned();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Verona runs the credential helper")
    }
}

/// Waits until every process in `group` has exited. A zombie has: whoever
/// adopted it has not reaped it yet.
#[cfg(unix)]
pub(super) async fn group_ends(group: &str) {
    let running = || {
        let listed = std::process::Command::new("ps")
            .args(["-A", "-o", "pgid=", "-o", "stat="])
            .output()
            .expect("list processes");
        assert!(listed.status.success(), "{listed:?}");
        String::from_utf8_lossy(&listed.stdout).lines().any(|line| {
            let mut fields = line.split_whitespace();
            fields.next() == Some(group) && fields.next().is_some_and(|stat| !stat.starts_with('Z'))
        })
    };
    timeout(Duration::from_secs(5), async {
        while running() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the process group outlived Verona");
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_stops_the_server_while_the_first_open_waits_for_a_credential_helper() {
    let fixture = Fixture::new();
    let helper = SlowHelper::configure(&fixture);
    let (mut child, mut client) = stdio(&fixture, "http://127.0.0.1:1", false);
    client.initialize().await;
    client
        .send(2, "session/start_session", json!({"command_id":"start"}))
        .await;
    let group = helper.group().await;
    // The connection keeps answering while the helper runs.
    let other = verona_model::id::IdGen::next_id::<verona_model::id::SessionId>(
        &verona_model::id::SystemIdGen,
    );
    client
        .send(3, "session/unsubscribe", json!({"session":other}))
        .await;
    assert_eq!(
        client.until(|n| n["id"] == 3).await["result"]["session"],
        json!(other)
    );
    signal(&child, "-TERM");
    let status = timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("SIGTERM stops the server while the credential helper runs")
        .expect("wait for the server");
    assert_eq!(status.code(), Some(0));
    // The server killed the helper, which has not reached its own deadline.
    group_ends(&group).await;
    drop(client);
}

#[cfg(unix)]
#[tokio::test]
async fn stopping_an_acp_server_kills_a_running_credential_helper() {
    let fixture = Fixture::new();
    let helper = SlowHelper::configure(&fixture);
    let mut command = fixture.subcommand("http://127.0.0.1:1", "serve");
    command.arg("--acp").env_remove("ANTHROPIC_API_KEY");
    let (mut child, mut editor) = start_client(&mut command);
    editor
        .send(
            1,
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{}}),
        )
        .await;
    editor.until(|n| n["id"] == 1).await;
    editor
        .send(
            2,
            "session/new",
            json!({"cwd":fixture.root.canonicalize().expect("project directory"),"mcpServers":[]}),
        )
        .await;
    let group = helper.group().await;
    signal(&child, "-TERM");
    let status = timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("SIGTERM stops the server while the credential helper runs")
        .expect("wait for the server");
    assert_eq!(status.code(), Some(0));
    group_ends(&group).await;
    drop(editor);
}

#[cfg(unix)]
#[tokio::test]
async fn stopping_a_socket_server_kills_a_running_credential_helper() {
    let fixture = Fixture::new();
    let helper = SlowHelper::configure(&fixture);
    let dir = tempfile::tempdir_in("/tmp").expect("socket directory");
    let path = dir.path().join("verona.sock");
    let mut child = fixture
        .subcommand("http://127.0.0.1:1", "serve")
        .env_remove("ANTHROPIC_API_KEY")
        .arg("--socket")
        .arg(&path)
        .spawn()
        .expect("start verona serve");
    let mut client = socket_client(socket_stream(&path).await);
    client.initialize().await;
    client
        .send(2, "session/start_session", json!({"command_id":"start"}))
        .await;
    let group = helper.group().await;
    signal(&child, "-INT");
    let status = timeout(Duration::from_secs(10), child.wait())
        .await
        .expect("SIGINT stops the server while the credential helper runs")
        .expect("wait for the server");
    assert_eq!(status.code(), Some(130));
    group_ends(&group).await;
    drop(client);
}

#[tokio::test]
async fn an_open_that_failed_on_invalid_project_configuration_succeeds_once_it_is_fixed() {
    let fixture = Fixture::new();
    let config = fixture.root.join(".verona/config.toml");
    std::fs::create_dir_all(fixture.root.join(".verona")).expect("project configuration directory");
    std::fs::write(&config, "[editing\n").expect("write invalid project configuration");
    let (mut child, mut client) = stdio(&fixture, "http://127.0.0.1:1", true);
    client.initialize().await;
    client
        .send(2, "session/start_session", json!({"command_id":"start"}))
        .await;
    let failed = client.reply(2).await;
    let error = &failed["error"]["data"]["error"];
    assert_eq!(error["kind"], "internal", "{failed}");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("the project configuration file, line 1")),
        "{failed}"
    );
    std::fs::write(&config, "").expect("fix project configuration");
    client
        .send(3, "session/start_session", json!({"command_id":"retry"}))
        .await;
    let opened = client.until(|n| n["id"] == 3).await;
    assert!(opened["result"]["session"].is_string(), "{opened}");
    drop(client);
    let status = timeout(DEADLINE, child.wait())
        .await
        .expect("the server exits when its input closes")
        .expect("wait for the server");
    assert!(status.success());
}

/// The server refuses the opens that need the rules, and keeps running (#1353).
#[tokio::test]
async fn a_rule_that_cannot_be_used_refuses_an_open_before_any_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(0)
        .mount(&server)
        .await;
    let fixture = Fixture::new();
    // Record a session with rules that can be used.
    let start = json!({"command_id":"start"});
    let (child, mut client) = stdio(&fixture, &server.uri(), true);
    client.initialize().await;
    client.send(2, "session/start_session", start.clone()).await;
    let opened = client.until(|n| n["id"] == 2).await;
    let session = opened["result"]["session"].clone();
    assert!(session.is_string(), "{opened}");
    drop(client);
    let stopped = timeout(DEADLINE, child.wait_with_output()).await;
    let output = stopped.expect("the server exits").expect("wait for it");
    assert!(output.status.success(), "{output:?}");

    let config = fixture.root.join(".verona/config.toml");
    std::fs::create_dir_all(fixture.root.join(".verona")).expect("project configuration directory");
    std::fs::write(
        &config,
        "[[permissions.rules]]\neffect = 'deny'\ntool = { glob = '{a' }\n",
    )
    .expect("write the rule");
    let (mut child, mut client) = stdio(&fixture, &server.uri(), true);
    client.initialize().await;
    let resume = json!({"command_id":"resume","session":session});
    for (id, method, params) in [
        (2, "session/start_session", &start),
        (3, "session/resume_session", &resume),
    ] {
        client.send(id, method, params.clone()).await;
        let failed = client.reply(id).await;
        let message = failed["error"]["data"]["error"]["message"].as_str();
        assert!(
            message.is_some_and(|message| {
                message
                    .strip_prefix(
                        "checking permissions.rules[0] from the project configuration file, ",
                    )
                    .is_some_and(|rest| {
                        rest.starts_with("line 1, ")
                            && rest.contains(": rule 0 of the project rules")
                    })
            }),
            "{failed}"
        );
    }
    // Reading the session needs no rules.
    client
        .send(4, "session/subscribe", json!({"session":session}))
        .await;
    let read = client.reply(4).await;
    assert!(read.get("error").is_none(), "{read}");

    std::fs::write(&config, "").expect("remove the rule");
    client.send(5, "session/resume_session", resume).await;
    let opened = client.until(|n| n["id"] == 5).await;
    assert_eq!(opened["result"]["session"], session, "{opened}");
    drop(client);
    let status = timeout(DEADLINE, child.wait())
        .await
        .expect("the server exits when its input closes")
        .expect("wait for the server");
    assert!(status.success());
}

#[tokio::test]
async fn an_open_that_no_provider_can_serve_gives_the_reason_for_each_one() {
    let fixture = Fixture::new();
    let mut command = fixture.subcommand("http://127.0.0.1:1", "serve");
    command.args([
        "-c",
        r#"providers.anthropic.roles.main.model="no-such-model""#,
    ]);
    let (_child, mut client) = start_client(&mut command);
    client.initialize().await;
    client
        .send(2, "session/start_session", json!({"command_id":"start"}))
        .await;
    let failed = client.reply(2).await;
    let message = failed["error"]["data"]["error"]["message"].as_str();
    assert!(
        message.is_some_and(|message| {
            message.contains("anthropic: no-such-model is not in the catalog")
                && message.contains("; openai: unavailable (no credentials for provider `openai`")
                && !message.contains("models refresh")
        }),
        "{failed}"
    );

    // The next open loads the catalog again.
    super::saved_catalog::save(
        &fixture.root.join("home"),
        verona_catalog::snapshot::SNAPSHOT_JSON,
        verona_catalog::snapshot::SNAPSHOT_CHANGED,
    );
    client
        .send(3, "session/start_session", json!({"command_id":"again"}))
        .await;
    let failed = client.reply(3).await;
    let message = failed["error"]["data"]["error"]["message"].as_str();
    assert!(
        message.is_some_and(|message| message
            .ends_with("; `verona models refresh` may add a model that the catalog lacks")),
        "{failed}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn opens_during_one_engine_build_share_its_result_and_a_failed_build_is_retried() {
    let fixture = Fixture::new();
    let config = fixture.root.join("home/config");
    std::fs::create_dir_all(&config).expect("host configuration directory");
    // Each engine build launches this MCP server once. It records the
    // launch, waits for a release file, then exits if `fail` exists or else
    // serves the fixture.
    let server = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../verona-mcp/tests/fixtures/server.py");
    let gate = "echo launched >> launches; while [ ! -e release ]; do sleep 0.02; done; \
        rm release; if [ -e fail ]; then exit 3; fi; exec python3 \"$0\" legacy";
    std::fs::write(
        config.join("config.toml"),
        format!(
            "[mcp.servers.gated]\ncommand='sh'\nargs=['-c','{gate}','{}']\n",
            server.display()
        ),
    )
    .expect("configure a gated MCP server");
    std::fs::write(config.join("fail"), "").expect("make the first build fail");
    let (mut child, mut client) = stdio(&fixture, "http://127.0.0.1:1", true);
    client.initialize().await;

    let [first, second] = open_twice_during_one_build(&mut client, &config, 2, 1).await;
    let error = &first["error"]["data"]["error"];
    assert_eq!(error["kind"], "internal", "{first}");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("MCP server gated")),
        "{first}"
    );
    assert_eq!(second["error"]["data"]["error"], *error, "{second}");

    std::fs::remove_file(config.join("fail")).expect("let the next build succeed");
    let opened = open_twice_during_one_build(&mut client, &config, 5, 2).await;
    for reply in &opened {
        assert!(reply["result"]["session"].is_string(), "{reply}");
    }
    assert_ne!(
        opened[0]["result"]["session"],
        opened[1]["result"]["session"]
    );

    // The successful build is kept.
    client
        .send(8, "session/start_session", json!({"command_id":"open-8"}))
        .await;
    let reply = client.until(|n| n["id"] == 8).await;
    assert!(reply["result"]["session"].is_string(), "{reply}");
    assert_eq!(launches(&config), 2);
    drop(client);
    let status = timeout(DEADLINE, child.wait())
        .await
        .expect("the server exits when its input closes")
        .expect("wait for the server");
    assert!(status.success());
}

/// Sends request `id` to open a session, waits until its engine build has
/// launched the gated MCP server for the `launch`th time, and sends request
/// `id + 1` to open another. Releases the server once the connection has
/// dispatched both opens, and returns both replies.
#[cfg(unix)]
async fn open_twice_during_one_build<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    client: &mut Client<R, W>,
    gate: &std::path::Path,
    id: u32,
    launch: usize,
) -> [Value; 2] {
    let open = |id: u32| json!({"command_id":format!("open-{id}")});
    client.send(id, "session/start_session", open(id)).await;
    timeout(DEADLINE, async {
        while launches(gate) < launch {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the open starts an engine build");
    client
        .send(id + 1, "session/start_session", open(id + 1))
        .await;
    // Frames are dispatched in order, so once a later request is answered,
    // the second open is waiting for the build.
    let other = verona_model::id::IdGen::next_id::<verona_model::id::SessionId>(
        &verona_model::id::SystemIdGen,
    );
    client
        .send(id + 2, "session/unsubscribe", json!({"session":other}))
        .await;
    client.until(|n| n["id"] == id + 2).await;
    std::fs::write(gate.join("release"), "").expect("release the MCP server");
    let mut replies = [Value::Null, Value::Null];
    client
        .matching(|n| {
            if n["id"] == id {
                replies[0] = n.clone();
            } else if n["id"] == id + 1 {
                replies[1] = n.clone();
            }
            replies.iter().all(|reply| !reply.is_null())
        })
        .await;
    assert_eq!(launches(gate), launch, "the two opens shared one build");
    replies
}

/// How many times the gated MCP server has been launched.
#[cfg(unix)]
fn launches(gate: &std::path::Path) -> usize {
    std::fs::read_to_string(gate.join("launches"))
        .unwrap_or_default()
        .lines()
        .count()
}

#[cfg(unix)]
async fn socket_stream(path: &std::path::Path) -> tokio::net::UnixStream {
    timeout(DEADLINE, async {
        loop {
            match tokio::net::UnixStream::connect(path).await {
                Ok(stream) => break stream,
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(err) => panic!("connect: {err}"),
            }
        }
    })
    .await
    .unwrap()
}

#[cfg(unix)]
fn socket_client(
    stream: tokio::net::UnixStream,
) -> Client<BufReader<tokio::net::unix::OwnedReadHalf>, tokio::net::unix::OwnedWriteHalf> {
    let (read, input) = stream.into_split();
    Client {
        input,
        lines: BufReader::new(read).lines(),
    }
}

/// Sends a request and closes the connection before the server can reply.
///
/// The request has no line break at its end, so the server answers it only
/// once it has read the end of the stream, and the client is gone by then. A
/// client that only stops reading is not enough: macOS drops what the server
/// writes to it and reports success (#1537).
#[cfg(unix)]
async fn disconnect_before_reply(path: &std::path::Path) {
    let mut stream = socket_stream(path).await;
    let request = json!({
        "jsonrpc":"2.0", "id":1, "method":"initialize",
        "params":{"version":1, "capabilities":[]},
    });
    stream
        .write_all(request.to_string().as_bytes())
        .await
        .expect("write request frame");
}

#[cfg(unix)]
#[tokio::test]
async fn a_blocked_disconnect_log_does_not_stall_socket_clients_or_shutdown() {
    let fixture = Fixture::new();
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let path = dir.path().join("verona.sock");
    let pipe = dir.path().join("log");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    let mut child = fixture
        .subcommand("http://127.0.0.1:1", "serve")
        .arg("--socket")
        .arg(&path)
        .arg("--log-file")
        .arg(&pipe)
        .spawn()
        .unwrap();
    // Nobody opens the reader. Even if the listener accepts the next
    // client before the first disconnect, later requests must still work.
    for _ in 0..4 {
        disconnect_before_reply(&path).await;
        socket_client(socket_stream(&path).await).initialize().await;
    }
    signal(&child, "-TERM");
    assert!(
        timeout(DEADLINE, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert!(!path.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn socket_disconnects_use_the_same_sink_before_and_after_engine_start() {
    let fixture = Fixture::new();
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let path = dir.path().join("verona.sock");
    let mut child = fixture
        .subcommand("http://127.0.0.1:1", "serve")
        .env(verona_types::LOG_ENV_VAR, "verona::serve=warn")
        .args(["--log-format=json", "--socket"])
        .arg(&path)
        .spawn()
        .unwrap();
    let mut log = BufReader::new(child.stderr.take().unwrap()).lines();
    for opened in [false, true] {
        if opened {
            let mut client = socket_client(socket_stream(&path).await);
            client.initialize().await;
            client
                .send(2, "session/start_session", json!({"command_id":"start"}))
                .await;
            assert!(client.reply(2).await["result"]["session"].is_string());
        }
        disconnect_before_reply(&path).await;
        let line = timeout(DEADLINE, log.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let event: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(event["target"], "verona::serve");
        assert_eq!(event["level"], "WARN");
        assert_eq!(event["fields"]["message"], "client disconnected");
        assert_eq!(
            event["fields"]["failure"],
            std::io::ErrorKind::BrokenPipe.to_string()
        );
        assert!(!line.contains("os error"), "{line}");
    }
    signal(&child, "-TERM");
    assert!(
        timeout(DEADLINE, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert!(log.next_line().await.unwrap().is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn socket_accepts_separate_clients_and_releases_the_name_on_termination() {
    let server = delayed_provider().await;
    let fixture = Fixture::new();
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let path = dir.path().join("verona.sock");
    let mut child = fixture
        .subcommand(&server.uri(), "serve")
        .arg("--socket")
        .arg(&path)
        .spawn()
        .unwrap();
    let connect = || async { socket_client(socket_stream(&path).await) };
    let mut first = connect().await;
    let session = first.prompt().await;
    first
        .until(|frame| frame["params"]["event"]["type"] == "invocation_started")
        .await;
    let mut second = connect().await;
    second.initialize().await;
    drop(first);
    second
        .send(2, "session/subscribe", json!({"session":session}))
        .await;
    second.until(|frame| frame["id"] == 2).await;
    second
        .send(
            3,
            "session/interrupt",
            json!({"session":session,"command_id":"reconnected-interrupt"}),
        )
        .await;
    let finished = second
        .until(|frame| frame["params"]["event"]["type"] == "invocation_finished")
        .await;
    assert_eq!(
        finished["params"]["event"]["outcome"]["kind"],
        "interrupted"
    );
    signal(&child, "-TERM");
    assert!(
        timeout(DEADLINE, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert!(!path.try_exists().unwrap());
    timeout(DEADLINE, async {
        while second.lines.next_line().await.unwrap().is_some() {}
    })
    .await
    .expect("server closes remaining clients");
}

#[tokio::test]
async fn native_clients_receive_and_answer_structured_questions_or_take_the_timeout_default() {
    for answer in [Some("Violet"), None] {
        let provider = super::ask_user::provider().await;
        let fixture = Fixture::new();
        let mut command = fixture.subcommand(&provider.uri(), "serve");
        command.args(["--stdio", "-c", "ask_user.default_option=2"]);
        if answer.is_none() {
            command.args(["-c", "ask_user.timeout_ms=250"]);
        }
        let (mut child, mut client) = start_client(&mut command);
        client
            .send(
                1,
                "initialize",
                json!({"version":1,"capabilities":["structured_questions"]}),
            )
            .await;
        let hello = client.until(|frame| frame["id"] == 1).await;
        assert!(
            hello["result"]["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == "session/answer_question")
        );
        client
            .send(2, "session/start_session", json!({"command_id":"start"}))
            .await;
        let session = client.until(|frame| frame["id"] == 2).await["result"]["session"].clone();
        client
            .send(3, "session/subscribe", json!({"session":session}))
            .await;
        client.until(|frame| frame["id"] == 3).await;
        client.send(4,"session/send_message",json!({"command_id":"ask","session":session,"content":[{"kind":"text","text":"Choose a color."}]})).await;
        let form = client
            .until(|frame| {
                frame["method"] == "session/questions" && frame["params"]["pending"][0].is_object()
            })
            .await;
        let form = &form["params"]["pending"][0];
        assert_eq!(form["options"], json!(["Ocean", "Forest"]));
        assert_eq!(form["allow_free_text"], true);
        if let Some(text) = answer {
            client
                .send(
                    5,
                    "session/answer_question",
                    json!({"session":session,"command_id":"choice","operation":form["operation"],
                "answer":{"kind":"text","text":text}}),
                )
                .await;
        }
        // Command receipts and journal notifications are independent streams.
        let mut acknowledged = answer.is_none();
        let mut tool = None;
        let mut finished = false;
        client
            .until(|frame| {
                acknowledged |= frame["id"] == 5;
                let event = &frame["params"]["event"];
                if event["type"] == "tool_call_finished" {
                    tool = Some(event["result"]["structured"].clone());
                }
                finished |= event["type"] == "invocation_finished"
                    && event["output"].to_string().contains("Hello.");
                acknowledged && finished && tool.is_some()
            })
            .await;
        let result = tool.expect("question result");
        assert_eq!(
            result["source"],
            if answer.is_some() {
                "client"
            } else {
                "timeout_default"
            }
        );
        assert_eq!(result["text"], answer.unwrap_or("Forest"));
        drop(client);
        assert!(child.wait().await.unwrap().success());
        if let Some(text) = answer {
            retry_recorded_answer(
                &fixture,
                &provider.uri(),
                &session,
                &form["operation"],
                text,
            )
            .await;
        }
        let actor = if answer.is_some() {
            verona_model::refs::ActorRef::User
        } else {
            verona_model::refs::ActorRef::Harness
        };
        super::ask_user::assert_recorded(&fixture, &actor, answer.unwrap_or("Forest"));
    }
}

async fn retry_recorded_answer(
    fixture: &Fixture,
    url: &str,
    session: &Value,
    operation: &Value,
    text: &str,
) {
    let (mut resumed, mut client) = stdio(fixture, url, true);
    client
        .send(
            1,
            "initialize",
            json!({"version":1,"capabilities":["structured_questions"]}),
        )
        .await;
    client.until(|frame| frame["id"] == 1).await;
    client
        .send(
            2,
            "session/resume_session",
            json!({"command_id":"resume","session":session}),
        )
        .await;
    client.until(|frame| frame["id"] == 2).await;
    client
        .send(
            3,
            "session/answer_question",
            json!({"command_id":"choice","session":session,
                "operation":operation,"answer":{"kind":"text","text":text}}),
        )
        .await;
    client.until(|frame| frame["id"] == 3).await;
    drop(client);
    assert!(
        resumed
            .wait()
            .await
            .expect("resumed server exits")
            .success()
    );
}

/// Temporary measurement of what a server sees of a client that leaves at
/// once. Not for main.
#[cfg(unix)]
mod measure {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Write as _;
    use tokio::io::AsyncReadExt as _;
    use verona_protocol::wire::LocalListener;

    fn report(line: &str) {
        writeln!(std::io::stderr(), "measure disconnect: {line}").expect("stderr");
    }

    /// What the server's side of one connection sees.
    async fn seen(listener: &LocalListener) -> String {
        let accepted = timeout(Duration::from_secs(3), listener.accept()).await;
        let mut stream = match accepted {
            Err(_) => return "accept: nothing for 3 s".to_owned(),
            Ok(Err(error)) => {
                return format!("accept: {:?} {:?}", error.kind(), error.raw_os_error());
            }
            Ok(Ok(stream)) => stream,
        };
        let mut bytes = vec![0; 4096];
        let mut got = 0;
        let read = loop {
            match timeout(Duration::from_secs(3), stream.read(&mut bytes)).await {
                Err(_) => break "read: nothing for 3 s".to_owned(),
                Ok(Err(error)) => break format!("read: {:?}", error.kind()),
                Ok(Ok(0)) => break "read: end".to_owned(),
                Ok(Ok(n)) => {
                    got += n;
                    if bytes[..n].contains(&b'\n') {
                        break "read: line".to_owned();
                    }
                }
            }
        };
        let write = match stream.write_all(b"{\"reply\":1}\n").await {
            Ok(()) => "write: ok".to_owned(),
            Err(error) => format!("write: {:?}", error.kind()),
        };
        let some = if got > 0 { "some bytes" } else { "no bytes" };
        format!("{read}, {some}, {write}")
    }

    /// A client that stops reading and sends, but stays open while the server
    /// writes.
    async fn half_closed(rounds: usize) {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let path = dir.path().join("verona.sock");
        let listener = LocalListener::bind(&path).unwrap();
        let mut counts = BTreeMap::<String, usize>::new();
        for _ in 0..rounds {
            let stream = socket_stream(&path).await.into_std().unwrap();
            stream.shutdown(std::net::Shutdown::Read).unwrap();
            let mut open = tokio::net::UnixStream::from_std(stream).unwrap();
            open.write_all(b"{}\n").await.unwrap();
            *counts.entry(seen(&listener).await).or_default() += 1;
            drop(open);
        }
        report(&format!(
            "library, client stopped reading but is open: {counts:?}"
        ));
    }

    /// The test that failed, many times, with a look at the server when no
    /// line comes.
    async fn program(rounds: usize) {
        let mut counts = BTreeMap::<String, usize>::new();
        for round in 0..rounds {
            let fixture = Fixture::new();
            let dir = tempfile::tempdir_in("/tmp").unwrap();
            let path = dir.path().join("verona.sock");
            let mut child = fixture
                .subcommand("http://127.0.0.1:1", "serve")
                .env(verona_types::LOG_ENV_VAR, "verona::serve=warn")
                .args(["--log-format=json", "--socket"])
                .arg(&path)
                .spawn()
                .unwrap();
            let mut log = BufReader::new(child.stderr.take().unwrap()).lines();
            for opened in [false, true] {
                if opened {
                    let mut client = socket_client(socket_stream(&path).await);
                    client.initialize().await;
                    client
                        .send(2, "session/start_session", json!({"command_id":"start"}))
                        .await;
                    client.reply(2).await;
                }
                let start = std::time::Instant::now();
                disconnect_before_reply(&path).await;
                let outcome = match timeout(Duration::from_secs(8), log.next_line()).await {
                    Ok(Ok(Some(line))) if line.contains("client disconnected") => {
                        let slow = start.elapsed() > Duration::from_secs(1);
                        format!(
                            "line, broken pipe: {}, slow: {slow}",
                            line.contains("broken pipe")
                        )
                    }
                    Ok(other) => format!("other: {other:?}"),
                    Err(_) => {
                        let alive = child.try_wait().unwrap().is_none();
                        let serves = timeout(Duration::from_secs(5), async {
                            socket_client(socket_stream(&path).await).initialize().await;
                        })
                        .await
                        .is_ok();
                        disconnect_before_reply(&path).await;
                        let next = timeout(Duration::from_secs(5), log.next_line())
                            .await
                            .is_ok();
                        report(&format!(
                            "round {round}, opened {opened}: no line; server runs: {alive}, serves: {serves}, line for the next client: {next}"
                        ));
                        "no line for 8 s".to_owned()
                    }
                };
                *counts
                    .entry(format!("opened {opened}: {outcome}"))
                    .or_default() += 1;
            }
            signal(&child, "-TERM");
            timeout(DEADLINE, child.wait()).await.unwrap().unwrap();
        }
        report(&format!("program: {counts:?}"));
    }

    #[tokio::test]
    async fn what_a_server_sees_of_a_client_that_leaves() {
        half_closed(1_000).await;
        program(500).await;
    }
}
