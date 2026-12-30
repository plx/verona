//! The Anthropic client against a mock Messages API, and one live smoke test.
//!
//! Part of #93: Anthropic: client with auth, error mapping, and usage.
//!
//! Every test but the live one runs against a local [`wiremock`] server, so
//! no network or key is needed. The check that secrets stay out of debug
//! output and logs is in `tests/secrets.rs`, a binary of its own, so that no
//! other test races its log capture. The live test is ignored by default and
//! skips itself when no key resolves; run it with
//! `ANTHROPIC_API_KEY=... cargo test -p verona-provider-anthropic --test client -- --ignored`.

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the opt-in live smoke test reads its base URL and model from the environment, and the cancellation test awaits its task"
)]

use std::path::Path;
use std::time::Duration;

use futures::StreamExt;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use verona_content::block::{ContentBlock, ToolResultBlock};
use verona_content::item::{Item, Role};
use verona_credentials::resolve::{CredentialResolver, CredentialsConfig};
use verona_provider::adapter::{Credentials, LoweredRequest, ProviderAdapter};
use verona_provider::error::{ErrorDetail, ProviderError};
use verona_provider::event::{DecodedResponse, ProviderEvent, ResponseAccumulator, StopReason};
use verona_provider::http::{HttpClient, HttpConfig, ProxyConfig};
use verona_provider::ratelimit::{
    Limits, QuotaScope, RateLimitError, RateLimitKey, RateLimits, TokenBudget,
};
use verona_provider::request::{
    CanonicalRequest, ReasoningControls, RequestItem, RequestSourceRef, ToolDefinition,
};
use verona_provider_anthropic::client::{AnthropicClient, resolve_credentials};
use verona_provider_anthropic::error::REQUEST_TOO_LARGE;
use verona_provider_anthropic::wire::API_VERSION;
use verona_types::error::ErrorChain;
use verona_types::secret::Secret;
use verona_types::{BilledTokens, ReasoningEffort};
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SECRET: &str = "sk-ant-api03-this-must-never-be-printed";

/// A client for `server` that ignores any proxy in the environment.
fn client_for(server: &MockServer) -> AnthropicClient {
    client_with_limits(server, RateLimits::shared())
}

fn client_with_limits(server: &MockServer, limits: RateLimits) -> AnthropicClient {
    client_at(&server.uri(), limits)
}

fn client_at(base: &str, limits: RateLimits) -> AnthropicClient {
    let http = HttpClient::new(HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..HttpConfig::default()
    })
    .expect("HTTP client builds");
    AnthropicClient::with_http(http.with_rate_limits(limits))
        .with_base_url(base)
        .expect("mock server URI is a valid base URL")
}

fn api_key() -> Credentials {
    Credentials::ApiKey(Secret::new(SECRET))
}

/// A recorded response body, ending in the blank line that dispatches its
/// last event, as the API sends it.
fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/stream")
        .join(name);
    let mut body = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    while !body.ends_with("\n\n") {
        body.push('\n');
    }
    body
}

/// A `200` streamed response with `body`.
fn sse(body: impl Into<String>, request_id: &str) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("request-id", request_id)
        .set_body_raw(body.into(), "text/event-stream")
}

/// An API error response.
fn api_error(status: u16, kind: &str, message: &str, request_id: &str) -> ResponseTemplate {
    ResponseTemplate::new(status)
        .insert_header("request-id", request_id)
        .set_body_json(json!({
            "type": "error",
            "error": {"type": kind, "message": message},
            "request_id": request_id,
        }))
}

/// A one-message request lowered by `client`.
fn hello(client: &AnthropicClient) -> LoweredRequest {
    let mut request = CanonicalRequest::new("claude-opus-5-5");
    request.items.push(RequestItem::new(
        "entry-1",
        Item::text(Role::User, "Hello."),
    ));
    client.lower(&request).expect("request lowers")
}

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

/// Rebuild a response from a stream that must succeed.
fn accumulate(events: Vec<Result<ProviderEvent, ProviderError>>) -> DecodedResponse {
    let mut accumulator = ResponseAccumulator::new();
    for event in events {
        accumulator
            .apply(&event.expect("no stream error"))
            .expect("events follow the contract");
    }
    accumulator.finish()
}

/// The stream's only item, which must be an error.
fn only_error(events: Vec<Result<ProviderEvent, ProviderError>>) -> ProviderError {
    let [Err(error)] = <[_; 1]>::try_from(events).expect("exactly one item") else {
        panic!("the only item is not an error");
    };
    error
}

