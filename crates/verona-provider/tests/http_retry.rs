//! Mock-server tests for the HTTP client and retry policy (#53).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "rate_limit_honors_retry_after checks that the server's delay really elapsed, and the thread that plays a stalled server ends by itself"
)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use verona_provider::adapter::Credentials;
use verona_provider::http::{
    BodyError, HttpClient, HttpConfig, HttpError, ProxyConfig, USER_AGENT,
};
use verona_provider::ratelimit::{
    Limits, QuotaScope, RateLimitError, RateLimitKey, RateLimits, TokenBudget,
};
use verona_provider::retry::{DelaySource, GiveUpReason, RetryPolicy, Retryable};
use verona_types::time::{ManualClock, Timestamp};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A summary of one observed attempt.
#[derive(Debug, PartialEq)]
enum Seen {
    Ok(u32),
    Retry {
        attempt: u32,
        status: Option<u16>,
        timeout: bool,
        delay: Duration,
        source: DelaySource,
    },
    GaveUp {
        attempt: u32,
        status: Option<u16>,
        reason: GiveUpReason,
    },
}

fn client(config: HttpConfig) -> HttpClient {
    HttpClient::new(HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..config
    })
    .expect("client builds")
}

fn policy() -> RetryPolicy {
    RetryPolicy {
        max_attempts: 4,
        initial_delay: Duration::from_millis(10),
        max_delay: Duration::from_secs(1),
        jitter: false,
        ..RetryPolicy::default()
    }
}

/// Mounts `response` for the next `times` requests, ahead of later mounts.
async fn respond(server: &MockServer, times: u64, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(response)
        .up_to_n_times(times)
        .mount(server)
        .await;
}

async fn send(client: &HttpClient, url: &str) -> Result<String, HttpError> {
    let response = client.send(client.post(url).body("{}")).await?;
    response
        .text_limited(1024)
        .await
        .map_err(|error| match error {
            BodyError::Read(error) => error,
            BodyError::TooLarge { limit } => {
                panic!("test bodies stay within {limit} bytes")
            }
        })
}

/// Sends until the policy's schedule stops, as the engine does, and records
/// each attempt in `log`.
async fn call(client: &HttpClient, url: &str, log: &mut Vec<Seen>) -> Result<String, HttpError> {
    let policy = policy();
    let mut schedule = policy.schedule();
    let mut attempt = 1;
    loop {
        let error = match send(client, url).await {
            Ok(body) => {
                log.push(Seen::Ok(attempt));
                return Ok(body);
            }
            Err(error) => error,
        };
        let status = error.status().map(|s| s.as_u16());
        match schedule.after_failure(&error, false) {
            Ok((delay, source)) => {
                log.push(Seen::Retry {
                    attempt,
                    status,
                    timeout: matches!(error, HttpError::FirstByteTimeout { .. }),
                    delay,
                    source,
                });
                tokio::time::sleep(delay).await;
                attempt += 1;
            }
            Err(reason) => {
                log.push(Seen::GaveUp {
                    attempt,
                    status,
                    reason,
                });
                return Err(error);
            }
        }
    }
}

#[tokio::test]
async fn rate_limit_honors_retry_after() {
    let server = MockServer::start().await;
    respond(
        &server,
        1,
        ResponseTemplate::new(429)
            .insert_header("retry-after", "1")
            .insert_header("request-id", "req_limited"),
    )
    .await;
    respond(
        &server,
        1,
        ResponseTemplate::new(200).set_body_string("done"),
    )
    .await;

    let client = client(HttpConfig::default());
    let url = format!("{}/v1/messages", server.uri());
    let mut log = Vec::new();
    let started = std::time::Instant::now();
    let body = call(&client, &url, &mut log)
        .await
        .expect("second attempt succeeds");

    assert_eq!(body, "done");
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "waited for retry-after"
    );
    assert_eq!(
        log,
        [
            Seen::Retry {
                attempt: 1,
                status: Some(429),
                timeout: false,
                delay: Duration::from_secs(1),
                source: DelaySource::RetryAfter,
            },
            Seen::Ok(2),
        ]
    );
}

