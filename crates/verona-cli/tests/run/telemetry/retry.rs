//! Follow the same provider request ID through a retry and a failed resume
//! (#1077), and say why the engine sends no retry (#1438).

use super::*;

async fn capture(command: &mut Command, file: &str) -> Output {
    let output = command
        .env(verona_types::LOG_PRIVATE_ENV_VAR, "1")
        .args([
            "--log-level",
            "debug",
            "--log-format",
            "json",
            "--log-file",
            file,
        ])
        .output()
        .await
        .expect("run CLI with a strict file sink");
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("fixture-only-key"));
    }
    output
}

fn responses(log: &str) -> Vec<Value> {
    records(log)
        .filter(|e| e["target"] == "verona_provider_anthropic::client")
        .filter(|e| e["fields"]["status"].is_number())
        .map(|mut e| e["fields"].take())
        .collect()
}

/// What the engine's retry schedule decided, in order.
fn decisions(log: &str) -> Vec<Value> {
    records(log)
        .filter(|e| e["target"] == "verona_provider::retry")
        .map(|mut e| e["fields"].take())
        .collect()
}

/// An error reply of the Messages API.
fn error(status: u16, kind: &str, message: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({
        "type": "error", "error": {"type": kind, "message": message}
    }))
}

#[tokio::test]
async fn a_spent_quota_logs_why_no_retry_follows_and_keeps_the_provider_text_out() {
    let fixture = Fixture::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(error(402, "billing_error", "private-balance"))
        .expect(1)
        .mount(&server)
        .await;
    let output = capture(
        fixture.command(&server.uri()).arg("private-question"),
        "quota.jsonl",
    )
    .await;
    assert_eq!(output.status.code(), Some(1));
    let shown = String::from_utf8(output.stderr).unwrap();
    assert!(shown.contains("private-balance"), "{shown}");
    let log = checked_log(&fixture, "quota.jsonl");
    assert!(!log.contains("billing_error"), "{log}");
    assert_eq!(
        decisions(&log),
        [json!({"message": "attempt failed, giving up", "attempt": 1, "reason": "NotRetryable"})]
    );
}

#[tokio::test]
async fn retries_share_a_tag_but_resume_starts_fresh_and_keeps_error_detail_out_of_logs() {
    let fixture = Fixture::new();
    let server = MockServer::start().await;
    for reply in [
        error(429, "rate_limit_error", "private-backoff").insert_header("retry-after", "0"),
        ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"),
        error(401, "authentication_error", "private-denial"),
    ] {
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .and(header("x-api-key", "fixture-only-key"))
            .respond_with(reply.insert_header("request-id", "private-request-id"))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
    }

    let url = server.uri();
    let first = capture(
        fixture.command(&url).args(["private-first", "-o", "json"]),
        "retry.jsonl",
    )
    .await;
    assert!(
        first.status.success() && first.stderr.is_empty(),
        "{first:?}"
    );
    let answer: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(answer["text"], "Hello.");
    let session = answer["session"].as_str().unwrap();
    let sent = server.received_requests().await.unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].body, sent[1].body);
    let request: Value = sent[0].body_json().unwrap();
    assert!(request["messages"].to_string().contains("private-first"));

    let retry = checked_log(&fixture, "retry.jsonl");
    let calls = responses(&retry);
    let [limited, success] = calls.as_slice() else {
        panic!("expected a retry: {calls:?}")
    };
    assert_eq!(limited["status"], 429);
    assert_eq!(limited["kind"], "rate_limited");
    assert_eq!(success["status"], 200);
    let tag = limited["request_id"].as_str().unwrap();
    assert!(tag.starts_with("tag:"));
    assert_eq!(success["request_id"], tag);
    assert_eq!(
        decisions(&retry),
        [json!({
            "message": "attempt failed, retry allowed", "attempt": 1, "delay": 0, "source": "RetryAfter"
        })]
    );

    let resumed = capture(
        fixture.subcommand(&url, "sessions").args([
            "resume",
            session,
            "--json",
            "--prompt",
            "private-next",
        ]),
        "failed.jsonl",
    )
    .await;
    assert_eq!(resumed.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&resumed.stdout).unwrap();
    assert_eq!(report["session"], session);
    assert_eq!(report["status"], "failed");
    let message = report["error"].as_str().unwrap();
    assert!(message.contains("private-denial"));
    assert_eq!(
        String::from_utf8(resumed.stderr).unwrap().trim_end(),
        format!("verona run: {message}")
    );

    let sent = server.received_requests().await.unwrap();
    assert_eq!(sent.len(), 3);
    let request: Value = sent[2].body_json().unwrap();
    assert!(request["messages"].to_string().contains("private-next"));
    let failure = checked_log(&fixture, "failed.jsonl");
    let calls = responses(&failure);
    let [denied] = calls.as_slice() else {
        panic!("expected one failure: {calls:?}")
    };
    assert_eq!(denied["status"], 401);
    assert_eq!(denied["kind"], "auth");
    assert_eq!(
        decisions(&failure),
        [json!({"message": "attempt failed, giving up", "attempt": 1, "reason": "NotRetryable"})]
    );
    let next = denied["request_id"].as_str().unwrap();
    assert!(next.starts_with("tag:"));
    assert_ne!(next, tag);
}
