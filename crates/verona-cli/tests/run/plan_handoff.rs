//! A native client must accept a saved plan before workspace edits (#205).

use super::{
    DEADLINE, Fixture, Mock, MockServer, ResponseTemplate, method, response, start_client, timeout,
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

fn operation(step: usize, tool: &str, args: &Value) -> String {
    super::super::response_with(
        &json!({"type":"tool_use","id":format!("action-{step}"),"name":tool,"input":{}}),
        &json!({"type":"input_json_delta","partial_json":args.to_string()}),
        "tool_use",
    )
}

async fn provider() -> MockServer {
    let server = MockServer::start().await;
    let step = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let step = step.fetch_add(1, Ordering::SeqCst);
            let sse = match step {
                0 | 3 | 5 => operation(
                    step,
                    "write",
                    &json!({
                        "path":format!("file-{step}"),"content":"accepted"
                    }),
                ),
                1 => operation(
                    step,
                    "update_plan",
                    &json!({"items":[
                        {"text":"Write a small fixture","status":"pending"}
                    ]}),
                ),
                2 => operation(step, "submit_plan", &json!({})),
                _ => response(),
            };
            ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
        })
        .expect(7)
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn an_approval_changes_only_the_reviewed_session_and_survives_a_cold_resume() {
    for allow in [false, true] {
        let model = provider().await;
        let fixture = Fixture::new();
        let mut command = fixture.subcommand(&model.uri(), "serve");
        command.args(["--stdio", "-c", "permissions.default_mode=plan"]);
        let (mut child, mut client) = start_client(&mut command);
        let session = client.prompt().await;
        let frame = client
            .until(|n| n["method"] == "session/approvals" && n["params"]["pending"][0].is_object())
            .await;
        let question = &frame["params"]["pending"][0];
        assert_eq!(question["tool"], "submit_plan");
        let summary = question["summary"].as_str().unwrap();
        assert!(summary.contains("Write a small fixture") && summary.contains("accept-edits"));
        assert!(question["suggested_rule"].is_null());
        assert!(!fixture.root.join("file-0").exists());
        assert!(!fixture.root.join("file-3").exists());
        let answer = if allow {
            json!({"kind":"allow_once"})
        } else {
            json!({"kind":"deny","message":"please revise"})
        };
        client.send(5, "session/answer_approval", json!({
            "session":session,"command_id":"review","approval":question["approval"],"answer":answer
        })).await;
        client
            .until(|n| {
                assert!(
                    n["params"]["pending"][0].is_null(),
                    "unexpected second question {n}"
                );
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
        assert_eq!(fixture.root.join("file-3").exists(), allow);
        let resume = fixture
            .subcommand(&model.uri(), "sessions")
            .args([
                "resume",
                session.as_str().unwrap(),
                "--prompt",
                "Continue.",
                "--json",
            ])
            .output()
            .await
            .unwrap();
        assert!(
            resume.status.success(),
            "{}",
            String::from_utf8_lossy(&resume.stderr)
        );
        assert_eq!(fixture.root.join("file-5").exists(), allow);
        let requests = model.received_requests().await.unwrap();
        let first: Value = requests[0].body_json().unwrap();
        assert!(
            first["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "submit_plan")
        );
        let before: Value = requests[1].body_json().unwrap();
        assert!(before["messages"].to_string().contains("Permission denied"));
        let after: Value = requests[3].body_json().unwrap();
        assert!(after["messages"].to_string().contains(if allow {
            "accept-edits"
        } else {
            "please revise"
        }));
    }
}