#[tokio::test]
async fn requests_carry_auth_version_beta_and_the_lowered_body() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", SECRET))
        .and(header("anthropic-version", API_VERSION))
        .and(header("anthropic-beta", "fast-mode-2026-02-01"))
        .and(header("content-type", "application/json"))
        .respond_with(sse(fixture("text.sse"), "req_ok"))
        .expect(1)
        .mount(&server)
        .await;
    let client = client_for(&server);

    let mut request = CanonicalRequest::new("claude-opus-5-5");
    request.items.push(RequestItem::new(
        "entry-1",
        Item::text(Role::User, "Hello."),
    ));
    request.extras.insert(
        verona_types::ANTHROPIC_NAMESPACE.clone(),
        json!({"betas": ["fast-mode-2026-02-01"]})
            .as_object()
            .cloned()
            .expect("an object"),
    );
    let lowered = client.lower(&request).expect("request lowers");
    let body = lowered.body.clone();

    let response = accumulate(collect(&client, lowered, api_key()).await);
    assert!(response.is_complete());
    assert_eq!(response.blocks, [ContentBlock::text("Hello!")]);

    let received = server.received_requests().await.expect("recording is on");
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].body, body, "the body is sent byte for byte");
    assert!(received[0].headers.get("authorization").is_none());
}

/// The error says what is wrong with the credential and never shows it (#791).
#[test]
fn a_credential_that_cannot_be_a_header_says_why() {
    let client = client_at("http://localhost", RateLimits::shared());
    let request = hello(&client);
    for (credentials, expected) in [
        (
            Credentials::ApiKey(Secret::new(" ")),
            "the API key is not a valid header value: blank credential",
        ),
        (
            Credentials::BearerToken(Secret::new("private\n")),
            "the bearer token is not a valid header value: failed to parse header value",
        ),
    ] {
        let error = client.build_request(&request, &credentials).unwrap_err();
        assert_eq!(
            error,
            ProviderError::InvalidRequest(ErrorDetail::new(expected))
        );
    }
}

#[tokio::test]
async fn bearer_tokens_and_no_credentials_are_sent_as_such() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("authorization", "Bearer oauth-token"))
        .respond_with(sse(fixture("text.sse"), "req_bearer"))
        .expect(1)
        .mount(&server)
        .await;
    let client = client_for(&server);
    let bearer = Credentials::BearerToken(Secret::new("oauth-token"));
    assert!(accumulate(collect(&client, hello(&client), bearer).await).is_complete());
    let received = server.received_requests().await.expect("recording is on");
    assert!(received[0].headers.get("x-api-key").is_none());

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(fixture("text.sse"), "req_none"))
        .expect(1)
        .mount(&server)
        .await;
    let client = client_for(&server);
    assert!(accumulate(collect(&client, hello(&client), Credentials::None).await).is_complete());
    let received = server.received_requests().await.expect("recording is on");
    assert!(received[0].headers.get("x-api-key").is_none());
    assert!(received[0].headers.get("authorization").is_none());
}

#[tokio::test]
async fn a_base_url_with_a_path_prefix_is_honored() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/gateway/anthropic/v1/messages"))
        .respond_with(sse(fixture("text.sse"), "req_prefix"))
        .expect(1)
        .mount(&server)
        .await;
    let client = client_for(&server)
        .with_base_url(&format!("{}/gateway/anthropic", server.uri()))
        .expect("valid base URL");
    assert!(accumulate(collect(&client, hello(&client), api_key()).await).is_complete());
}

/// One error response and what it must become.
struct ErrorCase {
    status: u16,
    kind: &'static str,
    message: &'static str,
    retry_header: Option<(&'static str, &'static str)>,
    variant: &'static str,
    code: &'static str,
    retry_after: Option<Duration>,
}

