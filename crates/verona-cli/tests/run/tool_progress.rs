//! Exercise progress, interruption and descendant cleanup over native RPC (#226).

use super::{
    DEADLINE, Duration, Fixture, Mock, MockServer, ResponseTemplate, json, method, response,
    start_client, timeout,
};
use std::{
    fs,
    sync::atomic::{AtomicUsize, Ordering},
};

async fn model() -> MockServer {
    let server = MockServer::start().await;
    let index = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let body = if index.fetch_add(1, Ordering::SeqCst) == 0 {
                // This descendant must reach the barrier before the test
                // proceeds. It can write only if it survives cancellation.
                let args = json!({"timeout_ms":20000, "command":
                    "(touch ready; while [ ! -f release ]; do sleep 0.05; done; touch survived) & wait"
                });
                super::super::response_with(
                    &json!({"type":"tool_use","id":"background","name":"shell","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":args.to_string()}),
                    "tool_use"
                )
            } else { response() };
            ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
        })
        .mount(&server).await;
    server
}

#[tokio::test]
async fn live_progress_precedes_the_result_and_interrupt_reaps_descendants() {
    for interrupt in [false, true] {
        let f = Fixture::new();
        let provider = model().await;
        let mut command = f.subcommand(&provider.uri(), "serve");
        command.arg("--stdio").env("SHELL", "/bin/sh");
        let (mut server, mut client) = start_client(&mut command);
        let session = client.prompt().await;
        let approval = client
            .until(|frame| frame["params"]["pending"][0].is_object())
            .await;
        let question = &approval["params"]["pending"][0];
        assert_eq!(question["tool"], "shell");
        assert!(!f.root.join("ready").exists());
        client
            .send(
                5,
                "session/answer_approval",
                json!({
                    "session":session, "command_id":"approve", "approval":question["approval"],
                    "answer":{"kind":"allow_once"}
                }),
            )
            .await;
        let start = client
            .until(|frame| frame["params"]["event"]["type"] == "tool_call_started")
            .await;
        let id = &start["params"]["event"]["operation"];
        assert!(id.is_string());
        let running = client
            .until(|frame| {
                let event = &frame["params"]["event"];
                assert_ne!(event["type"], "tool_call_finished");
                event["type"] == "tool_call_progress"
            })
            .await;
        let frame = &running["params"];
        assert_eq!(frame["delivery"], "ephemeral");
        assert_eq!(frame["event"]["operation"], *id);
        assert_eq!(frame["event"]["progress"], 0.0);
        assert_eq!(frame["event"]["total"], 1.0);
        timeout(DEADLINE, async {
            while !f.root.join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("background process started");
        if interrupt {
            client
                .send(
                    6,
                    "session/interrupt",
                    json!({"session":session,"command_id":"cancel"}),
                )
                .await;
        } else {
            fs::write(f.root.join("release"), []).unwrap();
        }
        let mut updates = Vec::new();
        let done = client
            .until(|frame| {
                let event = &frame["params"]["event"];
                if event["type"] == "tool_call_progress" {
                    assert_eq!(event["operation"], *id);
                    updates.push(event["progress"].as_f64().unwrap());
                }
                event["type"] == "tool_call_finished"
            })
            .await;
        let end = &done["params"]["event"];
        assert_eq!(end["operation"], *id);
        if interrupt {
            assert_eq!(updates, Vec::<f64>::new());
            assert_eq!(end["status"]["kind"], "cancelled");
            fs::write(f.root.join("release"), []).unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(!f.root.join("survived").exists());
        } else {
            assert_eq!(updates, vec![1.0]);
            assert_eq!(end["status"]["kind"], "succeeded");
            assert!(f.root.join("survived").is_file());
            client
                .until(|frame| frame["params"]["event"]["type"] == "invocation_finished")
                .await;
        }
        drop(client);
        assert!(
            timeout(DEADLINE, server.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
}
