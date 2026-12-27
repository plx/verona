//! Exercise the Responses adapter through its public transport API (#196).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the opt-in live test reads its key and model from the environment, and the cancellation test awaits its task"
)]

use std::time::Duration;

use futures::StreamExt;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use verona_content::block::{ContentBlock, ToolResultBlock};
use verona_content::item::{Item, Role};
use verona_provider::adapter::{Credentials, LoweredRequest, ProviderAdapter, WireDialect};
use verona_provider::error::ProviderError;
use verona_provider::event::{DecodedResponse, ResponseAccumulator, StopReason};
use verona_provider::http::{HttpClient, HttpConfig, ProxyConfig};
use verona_provider::request::{
    CanonicalRequest, ReasoningControls, ReasoningSummary, RequestItem, ToolDefinition,
};
use verona_provider_openai::client::{ClientError, OpenAiClient};
use verona_types::error::ErrorChain;
use verona_types::secret::Secret;
use verona_types::{BilledTokens, ReasoningEffort};
use wiremock::matchers::{body_bytes, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const KEY: &str = "local-fixture-key";
const FIRST: &str = include_str!("fixtures/stream/interleaved.sse");

fn question(model: &str) -> CanonicalRequest {
    let mut req = CanonicalRequest::new(model);
    req.items.push(RequestItem::new(
        "user",
        Item::text(Role::User, "Read the fixture."),
    ));
    req
}

fn local_client(server: &MockServer) -> OpenAiClient {
    let http = HttpClient::new(HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..HttpConfig::default()
    })
    .expect("create loopback HTTP client");
    OpenAiClient::with_http(http)
        .expect("build Responses client")
        .with_base_url(&format!("{}/proxy/v1/", server.uri()))
        .expect("use mock API root")
        .with_organization("org-fixture")
        .expect("use fixture organization")
        .with_project("proj-fixture")
        .expect("use fixture project")
}

fn api_key() -> Credentials {
    Credentials::ApiKey(Secret::new(KEY))
}

#[test]
fn debug_output_summarizes_the_catalog() {
    let catalog = verona_catalog::snapshot::bundled().expect("bundled catalog");
    let client = OpenAiClient::new()
        .expect("build Responses client")
        .with_organization("org-fixture")
        .expect("use fixture organization")
        .with_project("proj-fixture")
        .expect("use fixture project");
    let debug = format!("{client:?}");
    for shown in [
        format!("catalog_models: {}", catalog.len()),
        format!("catalog_snapshot_date: {:?}", catalog.snapshot_date()),
        "api.openai.com".to_owned(),
    ] {
        assert!(debug.contains(&shown), "no {shown} in {debug}");
    }
    for model in catalog.models() {
        assert!(!debug.contains(model.id.as_str()), "{} is listed", model.id);
    }
    for account in ["org-fixture", "proj-fixture"] {
        assert!(!debug.contains(account), "{account} in {debug}");
    }
}

async fn collect(
    client: &OpenAiClient,
    req: LoweredRequest,
    auth: Credentials,
) -> Result<DecodedResponse, ProviderError> {
    let mut stream = client.stream(req, auth, CancellationToken::new());
    let mut response = ResponseAccumulator::new();
    while let Some(event) = stream.next().await {
        response
            .apply(&event?)
            .expect("events follow the provider contract");
    }
    Ok(response.finish())
}