#[tokio::test]
async fn each_api_error_maps_onto_the_taxonomy() {
    let case = |status, kind, message, variant| ErrorCase {
        status,
        kind,
        message,
        retry_header: None,
        variant,
        code: kind,
        retry_after: None,
    };
    let cases = [
        case(
            400,
            "invalid_request_error",
            "messages: roles must alternate between \"user\" and \"assistant\"",
            "invalid_request",
        ),
        case(
            400,
            "invalid_request_error",
            "prompt is too long: 1048577 tokens > 1000000 maximum",
            "context_too_long",
        ),
        case(401, "authentication_error", "invalid x-api-key", "auth"),
        case(402, "billing_error", "Billing error", "auth"),
        case(403, "permission_error", "Permission denied", "auth"),
        case(
            404,
            "not_found_error",
            "model: claude-nope",
            "invalid_request",
        ),
        case(
            413,
            "request_too_large",
            "Request exceeds the maximum allowed number of bytes.",
            "invalid_request",
        ),
        ErrorCase {
            retry_header: Some(("retry-after", "7")),
            retry_after: Some(Duration::from_secs(7)),
            ..case(429, "rate_limit_error", "Rate limited", "rate_limited")
        },
        case(500, "api_error", "Internal server error", "server"),
        case(504, "timeout_error", "Request timed out", "server"),
        ErrorCase {
            retry_header: Some(("retry-after-ms", "2500")),
            retry_after: Some(Duration::from_millis(2500)),
            ..case(529, "overloaded_error", "Overloaded", "overloaded")
        },
    ];
    for case in cases {
        let server = MockServer::start().await;
        let request_id = format!("req_{}", case.status);
        let mut template = api_error(case.status, case.kind, case.message, &request_id);
        if let Some((name, value)) = case.retry_header {
            template = template.insert_header(name, value);
        }
        Mock::given(method("POST"))
            .respond_with(template)
            .expect(1)
            .mount(&server)
            .await;
        let client = client_for(&server);

        let error = only_error(collect(&client, hello(&client), api_key()).await);
        assert_eq!(error.kind(), case.variant, "{} {}", case.status, case.kind);
        assert_eq!(error.retry_after(), case.retry_after, "{}", case.kind);
        let detail = error.detail().expect("a detail");
        assert_eq!(detail.status, Some(case.status));
        assert_eq!(detail.message, case.message);
        assert_eq!(detail.code.as_deref(), Some(case.code));
        assert_eq!(detail.request_id, Some(request_id.into()));
    }
}

#[tokio::test]
async fn a_failure_with_should_retry_false_keeps_its_class_and_is_not_retryable() {
    let hint = Some(Duration::from_secs(7));
    for (status, kind, variant, retry_after) in [
        (429, "rate_limit_error", "rate_limited", hint),
        (529, "overloaded_error", "overloaded", hint),
        (500, "api_error", "server", None),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                api_error(status, kind, "no room", "req_final")
                    .insert_header("retry-after", "7")
                    .insert_header("x-should-retry", "false"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = client_for(&server);

        let error = only_error(collect(&client, hello(&client), api_key()).await);
        assert_eq!(error.kind(), variant, "{status}");
        assert_eq!(error.retry_after(), retry_after, "{status}");
        assert!(!error.is_retryable(), "{status}");
    }
}

#[tokio::test]
async fn a_proxy_error_page_maps_by_status() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(413).set_body_raw(
            "<html><body>413 Request Entity Too Large</body></html>",
            "text/html",
        ))
        .mount(&server)
        .await;
    let client = client_for(&server);
    let error = only_error(collect(&client, hello(&client), api_key()).await);
    assert_eq!(error.kind(), "invalid_request");
    let detail = error.detail().expect("a detail");
    assert_eq!(detail.code.as_deref(), Some(REQUEST_TOO_LARGE));
    assert!(detail.message.contains("413 Request Entity Too Large"));
    assert_eq!(detail.request_id, None);
}

#[tokio::test]
async fn an_error_event_mid_stream_interrupts_with_the_request_id() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(fixture("overloaded.sse"), "req_mid"))
        .mount(&server)
        .await;
    let client = client_for(&server);
    let mut events = collect(&client, hello(&client), api_key()).await;
    let Some(Err(ProviderError::StreamInterrupted { cause, decoded })) = events.pop() else {
        panic!("the stream did not end in an interruption");
    };
    assert!(events.iter().all(Result::is_ok));
    assert!(
        matches!(*cause, ProviderError::Overloaded { .. }),
        "{cause}"
    );
    assert!(cause.is_retryable());
    // The error event's own request id wins over the header's.
    assert_eq!(
        cause.detail().and_then(|d| d.request_id.as_ref()),
        Some(&"req_011CSHoEeqs5C35K2UUqR7Fy".into())
    );
    assert_eq!(decoded.blocks, [ContentBlock::text("The answer is")]);
}

