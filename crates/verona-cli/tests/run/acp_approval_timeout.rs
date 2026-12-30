//! An approval timeout withdraws the editor's open permission dialog (#945).
use super::*;
use std::sync::{Mutex, mpsc};

#[tokio::test]
async fn an_approval_timeout_withdraws_the_editor_dialog_once_and_the_turn_goes_on() {
    let provider = MockServer::start().await;
    // The model sends one answer per permit, so the turn cannot end before the
    // test has seen the withdrawal and replied to it. The mock server runs on
    // its own thread, which this wait may block. If the test fails, dropping
    // the sender ends the wait.
    let (permit, permits) = mpsc::channel();
    let permits = Mutex::new(permits);
    Mock::given(method("POST"))
        .respond_with(move |request: &wiremock::Request| {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "a failed test drops the sender, which ends the wait"
            )]
            let _ = permits.lock().expect("one request at a time").recv();
            write_turn(request)
        })
        .expect(2)
        .mount(&provider)
        .await;
    let fixture = Fixture::new();
    policy(&fixture.root);
    let cwd = fixture.root.canonicalize().unwrap();
    let mut editor = Editor::start_with(
        &fixture,
        &provider.uri(),
        &["-c", "permissions.approval_timeout_ms=1000"],
    );
    editor.init().await;
    let session = editor
        .request(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await["sessionId"]
        .clone();
    editor
        .send(
            json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{
                "sessionId":session,"prompt":[{"type":"text","text":"Write and wait for permission."}]
            }}),
        )
        .await;
    permit.send(()).unwrap();
    let permission = editor
        .until(|f| f["method"] == "session/request_permission")
        .await;

    // No one answers, so Verona withdraws the request while the turn is running.
    editor.until(|f| f["method"] == "$/cancel_request").await;
    let id = permission["id"].clone();
    for late in [
        json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"selected","optionId":"allow"}}}),
        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32800,"message":"Request cancelled"}}),
    ] {
        editor.send(late).await;
    }
    // Verona reads frames in order, so by this reply it has ignored both.
    let other = editor
        .request(4, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await;
    assert!(other["sessionId"].is_string());
    assert_ne!(other["sessionId"], session);
    assert_eq!(editor.text(), "");

    permit.send(()).unwrap();
    let reply = editor
        .until(|f| f["id"] == 3 && f.get("method").is_none())
        .await;
    assert_eq!(reply["result"]["stopReason"], "end_turn");
    assert_eq!(editor.text().matches("Hello.").count(), 1);
    assert_eq!(editor.withdrawals, [id]);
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
    let requests = provider.received_requests().await.unwrap();
    let after: Value = requests[1].body_json().unwrap();
    assert!(
        after["messages"].to_string().contains(
            "The `write` call was denied by default because no one approved it within 1s."
        ),
        "{after}"
    );
}
