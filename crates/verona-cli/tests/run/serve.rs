//! Real process pipes, shutdown, read-only replay and Unix clients (#295).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "sandbox/network.rs"]
mod egress_sandbox;
#[path = "mcp_elicitation.rs"]
mod elicitation;
#[path = "mcp_provenance.rs"]
mod mcp_provenance;
#[path = "plan_handoff.rs"]
mod plan_handoff;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "sandbox/retry.rs"]
mod sandbox;
#[path = "scope_inspection.rs"]
mod scope_inspection;
#[cfg(unix)]
#[path = "tool_progress.rs"]
mod tool_progress;
#[path = "web_summary_events.rs"]
mod web_summary_events;

use super::{Fixture, Mock, MockServer, ResponseTemplate, method, response};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
    time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(20);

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
                assert!(json.get("error").is_none(), "{json}");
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
fn signal(child: &Child, name: &str) {
    assert!(
        std::process::Command::new("kill")
            .arg(name)
            .arg(child.id().expect("live server process ID").to_string())
            .status()
            .expect("send signal to server process")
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
    let started = fixture.0.join("mcp-started");
    let config = fixture.0.join("home/config");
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

/// Kills a credential helper's process group when the test ends. The helper
/// leads its own group, and a stopped server leaves it running.
#[cfg(unix)]
struct HelperGroup(String);

#[cfg(unix)]
impl Drop for HelperGroup {
    fn drop(&mut self) {
        let _ = std::process::Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", self.0)])
            .status();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_stops_the_server_while_the_first_open_waits_for_a_credential_helper() {
    let fixture = Fixture::new();
    let started = fixture.0.join("helper-started");
    let helper = fixture.0.join("helper.sh");
    // The helper records its process ID, then sleeps past this test's bound
    // before it prints a key.
    std::fs::write(
        &helper,
        "echo $$ > \"$1.partial\" && mv \"$1.partial\" \"$1\"\nsleep 60\necho helper-key\n",
    )
    .expect("write the credential helper");
    let config = fixture.0.join("home/config");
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
    let (mut child, mut client) = stdio(&fixture, "http://127.0.0.1:1", false);
    client.initialize().await;
    client
        .send(2, "session/start_session", json!({"command_id":"start"}))
        .await;
    let _helper = HelperGroup(
        timeout(DEADLINE, async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(&started) {
                    break pid.trim().to_owned();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the first open runs the credential helper"),
    );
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
    drop(client);
}

#[cfg(unix)]
#[tokio::test]
async fn socket_accepts_separate_clients_and_releases_the_name_on_termination() {
    use tokio::net::UnixStream;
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
    let connect = || async {
        let stream = timeout(DEADLINE, async {
            loop {
                match UnixStream::connect(&path).await {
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
        .unwrap();
        let (read, input) = stream.into_split();
        Client {
            input,
            lines: BufReader::new(read).lines(),
        }
    };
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
