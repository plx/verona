//! Editor protocol exercised through the installed CLI invocation (#287).
#[path = "acp_approval_timeout.rs"]
mod approval_timeout;
#[path = "acp_compaction.rs"]
mod compaction;
#[path = "acp_errors.rs"]
mod errors;
#[path = "acp_mcp.rs"]
mod mcp;
#[cfg(unix)]
#[path = "acp_notices.rs"]
mod notices;
#[path = "acp_second_approval.rs"]
mod second_approval;
#[path = "acp_setup_errors.rs"]
mod setup_errors;
use super::{
    Fixture, Mock, MockServer, ResponseTemplate, method, response, response_with,
    stop_sequence_response,
};
use mcp::{assert_client_tools, mcp_fixture, trust};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
    time::timeout,
};

struct Editor {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    updates: Vec<Value>,
    withdrawals: Vec<Value>,
}

impl Editor {
    async fn rejected(&mut self, id: u32, method: &str, params: Value) -> String {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        let line = timeout(Duration::from_secs(10), self.lines.next_line())
            .await
            .expect("rejection deadline")
            .expect("read reply")
            .expect("agent closed");
        let reply: Value = serde_json::from_str(&line).expect("ACP error frame");
        assert_eq!(reply["id"], id, "{reply}");
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
        assert!(!line.contains("editor-only-value"));
        reply["error"]["message"]
            .as_str()
            .expect("error message")
            .to_owned()
    }

    fn start(fixture: &Fixture, url: &str) -> Self {
        Self::start_with(fixture, url, &[])
    }

    fn start_with(fixture: &Fixture, url: &str, args: &[&str]) -> Self {
        Self::launch(fixture.subcommand(url, "serve").arg("--acp").args(args))
    }

    fn launch(command: &mut tokio::process::Command) -> Self {
        let mut child = command.spawn().expect("launch ACP agent");
        Self {
            stdin: child.stdin.take().expect("piped input"),
            lines: BufReader::new(child.stdout.take().expect("piped output")).lines(),
            child,
            updates: vec![],
            withdrawals: vec![],
        }
    }

    async fn send(&mut self, frame: Value) {
        self.stdin
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .expect("send ACP frame");
    }

    async fn until(&mut self, test: impl Fn(&Value) -> bool + Send + Sync) -> Value {
        let frame = self.until_or_error(test).await;
        assert!(frame.get("error").is_none(), "{frame}");
        frame
    }

    async fn until_or_error(&mut self, test: impl Fn(&Value) -> bool + Send + Sync) -> Value {
        timeout(Duration::from_secs(20), async {
            loop {
                let line = self
                    .lines
                    .next_line()
                    .await
                    .expect("read agent stdout")
                    .expect("agent closed");
                let frame: Value = serde_json::from_str(&line).expect("ACP stdout is JSON-RPC");
                if frame["method"] == "session/update" {
                    self.updates.push(frame["params"]["update"].clone());
                }
                if frame["method"] == "$/cancel_request" {
                    self.withdrawals.push(frame["params"]["requestId"].clone());
                }
                if test(&frame) || frame.get("error").is_some() {
                    return frame;
                }
            }
        })
        .await
        .expect("ACP response deadline")
    }

    async fn request(&mut self, id: u32, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        self.until(|f| f["id"] == id && f.get("method").is_none())
            .await["result"]
            .clone()
    }

    async fn init(&mut self) {
        let ready = self
            .request(
                1,
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{}}),
            )
            .await;
        assert_eq!(ready["protocolVersion"], 1);
        assert_eq!(ready["agentCapabilities"]["loadSession"], true);
    }

    async fn close(mut self) {
        drop(self.stdin);
        assert!(
            timeout(Duration::from_secs(20), self.child.wait())
                .await
                .expect("agent shutdown")
                .expect("wait")
                .success()
        );
    }

    fn text(&self) -> String {
        self.updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
            .filter_map(|u| u["content"]["text"].as_str())
            .collect()
    }
}

fn policy(cwd: &Path) {
    let config = cwd.join("home/config");
    std::fs::create_dir_all(&config).expect("host config");
    std::fs::write(
        config.join("config.toml"),
        "[[permissions.rules]]\neffect='ask'\ntool={name='write'}\n",
    )
    .expect("ask before writes");
}

// Asks to write a file, then greets once the request carries the tool's result.
fn write_turn(request: &wiremock::Request) -> ResponseTemplate {
    let payload: Value = request.body_json().expect("provider request");
    let messages = payload["messages"].as_array().expect("messages");
    let sse = if messages.len() == 1 {
        response_with(
            &json!({"type":"tool_use","id":"edit-1","name":"write","input":{}}),
            &json!({"type":"input_json_delta","partial_json":json!({"path":"hello.txt","content":"hello\n"}).to_string()}),
            "tool_use",
        )
    } else {
        response()
    };
    ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
}

async fn write_provider(requests: u64) -> MockServer {
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(write_turn)
        .expect(requests)
        .mount(&provider)
        .await;
    provider
}

