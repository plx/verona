//! Credentials never reach debug output or logs.
//!
//! Part of #93: Anthropic: client with auth, error mapping, and usage.
//!
//! This is its own test binary with a single test: `tracing` caches whether
//! each log site is enabled, and a test running in parallel can hit a site
//! before this test's capturing subscriber is in place, hiding lines from
//! it.

#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::StreamExt;
use http::HeaderValue;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use verona_content::item::{Item, Role};
use verona_credentials::resolve::{CredentialResolver, CredentialsConfig};
use verona_provider::adapter::{Credentials, LoweredRequest, ProviderAdapter};
use verona_provider::error::ProviderError;
use verona_provider::event::{ProviderEvent, ResponseAccumulator};
use verona_provider::http::{HttpClient, HttpConfig, ProxyConfig};
use verona_provider::request::{CanonicalRequest, RequestItem};
use verona_provider::retry::RetryPolicy;
use verona_provider_anthropic::client::{AnthropicClient, ClientError, resolve_credentials};
use verona_types::error::ErrorChain;
use verona_types::secret::Secret;
use wiremock::matchers::{header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SECRET: &str = "sk-ant-api03-this-must-never-be-printed";
const MODEL: &str = "claude-opus-5-5";
const CUSTOM: &str = "fixture-custom-model";

async fn collect(
    client: &AnthropicClient,
    request: LoweredRequest,
    credentials: Credentials,
) -> Vec<Result<ProviderEvent, ProviderError>> {
    tokio::time::timeout(
        Duration::from_secs(20),
        client
            .stream(request, credentials, CancellationToken::new())
            .collect::<Vec<_>>(),
    )
    .await
    .expect("the stream ends")
}

/// Repeat a successful ID, then cut a stream with no ID. Give the bearer
/// one retryable error before rejecting it.
async fn mock_server() -> MockServer {
    let sse = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/stream/tool_use.sse"),
    )
    .expect("fixture")
        + "\n";
    let partial = format!(
        "{}\n\ndata: fixture-partial",
        sse.split_once("\n\n").unwrap().0
    );
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("x-api-key", SECRET))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("request-id", "req_logged")
                .set_body_raw(sse, "text/event-stream"),
        )
        .up_to_n_times(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(header("x-api-key", SECRET))
        .respond_with(ResponseTemplate::new(200).set_body_raw(partial, "text/event-stream"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503).set_body_string("fixture-server-error"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("request-id", "req_denied")
                .set_body_json(json!({
                    "type": "error",
                    "error": {"type": "authentication_error", "message": "invalid x-api-key"},
                    "request_id": "req_denied",
                })),
        )
        .mount(&server)
        .await;
    server
}

async fn rejected(
    client: &AnthropicClient,
    request: &LoweredRequest,
    bearer: &Credentials,
) -> ProviderError {
    let policy = RetryPolicy {
        initial_delay: Duration::from_millis(1),
        jitter: false,
        ..RetryPolicy::default()
    };
    let mut schedule = policy.schedule();
    loop {
        let mut events = collect(client, request.clone(), bearer.clone()).await;
        assert_eq!(events.len(), 1);
        let error = events
            .pop()
            .expect("one error")
            .expect_err("the server refuses the bearer");
        let Ok((delay, _)) = schedule.after_failure(&error, false) else {
            return error;
        };
        tokio::time::sleep(delay).await;
    }
}

/// Collects everything `tracing` writes, for the no-secrets test.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The password of a proxy. The second form is the one in a header.
const PROXY_PASSWORD: [&str; 2] = ["fixture-proxy-password", "maXh0dXJlLXByb3h5LXBhc3N3b3Jk"];

/// Sends a request through a proxy with a password, and builds clients with
/// addresses that cannot be read. Returns every text that this gives.
async fn proxy_texts() -> String {
    let build = |address: String| -> Result<AnthropicClient, ClientError> {
        let config = HttpConfig {
            proxy: ProxyConfig::Url(address.into()),
            ..HttpConfig::default()
        };
        Ok(AnthropicClient::with_http(HttpClient::new(config)?))
    };
    let proxy = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&proxy)
        .await;
    let [password, encoded] = PROXY_PASSWORD;
    let client = build(format!("http://user:{password}@{}", proxy.address()))
        .expect("a client")
        .with_base_url("http://verona.invalid")
        .expect("valid base URL");
    let request = client
        .lower(&CanonicalRequest::new(MODEL))
        .expect("request lowers");
    let answer = collect(&client, request, Credentials::ApiKey(Secret::new(SECRET))).await;
    let requests = proxy.received_requests().await.expect("recorded");
    // The password is really there, so the checks are not vacuous.
    let login = requests[0].headers["proxy-authorization"].to_str();
    assert!(login.expect("ASCII").contains(encoded));

    let refused = [
        format!("user:{password}@127.0.0.1:99999"),
        format!("user:{password}/@127.0.0.1:1"),
        format!("http://user:1/{password}@127.0.0.1:1"),
        format!("http://{password}/@127.0.0.1:1"),
        format!("socks9://user:{password}@127.0.0.1:1"),
    ]
    .map(|address| match build(address) {
        Ok(client) => format!("{client:?}"),
        Err(error) => format!("{} {error:?}", ErrorChain::new(&error)),
    });
    format!("{client:?}\n{answer:?}\n{}", refused.join("\n"))
}

