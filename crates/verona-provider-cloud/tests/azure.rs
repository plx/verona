//! Azure Responses v1 replay through the public adapter and SDK chain (#224, #789).

#![cfg(test)]

use std::{
    ffi::OsStr,
    fmt::Write as _,
    io,
    process::{ExitStatus, Output},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use azure_identity::{DeveloperToolsCredential, DeveloperToolsCredentialOptions, Executor};
use futures::{FutureExt, StreamExt};
use proptest::prelude::*;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use verona_content::{
    block::{ContentBlock, DocumentBlock, ImageBlock, MediaSource},
    item::{Item, Role},
};
use verona_provider::{
    adapter::{Change, Credentials, LoweredRequest, ProviderAdapter, WireDialect},
    error::ProviderError,
    event::{DecodedResponse, ResponseAccumulator, StopReason},
    http::{HttpClient, HttpConfig, ProxyConfig},
    request::{CanonicalRequest, Provenance, RequestItem},
};
use verona_provider_cloud::azure::{Azure, AzureError, DeploymentName, ResourceOrigin};
use verona_types::secret::Secret;
use verona_types::{BilledTokens, MediaType, ModelId};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_bytes, header, method, path},
};

const KEY: &str = "fixture-api-key";
const TOKEN: &str = "fixture-access-token";
const DEPLOYMENT: &str = "team-chat";

fn question() -> CanonicalRequest {
    let mut request = CanonicalRequest::new(DEPLOYMENT);
    request.items.push(RequestItem::new(
        "user",
        Item::text(Role::User, "What is six times seven?"),
    ));
    request
}

fn api_key() -> Credentials {
    Credentials::ApiKey(Secret::new(KEY))
}

fn origin(origin: &str) -> ResourceOrigin {
    ResourceOrigin::new(origin).expect("resource origin")
}

fn deployment(name: &str) -> DeploymentName {
    DeploymentName::new(name).expect("deployment name")
}

fn azure(resource: &str, name: &str) -> Azure {
    Azure::new(origin(resource), deployment(name)).expect("Azure")
}

fn local(server: &MockServer, name: &str) -> Azure {
    let http = HttpClient::new(HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..HttpConfig::default()
    })
    .expect("HTTP pool");
    Azure::with_http(origin(&server.uri()), deployment(name), http)
        .expect("loopback deployment")
        .with_reasoning(true)
}

fn exchange() -> Value {
    serde_json::from_str(include_str!("azure/exchange.json")).expect("synthetic exchange")
}

fn sse(events: &[Value]) -> ResponseTemplate {
    let mut body = String::new();
    for event in events {
        writeln!(body, "data: {event}\n").expect("write to String");
    }
    ResponseTemplate::new(200)
        .insert_header("apim-request-id", "req-azure")
        .set_body_raw(body, "text/event-stream")
}

async fn collect(
    client: &Azure,
    request: LoweredRequest,
    credentials: Credentials,
) -> Result<DecodedResponse, ProviderError> {
    let mut events = client.stream(request, credentials, CancellationToken::new());
    let mut response = ResponseAccumulator::new();
    while let Some(event) = events.next().await {
        response.apply(&event?).expect("Responses event sequence");
    }
    Ok(response.finish())
}

#[derive(Debug, Clone, Copy)]
enum Outcome {
    Valid,
    Expired,
    Unavailable,
    Pending,
}

// Substitute only the command runner. The genuine developer chain selects
// its credential, supplies the scope and decodes the synthetic CLI response.
#[derive(Debug)]
struct Fixture {
    calls: AtomicUsize,
    outcome: Outcome,
}

#[async_trait::async_trait]
impl Executor for Fixture {
    async fn run(&self, _: &OsStr, args: &[&OsStr]) -> io::Result<Output> {
        let index = self.calls.fetch_add(1, Ordering::SeqCst);
        if index == 0 {
            let command = args.last().expect("SDK command").to_string_lossy();
            assert!(command.contains("az account get-access-token"));
            assert!(command.contains("--scope https://ai.azure.com/.default"));
        }
        let expires = match self.outcome {
            Outcome::Pending => return std::future::pending().await,
            Outcome::Unavailable => return Err(io::Error::other(TOKEN)),
            Outcome::Expired => 1,
            Outcome::Valid => 4_102_444_800_i64,
        };
        Ok(Output {
            status: ExitStatus::default(),
            stdout: json!({"accessToken":TOKEN,"expires_on":expires,"tokenType":"Bearer"})
                .to_string()
                .into_bytes(),
            stderr: vec![],
        })
    }
}

