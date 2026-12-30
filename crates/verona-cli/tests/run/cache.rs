//! Inspect the actual cache lifetime on the wire and the session's cache measurements (#244).

use super::{
    Fixture, Mock, MockServer, ResponseTemplate, Value, json, method, response, response_with,
};
use std::process::Command;

/// `reply` with counts that say its request filled the cache and read nothing.
pub(super) fn written_but_never_read(reply: &str) -> String {
    let usage = r#""usage":{"input_tokens":"#;
    assert_eq!(reply.matches(usage).count(), 1);
    let counts =
        r#""usage":{"cache_read_input_tokens":0,"cache_creation_input_tokens":1,"input_tokens":"#;
    reply.replace(usage, counts)
}

/// The model, status and count of consecutive misses of each row.
pub(super) fn statuses(view: &Value) -> Vec<(Value, Value, Value)> {
    let rows = view["invocations"].as_array().expect("report rows");
    rows.iter()
        .map(|row| {
            let cache = &row["cache"];
            (
                row["model"].clone(),
                cache["status"].clone(),
                cache["consecutive_misses"].clone(),
            )
        })
        .collect()
}

#[tokio::test]
async fn extended_breakpoints_and_zero_hits_reach_the_offline_inspector() {
    let fixture = Fixture::new();
    let server = MockServer::start().await;
    std::fs::write(fixture.root.join("notes"), "fixture").unwrap();
    Mock::given(method("POST"))
        .respond_with(|request: &wiremock::Request| {
            let body: Value = request.body_json().expect("Messages request");
            let reads = body["messages"].as_array().expect("messages").iter()
                .flat_map(|msg| msg["content"].as_array().into_iter().flatten())
                .filter(|block| block["type"] == "tool_result").count();
            let stream = if reads < 2 {
                response_with(
                    &json!({"type":"tool_use","id":format!("read-{reads}"),"name":"read","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":r#"{"path":"notes"}"#}),
                    "tool_use",
                )
            } else {
                response()
            };
            let stream = stream.replace(
                r#""input_tokens":8"#,
                r#""input_tokens":8,"cache_read_input_tokens":0,"cache_creation_input_tokens":5000"#,
            );
            ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream")
        })
        .expect(3)
        .mount(&server)
        .await;
    let output = fixture
        .command(&server.uri())
        .args(["-c", "prompt_cache.anthropic_ttl=1h", "Read notes twice."])
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.received_requests().await.unwrap();
    for request in requests {
        let body: Value = request.body_json().unwrap();
        assert!(
            body["system"]
                .as_array()
                .unwrap()
                .iter()
                .any(|b| b["cache_control"]["ttl"] == "1h"),
            "{}",
            body["system"]
        );
    }
    let inspected = Command::new(verona_testkit::binary_path!("verona"))
        .current_dir(&fixture.root)
        .env("VERONA_HOME", fixture.root.join("home"))
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .args(["inspect", "cache", "--json"])
        .output()
        .unwrap();
    assert!(
        inspected.status.success(),
        "{}",
        String::from_utf8_lossy(&inspected.stderr)
    );
    let report: Value = serde_json::from_slice(&inspected.stdout).unwrap();
    let rows = report["invocations"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["cache"]["creation_tokens"], 5000);
    assert_eq!(rows[1]["cache"]["status"], "expected_miss");
    assert_eq!(rows[2]["cache"]["consecutive_misses"], 2);
    assert_eq!(rows[2]["cache"]["possible_silent_invalidator"], true);
    assert!(!report.to_string().contains("Use the fixture greeting."));
}