#[tokio::test]
async fn a_body_cut_short_is_a_network_interruption() {
    let server = MockServer::start().await;
    let body: String = fixture("text.sse")
        .split_inclusive("\n\n")
        .take(4)
        .collect();
    Mock::given(method("POST"))
        .respond_with(sse(body, "req_cut"))
        .mount(&server)
        .await;
    let client = client_for(&server);
    let mut events = collect(&client, hello(&client), api_key()).await;
    let Some(Err(ProviderError::StreamInterrupted { cause, .. })) = events.pop() else {
        panic!("the stream did not end in an interruption");
    };
    assert!(matches!(*cause, ProviderError::Network { .. }), "{cause}");
    assert_eq!(
        cause.detail().and_then(|d| d.request_id.as_ref()),
        Some(&"req_cut".into())
    );
}

#[tokio::test]
async fn a_refused_connection_is_a_network_error() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("address");
    drop(listener);
    let http = HttpClient::new(HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..HttpConfig::default()
    })
    .expect("HTTP client builds");
    let client = AnthropicClient::with_http(http)
        .with_base_url(&format!("http://{address}"))
        .expect("valid base URL");
    let error = only_error(collect(&client, hello(&client), api_key()).await);
    assert_eq!(error.kind(), "network", "{error}");
    assert!(error.is_retryable());
}

#[tokio::test]
async fn cancelling_while_waiting_for_headers_stops_at_once() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse(fixture("text.sse"), "req_slow").set_delay(Duration::from_secs(60)))
        .mount(&server)
        .await;
    let client = client_for(&server);
    let cancel = CancellationToken::new();
    let events = client.stream(hello(&client), api_key(), cancel.clone());
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
    });
    let events = tokio::time::timeout(Duration::from_secs(10), events.collect::<Vec<_>>())
        .await
        .expect("cancelling ended the stream");
    canceller.await.expect("canceller ran");
    assert!(matches!(only_error(events), ProviderError::Cancelled));
}

#[tokio::test]
async fn a_request_lowered_elsewhere_is_refused_before_sending() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let client = client_for(&server);

    let mut foreign = hello(&client);
    foreign.adapter.id = verona_types::OPENAI_ADAPTER.clone();
    let error = only_error(collect(&client, foreign, api_key()).await);
    assert_eq!(error.kind(), "invalid_request");

    let mut smuggled = hello(&client);
    smuggled
        .headers
        .push(("Authorization".to_owned(), format!("Bearer {SECRET}")));
    let error = only_error(collect(&client, smuggled, api_key()).await);
    assert_eq!(error.kind(), "invalid_request");
    assert!(!format!("{error} {error:?}").contains(SECRET));

    for broken in [
        Credentials::ApiKey(Secret::new(format!("{SECRET}\n"))),
        Credentials::ApiKey(Secret::new("  ")),
        Credentials::BearerToken(Secret::new("")),
    ] {
        let error = only_error(collect(&client, hello(&client), broken).await);
        assert_eq!(error.kind(), "invalid_request");
        assert!(!format!("{error} {error:?}").contains(SECRET));
    }
}