async fn mount_stream(server: &MockServer, req: &LoweredRequest, body: &str) {
    Mock::given(method("POST"))
        .and(path("/proxy/v1/responses"))
        .and(header("authorization", "Bearer local-fixture-key"))
        .and(header("openai-organization", "org-fixture"))
        .and(header("openai-project", "proj-fixture"))
        .and(header("accept", "text/event-stream"))
        .and(header("content-type", "application/json"))
        .and(body_bytes(req.body.to_vec()))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-request-id", "req-tool-loop")
                .set_body_raw(format!("{}\n\n", body.trim_end()), "text/event-stream"),
        )
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn streamed_tool_call_returns_its_result_in_the_next_frozen_request() {
    let server = MockServer::start().await;
    let client = local_client(&server);
    let mut req = question("gpt-6.2-astra");
    req.reasoning = Some(ReasoningControls {
        effort: Some(ReasoningEffort::High),
        summary: Some(ReasoningSummary::Auto),
        ..Default::default()
    });
    req.preamble.tools.push(ToolDefinition::function(
        "schema",
        "read",
        "Read the fixture",
        json!({
            "type":"object","properties":{"path":{"type":"string"}},"required":["path"]
        }),
    ));
    let first = client.lower(&req).unwrap();
    let first_wire: Value = serde_json::from_slice(&first.body).unwrap();
    assert_eq!(
        first_wire["reasoning"],
        json!({"effort":"high", "summary":"auto"})
    );
    assert_eq!(
        first_wire["include"],
        json!(["reasoning.encrypted_content"])
    );
    let expected_item = json!({
        "type":"reasoning","id":"rs_fixture", "status":"completed",
        "summary":[{"type":"summary_text","text":"Checked the inputs."},{"type":"summary_text","text":"Ready."}],
        "encrypted_content":"encrypted-fixture", "provider_extension":{"revision":7}
    });
    // Add a future wire field to both final snapshots in the scripted stream.
    let stream = FIRST.replace(
        r#""encrypted_content":"encrypted-fixture""#,
        r#""encrypted_content":"encrypted-fixture","provider_extension":{"revision":7}"#,
    );
    mount_stream(&server, &first, &stream).await;
    let response = collect(&client, first, api_key()).await.unwrap();
    assert_eq!(response.stop, Some(StopReason::ToolUse));
    assert_eq!(
        response.usage.cache_read_tokens,
        Some(BilledTokens::new(30))
    );
    assert_eq!(response.usage.reasoning_tokens, Some(BilledTokens::new(7)));
    // Exercise the same serialization boundary used by persisted history.
    let stored = serde_json::to_vec(&Item::assistant(response.blocks)).unwrap();
    let reply: Item = serde_json::from_slice(&stored).unwrap();
    let call = reply.tool_calls().next().unwrap();
    assert_eq!(call.name.as_str(), "read");
    assert_eq!(call.arguments, json!({"path":"README.md"}));
    let result = ToolResultBlock::new(
        call.id.clone(),
        vec![ContentBlock::text("fixture contents")],
    );
    req.items.push(RequestItem::new("assistant", reply));
    req.items.push(RequestItem::new(
        "tool",
        Item::user(vec![ContentBlock::ToolResult(result)]),
    ));

    let second = client.lower(&req).unwrap();
    let wire: Value = serde_json::from_slice(&second.body).unwrap();
    let reasoning: Vec<_> = wire["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "reasoning")
        .collect();
    assert_eq!(reasoning, [&expected_item]);
    let output = wire["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .unwrap();
    assert_eq!(output["call_id"], "call_fixture");
    assert_eq!(output["output"][0]["text"], "fixture contents");
    let terminal = json!({
        "type":"response.completed", "sequence_number":1, "response":{
            "id":"resp_final", "object":"response", "status":"completed","model":"fixture-model",
            "output":[{"type":"message","id":"msg_final","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":"Read it.","annotations":[]}]}],
            "usage":{"input_tokens":9,"output_tokens":3,"total_tokens":12}
        }
    });
    let created = json!({"type":"response.created","sequence_number":0,"response":{
        "id":"resp_final","object":"response","status":"in_progress","model":"fixture-model","output":[]
    }});
    mount_stream(
        &server,
        &second,
        &format!("data: {created}\n\ndata: {terminal}"),
    )
    .await;
    let final_reply = collect(&client, second, Credentials::BearerToken(Secret::new(KEY)))
        .await
        .unwrap();
    assert_eq!(final_reply.stop, Some(StopReason::EndTurn));
    assert_eq!(final_reply.blocks, [ContentBlock::text("Read it.")]);
    assert_eq!(final_reply.usage.input_tokens, Some(BilledTokens::new(9)));
}