fn entra(client: Azure, outcome: Outcome) -> (Azure, Arc<Fixture>) {
    let runner = Arc::new(Fixture {
        calls: AtomicUsize::new(0),
        outcome,
    });
    let credential = DeveloperToolsCredential::new(Some(DeveloperToolsCredentialOptions {
        executor: Some(Arc::<Fixture>::clone(&runner)),
    }))
    .expect("SDK developer chain");
    (client.with_credential(credential), runner)
}

#[tokio::test]
async fn replay_exact_prepared_bytes_through_key_and_sdk_authentication() {
    for with_identity in [false, true] {
        let server = MockServer::start().await;
        let base = local(&server, DEPLOYMENT);
        let (identity, runner) = entra(base.clone(), Outcome::Valid);
        let (client, credentials, secret) = if with_identity {
            (identity, Credentials::None, TOKEN)
        } else {
            (base, api_key(), KEY)
        };
        let fixture = exchange();
        let request = question();
        let prepared = client.lower(&request).expect("lower");
        assert_eq!(prepared.unaccounted_sources(&request).len(), 0);
        assert_eq!(prepared.model.as_str(), DEPLOYMENT);
        assert_eq!(prepared.headers.len(), 0);
        assert_eq!(client.deployment_scope().is_none(), with_identity);
        assert_eq!(runner.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            serde_json::from_slice::<Value>(&prepared.body).expect("wire body"),
            fixture["request"]
        );
        assert!(!format!("{client:?}{prepared:?}").contains(secret));
        Mock::given(method("POST"))
            .and(path("/openai/v1/responses"))
            .and(header("authorization", format!("Bearer {secret}")))
            .and(header("accept", "text/event-stream"))
            .and(body_bytes(prepared.body.to_vec()))
            .respond_with(sse(fixture["events"].as_array().expect("SSE events")))
            .expect(1)
            .mount(&server)
            .await;

        let response = collect(&client, prepared, credentials)
            .await
            .expect("replay");
        assert_eq!(
            runner.calls.load(Ordering::SeqCst),
            usize::from(with_identity)
        );
        assert!(response.is_complete());
        assert_eq!(response.model, Some("gpt-fixture-snapshot".into()));
        assert_eq!(response.stop, Some(StopReason::EndTurn));
        assert_eq!(response.blocks.last(), Some(&ContentBlock::text("42")));
        // Responses includes the four cached tokens in its input total.
        assert_eq!(response.usage.input_tokens, Some(BilledTokens::new(8)));
        assert_eq!(response.usage.output_tokens, Some(BilledTokens::new(5)));
        assert_eq!(response.usage.cache_read_tokens, Some(BilledTokens::new(4)));
        assert_eq!(response.usage.reasoning_tokens, Some(BilledTokens::new(3)));
        let sent = server.received_requests().await.expect("request log");
        assert!(sent[0].url.query().is_none());
        assert!(!sent[0].headers.contains_key("api-key"));
        check_replay(&server, &client, response);
    }
}

