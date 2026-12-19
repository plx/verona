//! Native protocol round trips and bounded transport failures (#277).

use super::*;
use crate::Event;
use serde_json::json;
use verona_model::id::{IdGen, SequentialIdGen};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

fn request() -> Request {
    Request {
        session_id: SequentialIdGen::default().next_id(),
        handler: "fixture".parse().unwrap(),
        source: None,
        event: Event::SessionStart,
    }
}

const TIMEOUT: Duration = Duration::from_secs(10);

#[test]
fn config_and_diagnostics_exclude_endpoint_details() {
    assert_eq!(FailurePolicy::default(), FailurePolicy::Block);
    for endpoint in [
        "relative",
        "file:///report",
        "http://user@localhost",
        "https://host/hook#secret",
    ] {
        let err = HttpHook::new(endpoint, TIMEOUT, FailurePolicy::Block).unwrap_err();
        assert!(!err.contains(endpoint));
    }
    for timeout in [Duration::ZERO, Duration::MAX] {
        assert!(HttpHook::new("https://example.org", timeout, FailurePolicy::Block).is_err());
    }
    let hook = HttpHook::new(
        "https://example.org/test?note=private",
        TIMEOUT,
        FailurePolicy::Continue,
    )
    .unwrap();
    assert!(!format!("{hook:?}").contains("private"));
    assert_eq!(hook.failure_policy(), FailurePolicy::Continue);
}

#[tokio::test]
async fn post_carries_exact_request_and_round_trips_native_outcome() {
    let server = MockServer::start().await;
    let request = request();
    let expected = Outcome::AddContext {
        text: "Report is ready.".into(),
    };
    Mock::given(method("POST"))
        .and(path("/check"))
        .and(header("content-type", "application/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&expected))
        .expect(1)
        .mount(&server)
        .await;
    let hook = HttpHook::new(
        &format!("{}/check", server.uri()),
        TIMEOUT,
        FailurePolicy::Block,
    )
    .unwrap();
    assert_eq!(hook.run(&request).await.unwrap(), expected);
    let posts = server.received_requests().await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Request>(&posts[0].body).unwrap(),
        request
    );
}

#[tokio::test]
async fn no_retry_or_redirect_and_no_response_body_in_errors() {
    let server = MockServer::start().await;
    for code in [307, 429, 503] {
        let endpoint = format!("/{code}");
        Mock::given(method("POST"))
            .and(path(endpoint.clone()))
            .respond_with(
                ResponseTemplate::new(code)
                    .insert_header("location", "/elsewhere")
                    .insert_header("x-should-retry", "true")
                    .set_body_string("private diagnostic"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let hook = HttpHook::new(
            &format!("{}{endpoint}", server.uri()),
            TIMEOUT,
            FailurePolicy::Continue,
        )
        .unwrap();
        assert_eq!(
            hook.run(&request()).await.unwrap_err(),
            format!("HTTP hook returned status {code}")
        );
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn an_applicable_json_object_must_arrive_in_full_and_in_time() {
    let server = MockServer::start().await;
    let oversized = format!(r#"{{"outcome":"continue"}}{}"#, " ".repeat(MAX_REPLY_BYTES));
    for (index, (response, timeout, diagnostic)) in [
        (
            ResponseTemplate::new(204),
            TIMEOUT,
            "invalid HTTP hook reply",
        ),
        (
            ResponseTemplate::new(200).set_body_json(json!({"outcome":"continue","approve":true})),
            TIMEOUT,
            "invalid HTTP hook reply",
        ),
        (
            ResponseTemplate::new(200).set_body_json(json!({"outcome":"block","reason":"late"})),
            TIMEOUT,
            "only a proposed tool",
        ),
        (
            ResponseTemplate::new(200).set_body_string(oversized),
            TIMEOUT,
            "byte limit",
        ),
        (
            ResponseTemplate::new(200).set_delay(Duration::from_secs(10)),
            Duration::from_millis(100),
            "timed out",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let endpoint = format!("/{index}");
        Mock::given(method("POST"))
            .and(path(endpoint.clone()))
            .respond_with(response)
            .mount(&server)
            .await;
        let hook = HttpHook::new(
            &format!("{}{endpoint}", server.uri()),
            timeout,
            FailurePolicy::Block,
        )
        .unwrap();
        let error = hook.run(&request()).await.unwrap_err();
        assert!(error.contains(diagnostic), "{error}");
    }
}

#[tokio::test]
async fn the_reply_limit_admits_exactly_its_byte_count() {
    // A valid reply padded with trailing whitespace to the limit, then to
    // one byte past it. verona-provider's bounded reader tests how chunks
    // sum toward the limit.
    let server = MockServer::start().await;
    for (endpoint, len, accepted) in [
        ("/at", MAX_REPLY_BYTES, true),
        ("/over", MAX_REPLY_BYTES + 1, false),
    ] {
        let mut reply = br#"{"outcome":"continue"}"#.to_vec();
        reply.resize(len, b' ');
        Mock::given(method("POST"))
            .and(path(endpoint))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(reply))
            .mount(&server)
            .await;
        let hook = HttpHook::new(
            &format!("{}{endpoint}", server.uri()),
            TIMEOUT,
            FailurePolicy::Block,
        )
        .unwrap();
        let result = hook.run(&request()).await;
        if accepted {
            assert_eq!(result.unwrap(), Outcome::Continue {});
        } else {
            assert_eq!(
                result.unwrap_err(),
                "HTTP hook reply exceeded the byte limit"
            );
        }
    }
}
