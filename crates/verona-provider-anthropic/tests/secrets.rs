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
use serde_json::json;
use tokio_util::sync::CancellationToken;
use verona_content::item::{Item, Role};
use verona_credentials::resolve::{CredentialResolver, CredentialsConfig};
use verona_provider::adapter::{Credentials, LoweredRequest, ProviderAdapter};
use verona_provider::error::ProviderError;
use verona_provider::event::{ProviderEvent, ResponseAccumulator};
use verona_provider::http::{HttpClient, HttpConfig, ProxyConfig};
use verona_provider::request::{CanonicalRequest, RequestItem};
use verona_provider_anthropic::client::{AnthropicClient, resolve_credentials};
use verona_types::secret::Secret;
use wiremock::matchers::{header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SECRET: &str = "sk-ant-api03-this-must-never-be-printed";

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

/// A server that streams a tool call for the API key, once, and refuses
/// everything else as unauthenticated.
async fn mock_server() -> MockServer {
    let sse = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/stream/tool_use.sse"),
    )
    .expect("fixture")
        + "\n";
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("x-api-key", SECRET))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("request-id", "req_logged")
                .set_body_raw(sse, "text/event-stream"),
        )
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

#[tokio::test]
async fn secrets_stay_out_of_debug_output_and_logs() {
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer({
            let captured = captured.clone();
            move || captured.clone()
        })
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let server = mock_server().await;
    let http = HttpClient::new(HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..HttpConfig::default()
    })
    .expect("HTTP client builds");
    let client = AnthropicClient::with_http(http)
        .with_base_url(&server.uri())
        .expect("valid base URL");

    // Credentials from the credentials crate, as the engine will get them.
    let env = BTreeMap::from([("ANTHROPIC_API_KEY".to_owned(), SECRET.to_owned())]);
    let resolver = CredentialResolver::with_env(CredentialsConfig::default(), env, None);
    let credentials = resolve_credentials(&resolver).expect("the key resolves");
    let bearer = Credentials::BearerToken(Secret::new(SECRET));

    let mut request = CanonicalRequest::new("claude-opus-5-5");
    request.items.push(RequestItem::new(
        "entry-1",
        Item::text(Role::User, "Hello."),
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
    let failed = collect(&client, lowered.clone(), bearer.clone()).await;
    assert!(
        matches!(failed.as_slice(), [Err(ProviderError::Auth(_))]),
        "{failed:?}"
    );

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
    assert!(
        logs.contains("Anthropic Messages request"),
        "nothing was logged:\n{logs}"
    );
    assert!(!logs.contains(SECRET), "a secret reached the logs:\n{logs}");
}