/// A streamed tool call, its result sent back, and the final answer: two
/// full round trips through lowering, the HTTP client and the decoder.
#[tokio::test]
async fn a_streamed_tool_call_exchange_end_to_end() {
    let server = MockServer::start().await;
    let client = client_for(&server);

    let mut request = CanonicalRequest::new("claude-opus-5-5");
    request.preamble.tools.push(ToolDefinition::function(
        "tool-weather",
        "get_weather",
        "Get the current weather in a given location.",
        json!({
            "type": "object",
            "properties": {
                "location": {"type": "string"},
                "unit": {"type": "string", "enum": ["celsius", "fahrenheit"]},
            },
            "required": ["location"],
        }),
    ));
    request.items.push(RequestItem::new(
        "entry-1",
        Item::text(Role::User, "What's the weather like in San Francisco?"),
    ));

    // Turn 1: the model calls the tool.
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_string_contains("\"get_weather\""))
        .respond_with(sse(fixture("tool_use.sse"), "req_turn_1"))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    let lowered = client.lower(&request).expect("turn 1 lowers");
    let sent: Value = serde_json::from_slice(&lowered.body).expect("JSON body");
    assert_eq!(sent["stream"], true);
    assert_eq!(sent["tools"][0]["name"], "get_weather");

    let turn_1 = accumulate(collect(&client, lowered, api_key()).await);
    assert!(turn_1.is_complete());
    assert_eq!(turn_1.stop, Some(StopReason::ToolUse));
    assert_eq!(turn_1.usage.input_tokens, Some(BilledTokens::new(472)));
    assert_eq!(turn_1.usage.output_tokens, Some(BilledTokens::new(89)));
    let [ContentBlock::Text(text), ContentBlock::ToolCall(call)] = turn_1.blocks.as_slice() else {
        panic!("expected text then a tool call, got {:?}", turn_1.blocks);
    };
    assert_eq!(
        text.text,
        "Okay, let's check the weather for San Francisco, CA:"
    );
    assert_eq!(call.name.as_str(), "get_weather");
    assert_eq!(
        call.arguments,
        json!({"location": "San Francisco, CA", "unit": "fahrenheit"})
    );

    // Turn 2: the tool's result goes back and the model answers.
    request.items.push(RequestItem::new(
        "entry-2",
        Item::assistant(turn_1.blocks.clone()),
    ));
    request.items.push(RequestItem::new(
        "entry-3",
        Item::user(vec![
            ToolResultBlock::new(call.id.clone(), vec![ContentBlock::text("68°F and sunny")])
                .into(),
        ]),
    ));
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_string_contains("\"tool_result\""))
        .respond_with(sse(fixture("text.sse"), "req_turn_2"))
        .expect(1)
        .mount(&server)
        .await;
    let lowered = client.lower(&request).expect("turn 2 lowers");
    assert_eq!(
        lowered.unaccounted_sources(&request),
        Vec::<&RequestSourceRef>::new()
    );
    let turn_2 = accumulate(collect(&client, lowered, api_key()).await);
    assert!(turn_2.is_complete());
    assert_eq!(turn_2.stop, Some(StopReason::EndTurn));
    assert_eq!(turn_2.blocks, [ContentBlock::text("Hello!")]);

    let received = server.received_requests().await.expect("recording is on");
    assert_eq!(received.len(), 2);
    let sent: Value = received[1].body_json().expect("JSON body");
    let messages = sent["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"][1]["type"], "tool_use");
    assert_eq!(messages[1]["content"][1]["id"], call.id.as_str());
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(messages[2]["content"][0]["type"], "tool_result");
    assert_eq!(messages[2]["content"][0]["tool_use_id"], call.id.as_str());
}

#[tokio::test]
async fn omitted_and_redacted_reasoning_survive_a_tool_exchange_on_the_wire() {
    let server = MockServer::start().await;
    let client = client_for(&server);
    let mut request = CanonicalRequest::new("claude-opus-5-5");
    request.reasoning = Some(ReasoningControls {
        effort: Some(ReasoningEffort::High),
        summary: Some(verona_provider::request::ReasoningSummary::Omitted),
        budget_tokens: None,
    });
    request.preamble.tools.push(ToolDefinition::function(
        "reader",
        "read_file",
        "Read one file.",
        json!({"type":"object","properties":{"path":{"type":"string"},"limit":{"type":"integer"}}}),
    ));
    request.items.push(RequestItem::new(
        "user",
        Item::text(Role::User, "Read the file."),
    ));
    Mock::given(method("POST"))
        .respond_with(sse(fixture("redacted_thinking.sse"), "first"))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    let lowered = client.lower(&request).unwrap();
    let response = accumulate(collect(&client, lowered, api_key()).await);
    let Some(ContentBlock::ToolCall(call)) = response.blocks.last() else {
        panic!("expected tool call");
    };
    let result = ToolResultBlock::new(call.id.clone(), vec![ContentBlock::text("file contents")]);
    request.items.push(RequestItem::new(
        "response",
        Item::assistant(response.blocks),
    ));
    request
        .items
        .push(RequestItem::new("result", Item::user(vec![result.into()])));
    Mock::given(method("POST"))
        .and(body_string_contains("tool_result"))
        .respond_with(sse(fixture("text.sse"), "second"))
        .expect(1)
        .mount(&server)
        .await;
    let lowered = client.lower(&request).unwrap();
    assert!(accumulate(collect(&client, lowered, api_key()).await).is_complete());
    let received = server.received_requests().await.unwrap();
    let sent: Value = received[1].body_json().unwrap();
    assert_eq!(
        sent["thinking"],
        json!({"type":"adaptive","display":"omitted"})
    );
    assert_eq!(sent["output_config"]["effort"], "high");
    let blocks = &sent["messages"][1]["content"];
    assert_eq!(
        blocks[0],
        json!({"type":"thinking","thinking":"","signature":"EuYBCkQYAiJAgCs1le6"})
    );
    assert_eq!(
        blocks[1],
        json!({"type":"redacted_thinking","data":"EmwKAhgBEgy3va3pzix"})
    );
    assert_eq!(blocks[2]["type"], "tool_use");
    assert_eq!(
        sent["messages"][2]["content"][0]["tool_use_id"],
        blocks[2]["id"]
    );
}

