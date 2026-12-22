//! No-network schedule, redaction and adapter regressions (#298).

use serde_json::{Value, json};
use std::{cell::Cell, time::Duration};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

use super::{
    Anthropic, CALLS, Failure, Gemini, Jev, OpenAi, PROVIDERS, Provider, RESPONSE_BYTES, Sample,
    Source, Subq, schedule::Grant,
};

const FAKE: &str = "synthetic-probe-credential";
const NOW: u64 = 1_900_000_000;
const LIMIT: Duration = Duration::from_secs(5);

fn environment(provider: Provider, key: &str) -> Option<String> {
    Some(
        match key {
            "GITHUB_EVENT_NAME" => "schedule",
            "GITHUB_RUN_ATTEMPT" => "1",
            "VERONA_SMOKE_ENABLED" => "true",
            "VERONA_SMOKE_PROVIDER" => provider.name(),
            "VERONA_SMOKE_UNTIL" => "1900000600",
            "GITHUB_RUN_ID" => "42",
            "VERONA_SMOKE_KEY" => FAKE,
            _ => return None,
        }
        .to_owned(),
    )
}

fn grant(provider: Provider) -> Grant {
    Grant::read(|k| environment(provider, k)).expect("simulated schedule")
}

fn reply(p: Provider, case: usize) -> String {
    String::from_utf8(
        Sample::baseline(p).cassette.interactions[case]
            .response
            .body(),
    )
    .expect("UTF-8 fixture")
}