#[tokio::test]
async fn secrets_stay_out_of_debug_output_and_logs() {
    verona_log::install_strict().expect("dedicated test process");
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::TRACE)
        .json()
        .with_writer({
            let captured = captured.clone();
            move || captured.clone()
        })
        .finish();
    let _guard = tracing_subscriber::util::SubscriberInitExt::set_default(subscriber);

    let server = mock_server().await;
    let http = HttpClient::new(HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..HttpConfig::default()
    })
    .expect("HTTP client builds");
    let client = AnthropicClient::with_http(http)
        .with_base_url(&format!("{}/fixture-private-prefix", server.uri()))
        .expect("valid base URL");

    // Credentials from the credentials crate, as the engine will get them.
    let env = BTreeMap::from([("ANTHROPIC_API_KEY".to_owned(), SECRET.to_owned())]);
    let resolver = CredentialResolver::with_env(CredentialsConfig::default(), env, None);
    let credentials = resolve_credentials(&resolver).expect("the key resolves");
    let bearer = Credentials::BearerToken(Secret::new(SECRET));

    let mut request = CanonicalRequest::new(MODEL);
    request.items.push(RequestItem::new(
        "entry-1",
        Item::text(Role::User, "fixture-prompt"),
    ));
    let lowered = client.lower(&request).expect("request lowers");
    let with_key = client
        .build_request(&lowered, &credentials)
        .expect("request builds");
    let with_token = client
        .build_request(&lowered, &bearer)
        .expect("request builds");
    // The secret is really there, so the checks below are not vacuous.
    assert_eq!(
        with_key
            .headers()
            .get("x-api-key")
            .map(HeaderValue::as_bytes),
        Some(SECRET.as_bytes())
    );
    assert_eq!(
        with_token
            .headers()
            .get("authorization")
            .map(HeaderValue::as_bytes),
        Some(format!("Bearer {SECRET}").as_bytes())
    );

    let succeeded = collect(&client, lowered.clone(), credentials.clone()).await;
    let mut response = ResponseAccumulator::new();
    for event in &succeeded {
        response
            .apply(event.as_ref().expect("no stream error"))
            .expect("events follow the contract");
    }
    assert!(response.finish().is_complete());
    request.model = CUSTOM.into();
    let custom = client.lower(&request).expect("custom model lowers");
    let repeated = collect(&client, custom.clone(), credentials.clone()).await;
    assert!(repeated.iter().all(Result::is_ok));
    let cut = collect(&client, custom, credentials.clone()).await;
    assert!(matches!(
        cut.last(),
        Some(Err(ProviderError::StreamInterrupted { .. }))
    ));
    let failed = rejected(&client, &lowered, &bearer).await;
    let ProviderError::Auth(detail) = &failed else {
        panic!("expected an authentication error, got {failed:?}");
    };
    assert_eq!(detail.message, "invalid x-api-key");
    assert_eq!(detail.request_id, Some("req_denied".into()));

    let shown = format!(
        "{client:?}\n{with_key:?}\n{with_token:?}\n{credentials:?}\n{bearer:?}\n\
         {resolver:?}\n{lowered:?}\n{succeeded:?}\n{failed:?}"
    );
    assert!(shown.contains("Sensitive"), "{shown}");
    assert!(
        !shown.contains(SECRET),
        "a secret reached debug output:\n{shown}"
    );

    let logs = captured.text();
    assert!(!logs.contains(SECRET), "a secret reached the logs:\n{logs}");
    check_diagnostics(&logs);

    let shown = proxy_texts().await;
    let logs = captured.text();
    // The log has the line of the HTTP client about the proxy.
    assert!(logs.contains("proxy(http://127.0.0.1:"), "{logs}");
    for part in PROXY_PASSWORD {
        assert!(
            !shown.contains(part),
            "the proxy's password is in a text:\n{shown}"
        );
        assert!(
            !logs.contains(part),
            "the proxy's password is in the logs:\n{logs}"
        );
    }
    assert_eq!(shown.matches("cannot read the proxy address").count(), 5);
}