/// Sends one small request to the live API. Ignored by default; when run with
/// `--ignored`, it skips itself unless an Anthropic key resolves (usually
/// from `ANTHROPIC_API_KEY`). `VERONA_SMOKE_MODEL` picks the model and
/// `ANTHROPIC_BASE_URL` the endpoint.
#[tokio::test]
#[ignore = "calls the live Claude API; set ANTHROPIC_API_KEY and run with --ignored"]
async fn live_smoke_test() {
    let resolver = CredentialResolver::new(CredentialsConfig::default());
    let Ok(credentials) = resolve_credentials(&resolver) else {
        eprintln!("skipped: no Anthropic API key resolves (set ANTHROPIC_API_KEY)");
        return;
    };
    let mut client = AnthropicClient::new().expect("client builds");
    if let Ok(base_url) = std::env::var("ANTHROPIC_BASE_URL") {
        client = client
            .with_base_url(&base_url)
            .expect("ANTHROPIC_BASE_URL is a valid base URL");
    }
    let model =
        std::env::var("VERONA_SMOKE_MODEL").unwrap_or_else(|_| "claude-opus-5-5".to_owned());

    let mut request = CanonicalRequest::new(model);
    request.output.max_output_tokens = Some(BilledTokens::new(1024));
    request.reasoning = Some(ReasoningControls {
        effort: Some(ReasoningEffort::Low),
        ..ReasoningControls::default()
    });
    request.items.push(RequestItem::new(
        "entry-1",
        Item::text(Role::User, "Reply with the single word: pong"),
    ));
    let lowered = client.lower(&request).expect("request lowers");

    let events = tokio::time::timeout(
        Duration::from_secs(120),
        client
            .stream(lowered, credentials, CancellationToken::new())
            .collect::<Vec<_>>(),
    )
    .await
    .expect("the live request finished in time");
    let response = accumulate(events);
    assert!(response.is_complete(), "{response:?}");
    assert!(response.response_id.is_some());
    assert!(
        response
            .usage
            .input_tokens
            .is_some_and(|tokens| tokens > BilledTokens::ZERO)
    );
    assert!(
        response
            .usage
            .output_tokens
            .is_some_and(|tokens| tokens > BilledTokens::ZERO)
    );
    eprintln!(
        "live smoke test: stop {:?}, usage {:?}, blocks {:?}",
        response.stop, response.usage, response.blocks
    );
}

#[tokio::test]
async fn zero_remaining_request_quota_stops_a_second_messages_post() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            sse(fixture("tool_use.sse"), "quota-example")
                .insert_header("anthropic-ratelimit-requests-remaining", "0"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let limits = RateLimits::new(Limits::default(), Duration::ZERO);
    let client = client_with_limits(&server, limits.clone());
    let first = collect(&client, hello(&client), Credentials::None).await;
    assert!(first.iter().all(Result::is_ok));
    let key = RateLimitKey::new(
        QuotaScope::new("anthropic"),
        client.messages_url(),
        &Credentials::None,
    );
    assert!(matches!(
        limits
            .acquire(key, TokenBudget::for_body(b"", Some(0)))
            .await,
        Err(RateLimitError::WaitExpired(_))
    ));
    let second = collect(&client, hello(&client), Credentials::None).await;
    assert!(matches!(
        second.as_slice(),
        [Err(ProviderError::Admission(RateLimitError::WaitExpired(
            _
        )))]
    ));
}