fn check_replay(server: &MockServer, client: &Azure, response: DecodedResponse) {
    let archived = serde_json::to_vec(&Item::assistant(response.blocks)).expect("archive");
    let mut next = question();
    next.items.push(RequestItem::new(
        "reply",
        serde_json::from_slice(&archived).expect("reopen"),
    ));
    next.items
        .push(RequestItem::new("next", Item::text(Role::User, "Explain.")));
    let original = client.lower(&next).expect("original");
    let wire: Value = serde_json::from_slice(&original.body).expect("request");
    assert_eq!(
        wire["input"][1],
        exchange()["events"][1]["response"]["output"][0]
    );
    assert_eq!(
        wire["input"][2]["content"],
        json!([{"type":"output_text","text":"42"}])
    );
    assert_eq!(original.adapter.version, "1-responses-3");
    let omitted = |prepared: LoweredRequest| {
        assert!(
            prepared
                .transformations
                .iter()
                .any(|t| t.change == Change::OmittedBound)
        );
        let body = std::str::from_utf8(&prepared.body).expect("JSON");
        assert!(!body.contains("synthetic-reasoning"));
        assert!(body.contains("42"));
    };
    next.items[1].provenance = Provenance::Copy;
    omitted(client.lower(&next).expect("other epoch"));
    next.items[1].provenance = Provenance::Original;
    let other = local(server, "next-chat");
    assert!(other.lower(&next).is_err());
    next.model = "next-chat".into();
    omitted(other.lower(&next).expect("another deployment"));
}

#[tokio::test]
async fn reject_ambiguous_credentials_and_stale_targets_before_seeking_a_token() {
    let server = MockServer::start().await;
    let base = local(&server, DEPLOYMENT);
    let request = base.lower(&question()).expect("lower");
    let (client, runner) = entra(base.clone(), Outcome::Valid);
    for (adapter, credentials) in [(&base, Credentials::None), (&client, api_key())] {
        assert!(matches!(
            collect(adapter, request.clone(), credentials).await,
            Err(ProviderError::Auth(_))
        ));
    }
    for field in 0..4 {
        let mut stale = request.clone();
        match field {
            0 => stale.adapter.id = "openai".into(),
            1 => stale.model = "unknown".into(),
            2 => stale.headers.push(("authorization".into(), TOKEN.into())),
            _ => stale.body = br#"{"model":"other","stream":true,"store":false}"#.as_slice().into(),
        }
        assert!(matches!(
            collect(&client, stale, Credentials::None).await,
            Err(ProviderError::InvalidRequest(_))
        ));
    }
    assert_eq!(runner.calls.load(Ordering::SeqCst), 0);
    assert!(server.received_requests().await.expect("log").is_empty());
}

#[tokio::test]
async fn token_failure_and_cancellation_never_contact_the_deployment() {
    let server = MockServer::start().await;
    let base = local(&server, DEPLOYMENT);
    let request = base.lower(&question()).expect("lower");
    for outcome in [Outcome::Expired, Outcome::Unavailable] {
        let (client, _) = entra(base.clone(), outcome);
        let error = collect(&client, request.clone(), Credentials::None)
            .await
            .expect_err("auth failure");
        assert!(matches!(error, ProviderError::Auth(_)));
        assert!(!format!("{error:?}").contains(TOKEN));
    }
    for before in [true, false] {
        let (client, runner) = entra(base.clone(), Outcome::Pending);
        let cancel = CancellationToken::new();
        let mut stream = client.stream(request.clone(), Credentials::None, cancel.clone());
        if !before {
            assert!(stream.next().now_or_never().is_none());
        }
        cancel.cancel();
        assert_eq!(stream.next().await, Some(Err(ProviderError::Cancelled)));
        assert_eq!(stream.next().await, None);
        assert_eq!(runner.calls.load(Ordering::SeqCst), usize::from(!before));
    }
    assert!(server.received_requests().await.expect("log").is_empty());
}