fn tag(event: &Value) -> &str {
    let tag = event["request_id"].as_str().expect("present request ID");
    let hex = tag.strip_prefix("tag:").expect("correlation tag");
    assert_eq!(hex.len(), 32);
    assert!(hex.bytes().all(|b| b.is_ascii_hexdigit()));
    tag
}

fn check_diagnostics(logs: &str) {
    let mut by_target = BTreeMap::<String, Vec<Value>>::new();
    for line in logs.lines() {
        let mut event: Value = serde_json::from_str(line).expect("JSON log");
        let target = event["target"].as_str().unwrap();
        if target.starts_with("verona_provider") {
            assert_eq!(event["level"], "DEBUG");
            by_target
                .entry(target.to_owned())
                .or_default()
                .push(event["fields"].take());
        }
    }
    let client = &by_target["verona_provider_anthropic::client"];
    assert_eq!(client.len(), 10);
    let id = tag(&client[1]);
    let denied = tag(&client[9]);
    assert_ne!(denied, id);
    let sending = |model: &str| {
        json!({
            "message": "sending Anthropic Messages request", "model": model, "operation": "v1/messages"
        })
    };
    let response = |model: &str| {
        json!({
            "message": "Anthropic Messages response started", "model": model,
            "status": 200, "request_id": id
        })
    };
    assert_eq!(
        client.as_slice(),
        [
            sending(MODEL),
            response(MODEL),
            sending("unknown"),
            response("unknown"),
            sending("unknown"),
            json!({
                "message": "Anthropic Messages response started", "model": "unknown", "status": 200
            }),
            sending(MODEL),
            json!({
                "message": "Anthropic Messages request failed", "model": MODEL, "kind": "overloaded",
                "status": 503
            }),
            sending(MODEL),
            json!({
                "message": "Anthropic Messages request failed", "model": MODEL, "kind": "auth",
                "status": 401, "request_id": denied
            }),
        ]
    );
    assert_eq!(
        by_target["verona_provider::sse"],
        [json!({"message": "SSE stream ended in the middle of an event"})]
    );
    assert_eq!(
        by_target["verona_provider::retry"],
        [
            json!({"message":"attempt failed, retry allowed", "attempt":1, "delay":1_000_000, "source":"Backoff"}),
            json!({"message":"attempt failed, giving up", "attempt":2, "reason":"NotRetryable"}),
        ]
    );
    assert_eq!(by_target.len(), 3);
}