#[tokio::test]
async fn invalid_frames_and_unadvertised_methods_leave_the_connection_usable() {
    let fixture = Fixture::new();
    let mut editor = Editor::start(&fixture, "http://127.0.0.1:1");
    for (line, code) in [
        ("not json", -32700),
        ("[]", -32600),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}"#,
            -32602,
        ),
        (r#"{"jsonrpc":"2.0","id":2,"method":"unknown"}"#, -32601),
    ] {
        editor
            .stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        let line = timeout(Duration::from_secs(10), editor.lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["error"]["code"], code, "{frame}");
    }
    editor.init().await;
    editor.close().await;
}

#[tokio::test]
async fn editor_can_approve_an_actual_tool_see_its_diff_and_reload_the_saved_session() {
    let provider = write_provider(2).await;
    let fixture = Fixture::new();
    policy(&fixture.root);
    let cwd = fixture.root.canonicalize().unwrap();
    let mut editor = Editor::start(&fixture, &provider.uri());
    editor.init().await;
    let opened = editor
        .request(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await;
    let session = &opened["sessionId"];
    assert!(session.is_string());
    editor.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"Write the fixture file."}]}})).await;
    let permission = editor
        .until(|f| f["method"] == "session/request_permission")
        .await;
    let tool = &permission["params"]["toolCall"]["toolCallId"];
    assert!(
        editor
            .updates
            .iter()
            .any(|u| u["sessionUpdate"] == "tool_call" && u["toolCallId"] == *tool)
    );
    assert!(!cwd.join("hello.txt").exists());
    let option = &permission["params"]["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["kind"] == "allow_once")
        .unwrap()["optionId"];
    editor.send(json!({"jsonrpc":"2.0","id":permission["id"],"result":{"outcome":{"outcome":"selected","optionId":option}}})).await;
    let result = editor
        .until(|f| f["id"] == 3 && f.get("method").is_none())
        .await;
    assert_eq!(result["result"]["stopReason"], "end_turn");
    assert_eq!(
        std::fs::read_to_string(cwd.join("hello.txt")).unwrap(),
        "hello\n"
    );
    let finish = editor
        .updates
        .iter()
        .find(|u| {
            u["sessionUpdate"] == "tool_call_update"
                && u["toolCallId"] == *tool
                && u["status"] == "completed"
        })
        .expect("completed write");
    assert!(
        finish["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["type"] == "diff" && c["newText"] == "hello\n")
    );
    assert_eq!(editor.text().matches("Hello.").count(), 1);
    editor.close().await;

    std::fs::write(cwd.join("hello.txt"), "later bytes").unwrap();
    let mut restored = Editor::start(&fixture, &provider.uri());
    restored.init().await;
    restored
        .request(
            4,
            "session/load",
            json!({"sessionId":session,"cwd":cwd,"mcpServers":[]}),
        )
        .await;
    assert_eq!(restored.text().matches("Hello.").count(), 1);
    assert!(restored.text().contains("Current context revision:"));
    assert!(
        restored
            .updates
            .iter()
            .any(|u| u["sessionUpdate"] == "user_message_chunk")
    );
    assert!(
        restored
            .updates
            .iter()
            .any(|u| u["content"].as_array().is_some_and(|parts| parts
                .iter()
                .any(|c| c["type"] == "diff" && c["newText"] == "hello\n")))
    );
    restored.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn an_editor_session_goes_without_files_that_read_could_not_show_unasked() {
    use super::serve::startup_instructions::{check, plant};

    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(1)
        .mount(&provider)
        .await;
    let fixture = Fixture::new();
    let outside = tempfile::tempdir().unwrap();
    plant(&fixture.root, outside.path());
    let cwd = fixture.root.canonicalize().unwrap();
    let mut editor = Editor::start(&fixture, &provider.uri());
    editor.init().await;
    let opened = editor
        .request(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await;
    let prompt = json!([{"type":"text","text":"Greet me."}]);
    let prompt = json!({"sessionId":opened["sessionId"],"prompt":prompt});
    editor.request(3, "session/prompt", prompt).await;
    editor.close().await;
    let requests = provider.received_requests().await.unwrap();
    check(&requests[0].body_json().unwrap());
}

#[tokio::test]
async fn editor_cancel_settles_the_prompt_while_the_permission_dialog_is_open() {
    let provider = write_provider(1).await;
    let fixture = Fixture::new();
    policy(&fixture.root);
    let cwd = fixture.root.canonicalize().unwrap();
    let mut editor = Editor::start(&fixture, &provider.uri());
    editor.init().await;
    let session = editor
        .request(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await["sessionId"]
        .clone();
    editor.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":session,"prompt":[{"type":"text","text":"Write and wait for permission."}]}})).await;
    let question = editor
        .until(|f| f["method"] == "session/request_permission")
        .await;
    editor
        .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}))
        .await;
    editor.send(json!({"jsonrpc":"2.0","id":question["id"],"result":{"outcome":{"outcome":"cancelled"}}})).await;
    let response = editor
        .until(|f| f["id"] == 3 && f.get("method").is_none())
        .await;
    assert_eq!(response["result"]["stopReason"], "cancelled");
    assert!(!cwd.join("hello.txt").exists());
    editor.close().await;
}

#[tokio::test]
#[ignore = ":acp_conformance_test supplies the pinned SDK client"]
async fn pinned_official_editor() {
    // An approved turn, then a cancelled turn whose dialog Verona withdraws.
    let provider = write_provider(3).await;
    let fixture = Fixture::new();
    policy(&fixture.root);
    trust(&fixture, "--yes").await;
    let client = std::env::var_os("VERONA_ACP_TEST_CLIENT").expect("path to pinned ACP SDK client");
    let mut command = fixture.process(&provider.uri(), &client);
    let output = timeout(
        Duration::from_secs(30),
        command
            .arg(verona_testkit::binary_path!("verona"))
            .arg(mcp_fixture())
            .arg(verona_testkit::checkout::python())
            .output(),
    )
    .await
    .expect("official editor deadline")
    .expect("run official editor");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(fixture.root.join("hello.txt")).unwrap(),
        "hello\n"
    );
    for request in provider.received_requests().await.unwrap() {
        assert_client_tools(&request, true);
    }
}