#[tokio::test]
async fn a_model_cooldown_blocks_other_paths_in_its_scope_only() {
    let server = MockServer::start().await;
    respond(
        &server,
        1,
        ResponseTemplate::new(429).insert_header("retry-after", "3600"),
    )
    .await;
    let client = client(HttpConfig::default())
        .with_rate_limits(RateLimits::new(Limits::default(), Duration::ZERO));
    let post = |path: &str| {
        client
            .post(format!("{}{path}", server.uri()))
            .build()
            .unwrap()
    };
    let budget = TokenBudget::for_body(b"", Some(0));
    let err = client
        .execute_model(
            post("/v1/messages"),
            QuotaScope::for_adapter(&verona_types::ANTHROPIC_ADAPTER),
            Credentials::None,
            budget,
        )
        .await
        .expect_err("mock quota");
    assert_eq!(err.status(), Some(http::StatusCode::TOO_MANY_REQUESTS));

    // Pause only after the network exchange. The next call must fail locally.
    tokio::time::pause();
    let path = "/v1/messages/count_tokens";
    let blocked = client
        .execute_model(
            post(path),
            QuotaScope::new("anthropic"),
            Credentials::None,
            budget,
        )
        .await;
    assert!(matches!(
        blocked,
        Err(HttpError::Admission(RateLimitError::WaitExpired(_)))
    ));
    let count = RateLimitKey::new(
        QuotaScope::new("anthropic/count_tokens"),
        post(path).url(),
        &Credentials::None,
    );
    drop(client.rate_limits().acquire(count, budget).await.unwrap());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn retry_after_dates_are_measured_from_the_client_clock() {
    let server = MockServer::start().await;
    // An hour after the client's clock, and long before the system's.
    respond(
        &server,
        2,
        ResponseTemplate::new(429).insert_header("retry-after", "Wed, 01 Jan 2025 01:00:00 GMT"),
    )
    .await;
    let clock = Arc::new(ManualClock::new(Timestamp::from_unix_secs(1_735_689_600)));
    let limits = RateLimits::new(Limits::default(), Duration::ZERO);
    let client = client(HttpConfig::default())
        .with_clock(Arc::<ManualClock>::clone(&clock))
        .with_rate_limits(limits.clone());
    let url = format!("{}/v1/messages", server.uri());
    let budget = TokenBudget {
        input: 0,
        output: 0,
    };

    // A model call's status error and the admission cooldown its response
    // installs both read the date against the client's clock.
    let request = client.post(&url).body("{}").build().expect("request");
    let error = client
        .execute_model(request, QuotaScope::new("dated"), Credentials::None, budget)
        .await
        .expect_err("rate limited");
    assert_eq!(error.retry_after(), Some(Duration::from_secs(3600)));
    let key = RateLimitKey::new(
        QuotaScope::new("dated"),
        &url.parse().expect("server URL"),
        &Credentials::None,
    );
    assert!(matches!(
        limits.acquire(key, budget).await,
        Err(RateLimitError::WaitExpired(_))
    ));

    clock.advance(Duration::from_secs(3599));
    let error = client
        .send(client.post(&url).body("{}"))
        .await
        .expect_err("rate limited");
    assert_eq!(error.retry_after(), Some(Duration::from_secs(1)));
}

#[tokio::test]
async fn overloaded_and_unavailable_back_off() {
    let server = MockServer::start().await;
    respond(&server, 1, ResponseTemplate::new(503)).await;
    respond(&server, 1, ResponseTemplate::new(529)).await;
    respond(
        &server,
        1,
        ResponseTemplate::new(200).set_body_string("done"),
    )
    .await;

    let client = client(HttpConfig::default());
    let url = format!("{}/v1/messages", server.uri());
    let mut log = Vec::new();
    let body = call(&client, &url, &mut log)
        .await
        .expect("third attempt succeeds");

    assert_eq!(body, "done");
    assert_eq!(
        log,
        [
            Seen::Retry {
                attempt: 1,
                status: Some(503),
                timeout: false,
                delay: Duration::from_millis(10),
                source: DelaySource::Backoff,
            },
            Seen::Retry {
                attempt: 2,
                status: Some(529),
                timeout: false,
                delay: Duration::from_millis(20),
                source: DelaySource::Backoff,
            },
            Seen::Ok(3),
        ]
    );
}

#[tokio::test]
async fn first_byte_timeout_is_retried() {
    let server = MockServer::start().await;
    respond(
        &server,
        1,
        ResponseTemplate::new(200).set_delay(Duration::from_secs(5)),
    )
    .await;
    respond(
        &server,
        1,
        ResponseTemplate::new(200).set_body_string("done"),
    )
    .await;

    // The first response waits 5 s, so any timeout well under that fails the
    // first attempt. A whole second leaves the retry, which answers at once,
    // room on a slow runner; at 200 ms a loaded macOS runner timed out the
    // retry too and the third attempt found no mock left.
    let client = client(HttpConfig {
        first_byte_timeout: Some(Duration::from_secs(1)),
        ..HttpConfig::default()
    });
    let url = format!("{}/v1/messages", server.uri());
    let mut log = Vec::new();
    let body = call(&client, &url, &mut log)
        .await
        .expect("second attempt succeeds");

    assert_eq!(body, "done");
    assert_eq!(
        log,
        [
            Seen::Retry {
                attempt: 1,
                status: None,
                timeout: true,
                delay: Duration::from_millis(10),
                source: DelaySource::Backoff,
            },
            Seen::Ok(2),
        ]
    );
}

#[tokio::test]
async fn client_errors_are_not_retried() {
    let server = MockServer::start().await;
    respond(
        &server,
        1,
        ResponseTemplate::new(400)
            .insert_header("x-request-id", "req_bad")
            .set_body_string(r#"{"error":"bad request"}"#),
    )
    .await;

    let client = client(HttpConfig::default());
    let url = format!("{}/v1/messages", server.uri());
    let mut log = Vec::new();
    let error = call(&client, &url, &mut log).await.expect_err("400 fails");

    assert_eq!(error.request_id(), Some(&"req_bad".into()));
    let HttpError::Status(status) = &error else {
        panic!("expected a status error, got {error:?}");
    };
    assert_eq!(status.body, r#"{"error":"bad request"}"#);
    assert_eq!(
        log,
        [Seen::GaveUp {
            attempt: 1,
            status: Some(400),
            reason: GiveUpReason::NotRetryable,
        }]
    );
}

#[tokio::test]
async fn sends_user_agent_and_captures_request_id() {
    let server = MockServer::start().await;
    Mock::given(header("user-agent", USER_AGENT))
        .respond_with(ResponseTemplate::new(200).insert_header("request-id", "req_ok"))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(HttpConfig::default());
    let response = client
        .send(client.post(format!("{}/v1/messages", server.uri())))
        .await
        .expect("request succeeds");
    assert_eq!(response.request_id(), Some(&"req_ok".into()));
}

#[tokio::test]
#[expect(
    clippy::let_underscore_must_use,
    reason = "a client that has closed the connection fails the test itself"
)]
async fn stalled_body_hits_idle_timeout() {
    // A server that sends headers and one chunk, then goes quiet.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local addr");
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buf = [0_u8; 4096];
        let _ = stream.read(&mut buf);
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nrequest-id: req_stall\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n",
        );
        let _ = stream.flush();
        std::thread::sleep(Duration::from_secs(5));
    });

    let client = client(HttpConfig {
        idle_timeout: Some(Duration::from_millis(200)),
        ..HttpConfig::default()
    });
    let response = client
        .send(client.post(format!("http://{addr}/v1/messages")))
        .await
        .expect("headers arrive");
    let mut stream = response.into_byte_stream();
    let first = stream.next().await.expect("a chunk").expect("chunk ok");
    assert_eq!(&first[..], b"hello");
    let error = stream.next().await.expect("an error").expect_err("stalls");
    assert!(
        matches!(&error, HttpError::IdleTimeout { after, .. } if *after == Duration::from_millis(200)),
        "{error:?}"
    );
    assert_eq!(error.request_id(), Some(&"req_stall".into()));
    assert!(stream.next().await.is_none(), "stream ends after an error");
}

#[tokio::test]
async fn a_redirect_is_a_final_status_error_that_shows_no_target() {
    let http = client(HttpConfig::default());
    let errors = verona_testkit::redirect::refused(async |url: String| {
        http.send(http.post(url).body("private")).await
    })
    .await;
    for (status, error) in errors {
        assert_eq!(error.status(), Some(status));
        assert!(!error.is_retryable(), "{status}");
        assert_eq!(error.to_string(), format!("HTTP {status}"));
    }
}