#[test]
fn speaks_responses_and_reads_request_settings_under_its_own_id() {
    let client = OpenAiClient::new().unwrap();
    let dialect = client.dialect(&"gpt-5.4".into());
    assert_eq!(dialect, WireDialect::Responses);
    assert_eq!(
        dialect.extras_key(&client.info().id),
        *verona_types::OPENAI_NAMESPACE
    );
}

#[test]
fn endpoint_headers_and_frozen_request_validation() {
    let client = OpenAiClient::new().unwrap();
    let root = verona_types::HttpEndpoint::<verona_types::endpoint::ApiRoot>::new(
        "http://proxy.example.test/base/v1",
    )
    .unwrap();
    let proxy = client.clone().with_base_url(root).unwrap();
    let request = proxy.lower(&question("fixture-model")).unwrap();
    assert_eq!(
        proxy
            .build_request(&request, &Credentials::None)
            .unwrap()
            .url()
            .as_str(),
        "http://proxy.example.test/base/v1/responses"
    );
    for base in [
        "http:///x",
        "relative",
        "file:///var",
        "https://account@example.test/v1",
        "https://example.test/v1?q=1",
        "https://example.test/#fragment",
    ] {
        assert!(client.clone().with_base_url(base).is_err());
    }
    assert!(client.clone().with_project("a\nb").is_err());
    assert!(client.clone().with_organization("  ").is_err());
    let mut req = client.lower(&question("fixture-model")).unwrap();
    req.headers.push(("OpenAI-Beta".into(), "fixture".into()));
    let ready = client.build_request(&req, &api_key()).unwrap();
    assert_eq!(ready.url().as_str(), "https://api.openai.com/v1/responses");
    assert_eq!(ready.headers()["openai-beta"], "fixture");
    assert!(ready.headers()["authorization"].is_sensitive());
    assert!(!format!("{ready:?}").contains(KEY));
    let anonymous = client.build_request(&req, &Credentials::None).unwrap();
    assert!(!anonymous.headers().contains_key("authorization"));
    for value in ["", "bad\nkey"] {
        let error = client
            .build_request(&req, &Credentials::ApiKey(Secret::new(value)))
            .unwrap_err();
        assert!(matches!(error, ProviderError::InvalidRequest(_)));
    }
    req.headers.push(("Authorization".into(), "forged".into()));
    assert!(client.build_request(&req, &api_key()).is_err());
    req.headers.clear();
    req.adapter.version.push('2');
    assert!(client.build_request(&req, &api_key()).is_err());
}