#[tokio::test]
async fn invalid_count_responses_do_not_become_zero_or_offline_counts() {
    use verona_tokens::estimator::{CountMessage, CountRequest, TokenEstimator};

    let request = CountRequest {
        model: "claude-opus-4-7".into(),
        system: None,
        messages: vec![CountMessage {
            role: "user".into(),
            text: "hello".into(),
        }],
        tools: vec![],
    };
    for (response, expected) in [
        (
            ResponseTemplate::new(200).set_body_json(json!({"ignored": 0})),
            "decoding the response: missing field `input_tokens` at line 1 column 13",
        ),
        (
            ResponseTemplate::new(200).set_body_string(" ".repeat(65537)),
            "the response exceeds 64 KiB",
        ),
        (
            api_error(401, "authentication_error", "invalid", "req_count"),
            "sending the request: authentication failed: invalid (HTTP 401)",
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(path("/v1/messages/count_tokens"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let client = client_for(&server);
        let estimator = client.token_estimator(&"claude-opus-4-7".into(), &Credentials::None);
        let error = estimator.count_request(&request).await.unwrap_err();
        // The chain shows each cause once.
        assert_eq!(
            ErrorChain::new(&error).to_string(),
            format!("token count failed: {expected}")
        );
    }
}

#[tokio::test]
async fn text_request_counts_share_the_endpoint_and_keep_a_reported_zero() {
    use verona_tokens::estimator::{
        CountMessage, CountRequest, Precision, TokenEstimate, TokenEstimator,
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .and(header("anthropic-version", API_VERSION))
        .and(wiremock::matchers::body_json(json!({
            "model":"claude-opus-4-7","system":"Be brief",
            "messages":[{"role":"user","content":"hello"}],"tools":[{"name":"label"}]
        })))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("anthropic-ratelimit-requests-remaining", "0")
                .set_body_json(json!({"input_tokens":0})),
        )
        .expect(1)
        .mount(&server)
        .await;
    // Counting reserves a request even when no token credit remains.
    let limits = RateLimits::new(
        Limits {
            tokens: Some(std::num::NonZeroU32::MIN),
            ..Limits::default()
        },
        Duration::ZERO,
    );
    let client = client_with_limits(&server, limits.clone());
    let key = RateLimitKey::new(
        QuotaScope::new("anthropic/count_tokens"),
        client.messages_url(),
        &Credentials::None,
    );
    drop(
        limits
            .acquire(
                key.clone(),
                TokenBudget {
                    input: 1,
                    output: 0,
                },
            )
            .await
            .unwrap(),
    );
    let estimator = client.token_estimator(&"claude-opus-4-7".into(), &Credentials::None);
    let mut request = CountRequest {
        model: "claude-opus-4-7".into(),
        system: Some("Be brief".into()),
        messages: vec![CountMessage {
            role: "user".into(),
            text: "hello".into(),
        }],
        tools: vec![r#"{"name":"label"}"#.into()],
    };
    assert_eq!(
        estimator.count_request(&request).await.unwrap(),
        Some(TokenEstimate::new(0, Precision::Exact))
    );
    assert!(matches!(
        limits
            .acquire(key, TokenBudget::for_body(b"", Some(0)))
            .await,
        Err(RateLimitError::WaitExpired(_))
    ));
    let received = server.received_requests().await.unwrap();
    assert!(!received[0].headers.contains_key("anthropic-beta"));
    request.tools[0] = "invalid JSON".into();
    assert!(estimator.count_request(&request).await.is_err());
}

#[tokio::test]
async fn a_redirect_never_receives_the_key_or_the_conversation() {
    let mut request = CanonicalRequest::new("claude-opus-5-5");
    request.items.push(RequestItem::new(
        "entry-1",
        Item::text(Role::User, "Hello."),
    ));
    let build = |base: &str| client_at(base, RateLimits::shared());
    verona_testkit::redirect::refused_by_adapter(build, &request, &api_key()).await;
}

#[tokio::test]
async fn a_redirect_never_receives_the_key_or_the_text_of_a_token_count() {
    use verona_tokens::estimator::{CountMessage, CountRequest, TokenEstimator};

    let request = CountRequest {
        model: "claude-opus-5-5".into(),
        system: None,
        messages: vec![CountMessage {
            role: "user".into(),
            text: "Hello.".into(),
        }],
        tools: Vec::new(),
    };
    let key = api_key();
    let errors = verona_testkit::redirect::refused(async |base: String| {
        let client = client_at(&base, RateLimits::shared());
        let estimator = client.token_estimator(&request.model, &key);
        estimator.count_request(&request).await
    })
    .await;
    for (status, error) in errors {
        let error = ErrorChain::new(&error).to_string();
        assert!(error.contains(status.as_str()), "{error}");
    }
}
