//! Exercise hostile log filters with actual prompt, tool and reply content (#1074).

use super::super::{header, response_with};
use super::{
    DEADLINE, Fixture, Mock, MockServer, ResponseTemplate, method, response, start_client, timeout,
};
use serde_json::{Value, json};
use verona_types::{CONTENT_TARGET, LOG_ENV_VAR, LOG_PRIVATE_ENV_VAR};

async fn read_then_answer(fixture: &Fixture) -> MockServer {
    std::fs::write(fixture.root.join("hidden-input.txt"), "hidden-output\"\n日").unwrap();
    let read = response_with(
        &json!({"type":"tool_use","id":"hidden-call","name":"read","input":{}}),
        &json!({"type":"input_json_delta","partial_json":r#"{"path":"hidden-input.txt"}"#}),
        "tool_use",
    );
    let model = MockServer::start().await;
    for stream in [read, response()] {
        Mock::given(method("POST"))
            .and(header("x-api-key", "fixture-only-key"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&model)
            .await;
    }
    model
}

fn directives() -> String {
    format!("trace,{CONTENT_TARGET}=trace,{CONTENT_TARGET}::child=trace,[session]=trace")
}

async fn check_log(model: &MockServer, text: &str) {
    let requests = model.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let sent: Value = requests[1].body_json().unwrap();
    assert!(
        sent["system"]
            .to_string()
            .contains("Use the fixture greeting.")
    );
    let messages = sent["messages"].to_string();
    for marker in [
        "Greet me.",
        "hidden-input.txt",
        "hidden-output",
        "hidden-call",
    ] {
        assert!(messages.contains(marker), "{marker}");
    }
    for marker in [
        CONTENT_TARGET,
        "Greet me.",
        "Use the fixture greeting.",
        "Hello.",
        "hidden-",
        "fixture-only-key",
    ] {
        assert!(!text.contains(marker), "{marker}");
    }
    let records: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        records
            .iter()
            .any(|event| event["span"]["operation_name"] == "read")
    );
    assert!(records.iter().any(|event| {
        event["fields"]["message"] == "finished" && event["span"]["output_tokens"] == 2
    }));
}

#[tokio::test]
async fn verbose_service_file_omits_content_even_with_private_logging_requested() {
    let fixture = Fixture::new();
    let model = read_then_answer(&fixture).await;
    let mut command = fixture.subcommand(&model.uri(), "serve");
    command
        .args([
            "--stdio",
            "--log-format",
            "json",
            "--log-file",
            "events.jsonl",
        ])
        .env(LOG_ENV_VAR, directives())
        .env(LOG_PRIVATE_ENV_VAR, "1");
    let (child, mut client) = start_client(&mut command);
    client.prompt().await;
    client
        .until(|n| {
            let event = &n["params"]["event"];
            event["type"] == "invocation_finished" && event["output"].to_string().contains("Hello.")
        })
        .await;
    drop(client);
    let output = timeout(DEADLINE, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{output:?}"
    );
    let log = std::fs::read_to_string(fixture.root.join("events.jsonl")).unwrap();
    check_log(&model, &log).await;
}

#[cfg(unix)]
#[tokio::test]
async fn verbose_terminal_omits_content_even_with_development_disclosure() {
    let fixture = Fixture::new();
    let model = read_then_answer(&fixture).await;
    let output = super::super::telemetry::terminal(&fixture, &model.uri())
        .args(["run", "Greet me.", "--log-format", "json"])
        .env(LOG_ENV_VAR, directives())
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"Hello.\n");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        stderr.contains("Private logging is enabled."),
        cfg!(all(debug_assertions, feature = "dev-disclosure"))
    );
    check_log(&model, &stderr).await;
}