#[tokio::test]
async fn unsuccessful_statuses_keep_their_category_request_id_and_backoff() {
    for (status, code, category, retryable) in [
        (401, "invalid_api_key", "auth", false),
        (403, "permission_denied", "auth", false),
        (400, "context_length_exceeded", "context", false),
        (400, "invalid_value", "invalid", false),
        (404, "model_not_found", "invalid", false),
        (429, "insufficient_quota", "invalid", false),
        (429, "billing_hard_limit_reached", "invalid", false),
        (429, "rate_limit_exceeded", "limit", true),
        (503, "server_overloaded", "overloaded", true),
        (408, "request_timeout", "network", true),
        (409, "conflict", "server", true),
        (500, "server_error", "server", true),
        (502, "", "server", true),
    ] {
        let server = MockServer::start().await;
        let template = ResponseTemplate::new(status)
            .insert_header("x-request-id", "req-errors")
            .insert_header("retry-after", "7");
        let template = if code.is_empty() {
            template.set_body_raw("bad upstream", "text/plain")
        } else {
            let message = if category == "auth" {
                KEY
            } else {
                "fixture error"
            };
            template.set_body_json(json!({"error":{"code":code,"message":message}}))
        };
        Mock::given(method("POST"))
            .respond_with(template)
            .expect(1)
            .mount(&server)
            .await;
        let client = local_client(&server);
        let req = client.lower(&question("fixture-model")).unwrap();
        let err = collect(&client, req, api_key()).await.unwrap_err();
        let kind = match &err {
            ProviderError::Auth(_) => "auth",
            ProviderError::ContextTooLong(_) => "context",
            ProviderError::InvalidRequest(_) => "invalid",
            ProviderError::RateLimited { .. } => "limit",
            ProviderError::Overloaded { .. } => "overloaded",
            ProviderError::Network { .. } => "network",
            ProviderError::Server { .. } => "server",
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(kind, category, "{status} {code}");
        assert_eq!(err.is_retryable(), retryable);
        assert!(!format!("{err:?}").contains(KEY));
        assert_eq!(
            err.retry_after(),
            matches!(kind, "limit" | "overloaded").then_some(Duration::from_secs(7))
        );
        let detail = err.detail().unwrap();
        assert_eq!(detail.status, Some(status));
        assert_eq!(detail.request_id, Some("req-errors".into()));
        assert_eq!(detail.code.as_deref(), (!code.is_empty()).then_some(code));
    }
}

#[tokio::test]
async fn failure_in_a_successful_http_stream_carries_the_transport_request_id() {
    let server = MockServer::start().await;
    let client = local_client(&server);
    let req = client.lower(&question("fixture-model")).unwrap();
    let body = json!({"type":"error", "sequence_number":0, "code":"insufficient_quota", "message":"fixture budget exhausted"});
    mount_stream(&server, &req, &format!("data: {body}")).await;
    let error = collect(&client, req, api_key()).await.unwrap_err();
    assert!(matches!(error, ProviderError::InvalidRequest(_)));
    let detail = error.detail().unwrap();
    assert_eq!(detail.code.as_deref(), Some("insufficient_quota"));
    assert_eq!(detail.request_id, Some("req-tool-loop".into()));
}

#[tokio::test]
async fn cancellation_before_send_and_while_waiting_for_headers() {
    let server = MockServer::start().await;
    let client = local_client(&server);
    let req = client.lower(&question("fixture-model")).unwrap();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        client
            .stream(req.clone(), api_key(), cancelled)
            .next()
            .await,
        Some(Err(ProviderError::Cancelled))
    ));
    assert!(server.received_requests().await.unwrap().is_empty());

    let mock = Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .expect(1)
        .mount_as_scoped(&server)
        .await;
    let token = CancellationToken::new();
    let mut stream = client.stream(req, api_key(), token.clone());
    let task = tokio::spawn(async move {
        let event = stream.next().await;
        assert!(stream.next().await.is_none());
        event
    });
    tokio::time::timeout(Duration::from_secs(5), mock.wait_until_satisfied())
        .await
        .unwrap();
    token.cancel();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap(),
        Some(Err(ProviderError::Cancelled))
    ));
}

#[tokio::test]
#[ignore = "explicit live smoke requires OPENAI_API_KEY and VERONA_OPENAI_TEST_MODEL"]
async fn live_responses_smoke() {
    let (Ok(key), Ok(model)) = (
        std::env::var("OPENAI_API_KEY"),
        std::env::var("VERONA_OPENAI_TEST_MODEL"),
    ) else {
        return;
    };
    let client = OpenAiClient::new().unwrap();
    let mut req = CanonicalRequest::new(model);
    req.items.push(RequestItem::new(
        "prompt",
        Item::text(Role::User, "Reply with one word."),
    ));
    let response = collect(
        &client,
        client.lower(&req).unwrap(),
        Credentials::ApiKey(Secret::new(key)),
    )
    .await
    .unwrap();
    assert!(response.is_complete());
    assert!(
        response
            .blocks
            .iter()
            .any(|block| matches!(block, ContentBlock::Text(_)))
    );
}