#[test]
fn key_alone_or_rerun_cannot_enable_calls() {
    assert!(Grant::read(|k| (k == "VERONA_SMOKE_KEY").then(|| FAKE.to_owned())).is_err());
    for (name, bad) in [
        ("VERONA_SMOKE_KEY", " "),
        ("GITHUB_EVENT_NAME", "pull_request"),
        ("GITHUB_RUN_ATTEMPT", "2"),
        ("VERONA_SMOKE_ENABLED", "false"),
        ("VERONA_SMOKE_PROVIDER", "other"),
        ("VERONA_SMOKE_UNTIL", "never"),
        ("GITHUB_RUN_ID", "0"),
    ] {
        let read = |k: &str| {
            if k == name {
                Some(bad.to_owned())
            } else {
                environment(Subq, k)
            }
        };
        assert!(
            matches!(Grant::read(read), Err(Failure::Disabled)),
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_review_candidate_must_replay_and_contain_only_the_public_contract() {
    for p in PROVIDERS {
        let server = MockServer::start().await;
        let counter = std::sync::atomic::AtomicUsize::new(0);
        Mock::given(method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                let case = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut data = reply(p, case);
                if matches!(p, Subq | Jev) {
                    data.insert_str(
                        1,
                        &format!(r#""external_id":"{FAKE}","untrusted":"drop-me","#),
                    );
                } else {
                    data = data
                        .replace("msg_fixture", FAKE)
                        .replace("resp_fixture", FAKE)
                        .replace(r#""x""#, r#""drop-me""#);
                }
                ResponseTemplate::new(200)
                    .insert_header("x-request-id", FAKE)
                    .set_body_raw(data, p.content_type())
            })
            .mount(&server)
            .await;
        let candidate = grant(p)
            .probe(&server.uri(), || NOW, LIMIT)
            .await
            .unwrap_or_else(|e| panic!("{p:?} {e:?}"));
        let data = std::str::from_utf8(&candidate).expect("UTF-8 candidate");
        for unsupported in [
            FAKE,
            "drop-me",
            "x-request-id",
            "untrusted",
            "external_id",
            "replay-only",
        ] {
            assert!(!data.contains(unsupported), "{p:?} {unsupported}");
        }
        let sample: Sample = serde_json::from_slice(&candidate).expect("parse candidate");
        assert!(matches!(
            sample.source,
            Source::Scheduled {
                run_id: 42,
                unix_seconds: NOW
            }
        ));
        sample.replay(p).await.expect("candidate replay");
        let calls = server.received_requests().await.expect("recorded requests");
        assert_eq!(calls.len(), CALLS);
        for (call, item) in calls.iter().zip(&sample.cassette.interactions) {
            assert_eq!(call.body, item.request.body.as_bytes());
            match p {
                Anthropic => {
                    assert_eq!(call.headers["x-api-key"], FAKE);
                    assert_eq!(call.headers["anthropic-version"], "2026-10-21");
                }
                Gemini => assert_eq!(call.headers["x-goog-api-key"], FAKE),
                Subq | Jev | OpenAi => {
                    assert_eq!(call.headers["authorization"], format!("Bearer {FAKE}"));
                }
            }
        }
    }
}

#[tokio::test]
async fn approval_is_checked_before_every_request() {
    let server = MockServer::start().await;
    Mock::given(path("/v1/systemone"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(reply(Subq, 0), "application/json"))
        .mount(&server)
        .await;
    for now in [0, NOW + 590, NOW + 600, NOW + 999] {
        assert_eq!(
            grant(Subq).probe(&server.uri(), || now, LIMIT).await,
            Err(Failure::Disabled)
        );
    }
    assert!(
        server
            .received_requests()
            .await
            .expect("recorded requests")
            .is_empty()
    );
    let reads = Cell::new(0);
    let clock = || {
        reads.set(reads.get() + 1);
        if reads.get() <= 2 { NOW } else { NOW + 600 }
    };
    assert_eq!(
        grant(Subq).probe(&server.uri(), clock, LIMIT).await,
        Err(Failure::Disabled)
    );
    assert_eq!(
        server
            .received_requests()
            .await
            .expect("recorded requests")
            .len(),
        1
    );
}

async fn reject(p: Provider, response: ResponseTemplate, timeout: Duration) -> Failure {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(response)
        .mount(&server)
        .await;
    let failure = grant(p)
        .probe(&server.uri(), || NOW, timeout)
        .await
        .expect_err("must fail");
    let received = server
        .received_requests()
        .await
        .expect("recorded requests")
        .len();
    if failure == Failure::Timeout {
        // The timeout also covers sending the request. On a loaded machine it
        // can pass before the server reads the request, so none may arrive. A
        // second one would be a retry.
        assert!(received <= 1, "received {received} requests");
    } else {
        assert_eq!(received, 1);
    }
    failure
}

#[tokio::test]
async fn unavailable_exhausted_or_oversized_never_retry_or_write_a_candidate() {
    for status in [301, 401, 402, 403, 404, 429, 500, 503, 529] {
        let response = ResponseTemplate::new(status)
            .set_body_string(FAKE)
            .insert_header("location", "/redirect")
            .insert_header("retry-after", "0");
        assert_eq!(reject(Subq, response, LIMIT).await, Failure::Http(status));
    }
    let huge =
        ResponseTemplate::new(200).set_body_raw(vec![b'x'; RESPONSE_BYTES + 1], "application/json");
    assert_eq!(reject(Subq, huge, LIMIT).await, Failure::Budget);
    let slow = ResponseTemplate::new(200).set_delay(Duration::from_secs(2));
    assert_eq!(
        reject(Subq, slow, Duration::from_millis(300)).await,
        Failure::Timeout
    );
}

#[tokio::test]
async fn unexpected_model_usage_labels_scores_or_provider_errors_fail_closed() {
    for (field, value) in [
        ("/model", json!("other")),
        ("/usage/input_tokens", json!(0)),
        ("/usage/output_tokens", json!(1000)),
        ("/answers/q1/choice", json!("red")),
        ("/answers/q1/confidence", json!(-0.5)),
        ("/answers/q0/noul", json!(1.01)),
        ("/answers/q0", json!({"type":"error","error":FAKE})),
        (
            "/answers/q1/probabilities",
            json!({"circle":0.7,"other":0.3}),
        ),
    ] {
        let mut data: Value = serde_json::from_str(&reply(Subq, 0)).expect("decision JSON");
        *data.pointer_mut(field).expect("known field") = value;
        let failure = reject(Subq, ResponseTemplate::new(200).set_body_json(data), LIMIT).await;
        assert!(
            matches!(failure, Failure::Adapter | Failure::Budget),
            "{field}"
        );
    }
    let body = reply(Subq, 0);
    for invalid in [
        body.replace("\"q0\"", "\"q2\""),
        body.replace("\"q0\":", r#""q0":{"type":"noul","noul":0.7},"q0":"#),
        body.replace("0.45", "1e999"),
        format!(r#"{{"error":"failed",{}"#, &body[1..]),
    ] {
        let response = ResponseTemplate::new(200).set_body_raw(invalid, "application/json");
        assert!(matches!(
            reject(Subq, response, LIMIT).await,
            Failure::Adapter | Failure::Contract
        ));
    }
}

#[tokio::test]
async fn pending_openai_usage_does_not_waive_required_final_counts() {
    let body = reply(OpenAi, 1);
    let (pending, completed) = body.rsplit_once("data: ").expect("terminal snapshot");
    assert!(pending.contains("response.created") && pending.contains("response.in_progress"));
    assert_eq!(pending.matches(r#""usage":null"#).count(), 2);
    let mut terminal: Value = serde_json::from_str(completed).expect("response.completed");
    terminal["response"]["usage"] = Value::Null;
    let response = ResponseTemplate::new(200).set_body_raw(
        format!("{pending}data: {terminal}\n\n"),
        OpenAi.content_type(),
    );
    assert!(matches!(
        reject(OpenAi, response, LIMIT).await,
        Failure::Adapter | Failure::Contract | Failure::Budget
    ));
}

#[tokio::test]
async fn structural_drift_or_a_partial_stream_fails_even_on_success_status() {
    for p in PROVIDERS {
        let body = reply(p, 0);
        let changed = body.replace(p.model(), "other-version");
        for invalid in [
            changed.as_str(),
            &body[..body.len() / 2],
            r#"{"error":"fail"}"#,
        ] {
            let r = ResponseTemplate::new(200).set_body_raw(invalid, p.content_type());
            assert!(matches!(
                reject(p, r, LIMIT).await,
                Failure::Adapter | Failure::Contract
            ));
        }
    }
}

proptest::proptest! {
    #[test]
    fn expiration_never_wraps_or_becomes_an_indefinite_grant(
        now in proptest::prelude::any::<u64>(),
        remaining in 0_u64..750_000,
    ) {
        let until = now.saturating_add(remaining);
        let grant = Grant::read(|k| if k == "VERONA_SMOKE_UNTIL" {
            Some(until.to_string())
        } else { environment(Jev,k) });
        let valid = grant.is_ok_and(|g| g.check(now).is_ok());
        proptest::prop_assert_eq!(valid, (21..=518_400).contains(&(until-now)));
    }

    #[test]
    fn generated_text_is_replaced_regardless_of_encoding(text in ".{0,100}") {
        let frame = format!("data: {}\n\n", json!({"candidates":[
            {"content":{"parts":[{"text":text,"thoughtSignature":text}]},"private":text}
        ]}));
        let clean = super::projection::sanitize(Gemini,frame.as_bytes()).expect("project frame");
        let expected = format!("data: {}\n\n",json!({"candidates":[
            {"content":{"parts":[{"text":"x".repeat(text.chars().count())}]}}
        ]}));
        proptest::prop_assert_eq!(clean[0].as_bytes(),expected.as_bytes());
    }
}

#[tokio::test]
async fn an_unreviewed_input_or_mismatched_provenance_cannot_become_a_probe() {
    let mut sample = Sample::baseline(Jev);
    assert_eq!(sample.replay(Subq).await, Err(Failure::Contract));
    sample.cassette.interactions.reverse();
    assert!(sample.replay(Jev).await.is_err());
    sample.cassette.interactions.reverse();
    sample.cassette.interactions[1]
        .request
        .headers
        .push(("extra".into(), FAKE.into()));
    assert_eq!(sample.replay(Jev).await, Err(Failure::Contract));
    sample.cassette.interactions.pop();
    assert_eq!(sample.replay(Jev).await, Err(Failure::Contract));
    let mut sample = Sample::baseline(Anthropic);
    sample.cassette.interactions[0].request.body =
        verona_testkit::cassette::Body::Text("a".repeat(super::REQUEST_BYTES + 1));
    assert_eq!(sample.replay(Anthropic).await, Err(Failure::Budget));
}