#[tokio::test]
async fn map_azure_response_headers_and_do_not_retry_or_hide_partial_output() {
    for (status, code) in [
        (400, "context_length_exceeded"),
        (400, "invalid_request_error"),
        (401, "invalid_api_key"),
        (429, "rate_limit_exceeded"),
        (200, ""),
    ] {
        let server = MockServer::start().await;
        let client = local(&server, DEPLOYMENT);
        let response = if status == 200 {
            sse(&[exchange()["events"][0].clone()])
        } else {
            let message = if status == 401 {
                KEY
            } else {
                "request rejected"
            };
            ResponseTemplate::new(status)
                .insert_header("apim-request-id", "req-azure")
                .insert_header("retry-after-ms", "250")
                .set_body_json(json!({"error":{"code":code,"message":message}}))
        };
        Mock::given(method("POST"))
            .respond_with(response)
            .expect(1)
            .mount(&server)
            .await;
        let error = collect(
            &client,
            client.lower(&question()).expect("lower"),
            api_key(),
        )
        .await
        .expect_err("incomplete response");
        assert!(!format!("{error:?}").contains(KEY));
        assert_eq!(
            error.detail().and_then(|d| d.request_id.as_ref()),
            Some(&"req-azure".into())
        );
        match status {
            400 if code == "context_length_exceeded" => {
                assert!(matches!(error, ProviderError::ContextTooLong(_)));
            }
            400 => assert!(matches!(error, ProviderError::InvalidRequest(_))),
            401 => assert!(matches!(error, ProviderError::Auth(_))),
            429 => {
                assert!(matches!(error, ProviderError::RateLimited { .. }));
                assert_eq!(error.retry_after(), Some(Duration::from_millis(250)));
            }
            _ => assert!(
                matches!(error, ProviderError::StreamInterrupted { decoded, .. } if decoded.started)
            ),
        }
    }
}

#[test]
fn azure_media_keeps_remote_urls_but_file_handles_stay_with_the_original_resource() {
    // Azure's deployment name can coincide with an OpenAI model whose
    // bundled catalog entry omits PDF input.
    let name = "gpt-5";
    let client = azure("https://first.openai.azure.com", name);
    let document = |source| {
        ContentBlock::Document(DocumentBlock {
            source,
            title: None,
            context: None,
            enable_citations: false,
        })
    };
    let image = "https://example.invalid/test.png";
    let pdf = "https://example.invalid/test.pdf";
    let mut request = CanonicalRequest::new(name);
    assert!(client.capabilities(&request.model).documents);
    request.items.push(RequestItem::new(
        "attachments",
        Item::user(vec![
            ContentBlock::Image(ImageBlock {
                source: MediaSource::Url { url: image.into() },
            }),
            document(MediaSource::Url { url: pdf.into() }),
            document(MediaSource::File {
                provider: verona_types::BindingNamespace::for_adapter(&client.info().id),
                file_id: "file-fixture".into(),
            }),
            document(MediaSource::Base64 {
                media_type: MediaType::APPLICATION_PDF,
                data: "AA==".into(),
            }),
        ]),
    ));
    let prepared = client.lower(&request).expect("lower Azure attachments");
    assert_eq!(prepared.unaccounted_sources(&request).len(), 0);
    let body: Value = serde_json::from_slice(&prepared.body).expect("wire request");
    let parts = &body["input"][0]["content"];
    assert_eq!(parts[0]["image_url"], image);
    assert_eq!(parts[1]["file_url"], pdf);
    assert_eq!(parts[2]["file_id"], "file-fixture");
    assert_eq!(parts[3]["file_data"], "data:application/pdf;base64,AA==");
    let other = azure("https://second.openai.azure.com", name);
    assert!(other.lower(&request).is_err());
}

#[test]
fn azure_speaks_responses_and_reads_request_settings_under_its_own_id() {
    let client = azure("https://first.openai.azure.com", DEPLOYMENT);
    let id = client.info().id;
    assert!(id.as_str().starts_with("azure."), "{id}");
    let dialect = client.dialect(&DEPLOYMENT.into());
    assert_eq!(dialect, WireDialect::Responses);
    let key = dialect.extras_key(&id);
    assert_eq!(key.as_str(), id.as_str());

    let mut request = question();
    request
        .extras
        .entry(key)
        .or_default()
        .insert("temperature".into(), json!(0.25));
    let prepared = client.lower(&request).expect("lower");
    let body: Value = serde_json::from_slice(&prepared.body).expect("wire request");
    assert_eq!(body["temperature"], 0.25);
}