#[tokio::test]
async fn a_stop_sequence_ends_the_editor_turn() {
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(stop_sequence_response(), "text/event-stream"),
        )
        .expect(1)
        .mount(&provider)
        .await;
    let fixture = Fixture::new();
    let cwd = fixture.root.canonicalize().unwrap();
    let mut editor = Editor::start(&fixture, &provider.uri());
    editor.init().await;
    let session = editor
        .request(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await["sessionId"]
        .clone();
    let reply = editor
        .request(
            3,
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"Greet the fixture."}]}),
        )
        .await;
    assert_eq!(reply["stopReason"], "end_turn");
    assert_eq!(editor.text().matches("Hello.").count(), 1);
    editor.close().await;
}

#[tokio::test]
async fn denied_and_unrecognized_permission_choices_leave_the_workspace_untouched() {
    let provider = write_provider(4).await;
    for option in ["deny", "unknown"] {
        let fixture = Fixture::new();
        policy(&fixture.root);
        let cwd = fixture.root.canonicalize().unwrap();
        let mut editor = Editor::start(&fixture, &provider.uri());
        editor.init().await;
        let session = editor
            .request(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
            .await["sessionId"]
            .clone();
        editor
            .send(
                json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{
                    "sessionId":session,"prompt":[{"type":"text","text":"Write the fixture file."}]
                }}),
            )
            .await;
        let permission = editor
            .until(|f| f["method"] == "session/request_permission")
            .await;
        editor
            .send(json!({"jsonrpc":"2.0","id":permission["id"],"result":{
                "outcome":{"outcome":"selected","optionId":option}
            }}))
            .await;
        let reply = editor
            .until(|f| f["id"] == 3 && f.get("method").is_none())
            .await;
        assert_eq!(reply["result"]["stopReason"], "end_turn");
        assert!(!cwd.join("hello.txt").exists());
        assert!(
            editor
                .updates
                .iter()
                .any(|update| update["sessionUpdate"] == "tool_call_update"
                    && update["toolCallId"] == permission["params"]["toolCall"]["toolCallId"]
                    && update["status"] == "failed")
        );
        editor.close().await;
    }
}

#[tokio::test]
async fn slow_attachment_can_be_cancelled_while_the_same_editor_opens_another_session() {
    let provider = write_provider(0).await;
    let attachment = MockServer::start().await;
    let requested = std::sync::Arc::new(tokio::sync::Notify::new());
    let started = std::sync::Arc::clone(&requested);
    Mock::given(method("GET"))
        .respond_with(move |_: &wiremock::Request| {
            started.notify_one();
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(30))
                .set_body_raw("late attachment", "text/plain")
        })
        .expect(1)
        .mount(&attachment)
        .await;
    let fixture = Fixture::new();
    let cwd = fixture.root.canonicalize().unwrap();
    let mut editor = Editor::start(&fixture, &provider.uri());
    editor.init().await;
    let session = editor
        .request(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await["sessionId"]
        .clone();
    editor.send(json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":session,
        "prompt":[{"type":"resource_link","name":"slow","uri":format!("{}/slow",attachment.uri())}]}})).await;
    timeout(Duration::from_secs(10), requested.notified())
        .await
        .expect("HTTP request started");
    timeout(Duration::from_secs(5), async {
        let other = editor
            .request(4, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
            .await;
        assert_ne!(other["sessionId"], session);
        editor
            .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}))
            .await;
        let reply = editor
            .until(|f| f["id"] == 3 && f.get("method").is_none())
            .await;
        assert_eq!(reply["result"]["stopReason"], "cancelled");
    })
    .await
    .expect("dispatch remains responsive during attachment download");
    editor.close().await;
    let mut restored = Editor::start(&fixture, &provider.uri());
    restored.init().await;
    restored
        .request(
            10,
            "session/load",
            json!({"cwd":cwd,"sessionId":session,"mcpServers":[]}),
        )
        .await;
    assert!(
        restored
            .updates
            .iter()
            .all(|update| update["sessionUpdate"] != "user_message_chunk")
    );
    restored.close().await;
}