#[tokio::test]
async fn a_rate_limited_responses_post_delays_the_next_session_locally() {
    use verona_provider::ratelimit::{Limits, RateLimitError, RateLimits};
    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(429)
        .insert_header("retry-after","10")
        .set_body_json(json!({"error":{"type":"rate_limit_exceeded","message":"try later","code":"rate_limit_exceeded"}})))
        .expect(1).mount(&server).await;
    let limits = RateLimits::new(Limits::default(), Duration::ZERO);
    for first in [true, false] {
        let http = HttpClient::new(HttpConfig {
            proxy: ProxyConfig::Disabled,
            ..HttpConfig::default()
        })
        .unwrap()
        .with_rate_limits(limits.clone());
        let client = OpenAiClient::with_http(http)
            .unwrap()
            .with_base_url(&server.uri())
            .unwrap();
        let req = client.lower(&question("fixture")).unwrap();
        let result = client
            .stream(req, Credentials::None, CancellationToken::new())
            .next()
            .await
            .unwrap();
        if first {
            assert!(matches!(result, Err(ProviderError::RateLimited { .. })));
        } else {
            assert!(matches!(
                result,
                Err(ProviderError::Admission(RateLimitError::WaitExpired(_)))
            ));
        }
    }
}

#[test]
fn registration_fingerprint_covers_session_account_and_deployment() {
    use verona_provider::adapter::registration_fingerprint;

    let base = OpenAiClient::new().unwrap();
    let key = Credentials::ApiKey(Secret::new(KEY));
    let fingerprint = |client: &OpenAiClient| {
        registration_fingerprint(b"one", client, &key).expect("stable native transport")
    };
    let expected = fingerprint(&base);
    assert_eq!(expected, fingerprint(&OpenAiClient::new().unwrap()));
    for client in [
        OpenAiClient::new()
            .unwrap()
            .with_organization("example")
            .unwrap(),
        OpenAiClient::new()
            .unwrap()
            .with_project("example")
            .unwrap(),
        OpenAiClient::new()
            .unwrap()
            .with_base_url("http://example.test/v1")
            .unwrap(),
    ] {
        assert_ne!(expected, fingerprint(&client));
    }
    assert_ne!(
        Some(&expected),
        registration_fingerprint(b"two", &base, &key).as_ref()
    );
    assert_ne!(
        Some(&expected),
        registration_fingerprint(b"one", &base, &Credentials::BearerToken(Secret::new(KEY)))
            .as_ref()
    );
}

#[tokio::test]
async fn a_redirect_never_receives_the_key_or_the_conversation() {
    let build = |base: &str| {
        let http = HttpClient::new(HttpConfig {
            proxy: ProxyConfig::Disabled,
            ..HttpConfig::default()
        })
        .expect("create loopback HTTP client");
        OpenAiClient::with_http(http)
            .expect("build Responses client")
            .with_base_url(base)
            .expect("use mock API root")
    };
    verona_testkit::redirect::refused_by_adapter(build, &question("gpt-5"), &api_key()).await;
}

#[test]
fn no_text_of_a_client_shows_the_password_of_its_proxy() {
    let build = |address: &str| -> Result<OpenAiClient, ClientError> {
        OpenAiClient::with_http(HttpClient::new(HttpConfig {
            proxy: ProxyConfig::Url(address.into()),
            ..HttpConfig::default()
        })?)
    };
    let client = build("http://user:fixture-password@127.0.0.1:1").expect("a client");
    assert!(!format!("{client:?}").contains("fixture-password"));
    // The number of a case stands for the address, which no failure shows.
    for (case, address) in [
        "user:fixture-password@127.0.0.1:99999",
        "user:fixture-password/@127.0.0.1:1",
        "http://user:1/fixture-password@127.0.0.1:1",
        "http://fixture-password/@127.0.0.1:1",
        "socks9://user:fixture-password@127.0.0.1:1",
    ]
    .into_iter()
    .enumerate()
    {
        let Err(error) = build(address) else {
            panic!("case {case} gives a client");
        };
        let shown = format!("{} {error:?}", ErrorChain::new(&error));
        assert!(!shown.contains("fixture"), "case {case} shows a part of it");
        assert!(shown.contains("cannot read the proxy address"));
    }
}
