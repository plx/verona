//! Native protocol round trips and bounded transport failures (#277).

use std::net::SocketAddr;

use super::*;
use crate::Event;
use serde_json::json;
use tokio::net::TcpListener;
use verona_model::id::{IdGen, SequentialIdGen};
use verona_types::error::ErrorChain;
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
        "reports/hook",
        "file:///report",
        "http://user@localhost",
        "https://host/hook#secret",
    ] {
        let err = HttpHook::new(endpoint, TIMEOUT, FailurePolicy::Block).unwrap_err();
        assert!(matches!(err, SetupError::Url(_)), "{err:?}");
        let text = format!("{} {err:?}", ErrorChain::new(&err));
        assert!(!text.contains(endpoint), "{text}");
    }
    for timeout in [Duration::ZERO, Duration::MAX] {
        assert!(matches!(
            HttpHook::new("https://example.org", timeout, FailurePolicy::Block),
            Err(SetupError::Timeout(HandlerKind::Http))
        ));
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
            hook.run(&request()).await.unwrap_err().to_string(),
            format!("HTTP hook returned status {code}")
        );
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

/// Accepts one request, answers with `reply` and hangs up.
#[expect(
    clippy::disallowed_methods,
    reason = "the server answers one request and ends, at the latest with the test's runtime"
)]
async fn answering(reply: &'static [u8]) -> SocketAddr {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut received = Vec::new();
        // Read the whole request, so that closing does not reset the reply.
        while !received.ends_with(br#""point":"session_start"}}"#) {
            assert_ne!(stream.read_buf(&mut received).await.unwrap(), 0);
        }
        stream.write_all(reply).await.unwrap();
    });
    address
}

/// The client's error quotes the URL, whose path or query can hold a token.
#[tokio::test]
async fn a_failed_exchange_keeps_its_cause_without_the_url() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let refused = listener.local_addr().unwrap();
    drop(listener);
    let silent = answering(b"").await;
    let cut_short = answering(b"HTTP/1.1 200 OK\r\ncontent-length: 99\r\n\r\n{").await;
    for (address, message) in [
        (refused, "HTTP hook request failed: could not connect: "),
        (silent, "HTTP hook request failed: HTTP transport error: "),
        (
            cut_short,
            "could not read HTTP hook reply: HTTP transport error: ",
        ),
    ] {
        let hook = HttpHook::new(
            &format!("http://{address}/private?token=private"),
            TIMEOUT,
            FailurePolicy::Block,
        )
        .unwrap();
        let error = hook.run(&request()).await.unwrap_err();
        let chain = ErrorChain::new(&error).to_string();
        assert!(chain.starts_with(message), "{chain}");
        assert!(!format!("{chain} {error:?}").contains("private"), "{chain}");
    }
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
        assert!(error.to_string().contains(diagnostic), "{error}");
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
                result.unwrap_err().to_string(),
                "HTTP hook reply exceeded the byte limit"
            );
        }
    }
}
