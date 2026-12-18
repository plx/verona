//! A configured approval timeout denies a question no one answers (#799).

use super::{
    DEADLINE, Fixture, Mock, MockServer, ResponseTemplate, method, response, start_client, timeout,
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn a_configured_timeout_denies_an_unanswered_approval() {
    let model = MockServer::start().await;
    let step = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let sse = if step.fetch_add(1, Ordering::SeqCst) == 0 {
                let args = json!({"path":"late.txt","content":"written after the timeout"});
                super::super::response_with(
                    &json!({"type":"tool_use","id":"late-write","name":"write","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":args.to_string()}),
                    "tool_use",
                )
            } else {
                response()
            };
            ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
        })
        .expect(2)
        .mount(&model)
        .await;
    let fixture = Fixture::new();
    let mut command = fixture.subcommand(&model.uri(), "serve");
    command.args(["--stdio", "-c", "permissions.approval_timeout_ms=1000"]);
    let (mut child, mut client) = start_client(&mut command);
    client.prompt().await;
    let frame = client
        .until(|n| n["method"] == "session/approvals" && n["params"]["pending"][0].is_object())
        .await;
    assert_eq!(frame["params"]["pending"][0]["tool"], "write");
    // No one answers. The question leaves the pending list and the turn goes on.
    client
        .until(|n| n["method"] == "session/approvals" && n["params"]["pending"] == json!([]))
        .await;
    client
        .until(|n| {
            n["params"]["event"]["type"] == "invocation_finished"
                && n["params"]["event"]["output"]
                    .to_string()
                    .contains("Hello.")
        })
        .await;
    drop(client);
    assert!(
        timeout(DEADLINE, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    assert!(!fixture.root.join("late.txt").exists());
    let requests = model.received_requests().await.unwrap();
    let after: Value = requests[1].body_json().unwrap();
    assert!(
        after["messages"].to_string().contains(
            "The `write` call was denied by default because no one approved it within 1s."
        ),
        "{after}"
    );
}