#[test]
fn reject_invalid_targets_and_separate_resources_without_network_access() {
    let local = verona_types::HttpEndpoint::<verona_types::endpoint::TlsOrLoopback>::new(
        "http://127.0.0.2:8080",
    )
    .unwrap();
    assert_eq!(
        ResourceOrigin::new(local).unwrap().as_str(),
        "http://127.0.0.2:8080/"
    );
    let first = azure("https://first.openai.azure.com/", DEPLOYMENT);
    let second = azure("https://second.services.ai.azure.com", DEPLOYMENT);
    assert_ne!(first.info(), second.info());
    assert!(first.with_developer_identity().is_ok());
    for endpoint in [
        "https:///example.openai.azure.com",
        "http://example.openai.azure.com",
        "https://example.openai.azure.com.other.test",
        "https://other.test",
        "https://example.openai.azure.com:3443",
        "https://example.openai.azure.com/openai",
        "https://user:pass@example.openai.azure.com",
        "https://example.openai.azure.com/?key=secret",
        "https://example.openai.azure.com/#fragment",
        "https://openai.azure.com",
        "https://a.b.openai.azure.com",
        "https://a_b.openai.azure.com",
        "https://127.0.0.1",
        "http://localhost:8080",
        "http://192.0.2.1:8080",
        "example.openai.azure.com",
        "",
    ] {
        assert!(
            matches!(
                ResourceOrigin::new(endpoint),
                Err(AzureError::Endpoint(_) | AzureError::Resource)
            ),
            "{endpoint}"
        );
        assert!(endpoint.parse::<ResourceOrigin>().is_err());
    }
    for name in ["", "team chat", "a/other", "a?b", "a:b", "a@b", "tëam"] {
        assert!(
            matches!(DeploymentName::new(name), Err(AzureError::Deployment)),
            "{name}"
        );
        assert!(name.parse::<DeploymentName>().is_err());
    }
}

#[test]
fn the_adapter_id_names_the_resource_and_deployment() {
    for (resource, id) in [
        (
            "https://first.openai.azure.com",
            "azure.resource.first.openai.azure.com.team-chat",
        ),
        (
            "https://First.openai.azure.com/",
            "azure.resource.first.openai.azure.com.team-chat",
        ),
        (
            "https://second.services.ai.azure.com",
            "azure.resource.second.services.ai.azure.com.team-chat",
        ),
        ("http://127.0.0.1", "azure.loopback-127.0.0.1-80.team-chat"),
        (
            "http://127.0.0.2:8080/",
            "azure.loopback-127.0.0.2-8080.team-chat",
        ),
        ("http://[::1]:8080", "azure.loopback-ipv6-8080.team-chat"),
    ] {
        assert_eq!(
            azure(resource, DEPLOYMENT).info().id.as_str(),
            id,
            "{resource}"
        );
    }
    let origin = origin("https://first.openai.azure.com");
    assert_eq!(origin.as_str(), "https://first.openai.azure.com/");
    assert_eq!(origin.to_string(), origin.as_str());
    let name: DeploymentName = "gpt-4.1_mini".parse().expect("deployment name");
    assert_eq!(name.as_str(), "gpt-4.1_mini");
    assert_eq!(ModelId::from(name), ModelId::new("gpt-4.1_mini"));
}

proptest! {
    #[test]
    fn deployment_names_cannot_carry_other_characters(
        prefix in "[a-zA-Z0-9._-]{0,16}",
        other in any::<char>().prop_filter("outside the name alphabet", |c| {
            !c.is_ascii_alphanumeric() && !"._-".contains(*c)
        }),
        suffix in "[a-zA-Z0-9._-]{0,16}",
    ) {
        let name = format!("{prefix}{other}{suffix}");
        prop_assert!(DeploymentName::new(name).is_err());
    }

    #[test]
    fn lowering_never_rewrites_a_deployment(deployment in "[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}") {
        let client = azure("https://example.openai.azure.com", &deployment);
        let mut request=question();
        request.model=deployment.clone().into();
        let prepared=client.lower(&request).expect("lower");
        let body: Value=serde_json::from_slice(&prepared.body).expect("wire");
        prop_assert_eq!(&body["model"], &deployment);
        prop_assert_eq!(prepared.model.as_str(),deployment);
    }
}

#[tokio::test]
async fn a_redirect_never_receives_the_key_or_the_conversation() {
    let build = |base: &str| azure(base, DEPLOYMENT);
    verona_testkit::redirect::refused_by_adapter(build, &question(), &api_key()).await;
}
