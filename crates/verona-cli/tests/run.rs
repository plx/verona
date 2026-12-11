//! Execute the headless CLI against scripted Anthropic events (#118).
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    process::{Output, Stdio},
};
use tokio::{io::AsyncWriteExt, process::Command};
use verona_model::id::{IdGen, SessionId, SystemIdGen};
use verona_protocol::event::ClientEvent;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "verona-cli-run-{}",
            SystemIdGen.next_id::<SessionId>()
        ));
        std::fs::create_dir(&dir).expect("create fixture");
        std::fs::write(dir.join("AGENTS.md"), "Use the fixture greeting.")
            .expect("write instructions");
        Self(dir)
    }
    fn command(&self, url: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_verona"));
        command
            .current_dir(&self.0)
            .arg("run")
            .env("VERONA_HOME", self.0.join("home"))
            .env("ANTHROPIC_API_KEY", "fixture-only-key")
            .env("ANTHROPIC_BASE_URL", url)
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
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
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn response() -> String {
    response_with(
        &json!({"type":"text","text":""}),
        &json!({"type":"text_delta","text":"Hello."}),
        "end_turn",
    )
}

fn response_with(block: &Value, delta: &Value, stop: &str) -> String {
    let events = [
        json!({"type":"message_start","message":{"id":"m1","model":"claude-opus-5-5","role":"assistant","content":[],"usage":{"input_tokens":8,"output_tokens":1}}}),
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
        ] {
            assert!(tools.iter().any(|t| t == expected), "{tools:?}");
        }
    }
}

#[tokio::test]
async fn provider_failure_returns_a_structured_result_and_exit_one() {
    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(401).set_body_json(json!({"type":"error","error":{"type":"authentication_error","message":"Fixture rejected the key."}}))).mount(&server).await;
    let out = Fixture::new().run(&server.uri(), "json").await;
    assert_eq!(out.status.code(), Some(1));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["status"], "failed");
    assert!(
        result["error"]
            .as_str()
            .unwrap()
            .contains("Fixture rejected")
    );
    assert!(!String::from_utf8_lossy(&out.stderr).contains("fixture-only-key"));
}

#[test]
#[ignore = "requires an explicitly supplied Anthropic API key"]
fn live_anthropic_smoke() {
    if std::env::var_os("ANTHROPIC_API_KEY").is_none() {
        return;
    }
    let f = Fixture::new();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_verona"))
        .args([
            "run",
            "Reply with the word hello.",
            "--output-format",
            "json",
        ])
        .current_dir(&f.0)
        .env("VERONA_HOME", f.0.join("home"))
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
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = Fixture::new();
    std::fs::create_dir(fixture.0.join(".verona")).unwrap();
    std::fs::write(fixture.0.join(".verona/config.toml"),"[credentials.anthropic]\nenv=[]\nhelper=['invalid-headless-helper']\n[permissions]\ndefault_mode='bypass'\n").unwrap();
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
    assert!(client.iter().any(|event|matches!(event,ClientEvent::Durable(row) if matches!(row.event,verona_protocol::event::Durable::ControlChanged{control:verona_protocol::command::Control::PermissionMode{mode:verona_protocol::command::PermissionMode::Default}}))));
}

#[tokio::test]
async fn a_model_tool_call_reads_the_selected_workspace_before_the_next_request() {
    let server = MockServer::start().await;
    let cwd = Fixture::new();
    std::fs::write(cwd.0.join("greeting.txt"), "file-backed greeting").unwrap();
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
    let result = cwd
        .command(&server.uri())
        .current_dir(std::env::temp_dir())
        .arg("-C")
        .arg(&cwd.0)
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
        verona_protocol::event::Durable::InvocationStarted{role,model,..} if role=="utility" && model=="claude-opus-5-5"))));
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
