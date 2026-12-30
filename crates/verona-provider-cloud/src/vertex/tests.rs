//! Offline Vertex exchanges through the normal provider boundary (#223).

use std::sync::atomic::{AtomicUsize, Ordering};

use google_cloud_auth::credentials::{CredentialsProvider, EntityTag};
use proptest::prelude::*;
use serde_json::{Value, json};
use tokio::process::Command;
use verona_content::{
    block::{ContentBlock, DocumentBlock, ImageBlock, MediaSource, ToolCallBlock, ToolResultBlock},
    item::{Item, Role},
};
use verona_provider::{
    adapter::Change,
    event::{DecodedResponse, ResponseAccumulator, StopReason},
    http::{HttpError, HttpStatusError, ProxyConfig},
    request::{Provenance, RequestItem, ToolDefinition, ToolLoad},
};
use verona_types::secret::Secret;
use verona_types::{BilledTokens, MediaType, error::ErrorChain};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

use super::*;

const CLAUDE: &str = "claude-sonnet-4-6";
const GEMINI: &str = "gemini-2.5-flash";
const PROJECT: &str = "fixture-project";
const CALL: &str = concat!(include_str!("fixtures/claude-call.sse"), "\n");
const ANSWER: &str = concat!(include_str!("fixtures/claude-answer.sse"), "\n");
const GOOGLE_CALL: &str = concat!(include_str!("fixtures/gemini-call.sse"), "\n");
const GOOGLE_ANSWER: &str = concat!(include_str!("fixtures/gemini-answer.sse"), "\n");

#[derive(Debug, Clone, Default)]
struct Rotating(Arc<AtomicUsize>);

impl CredentialsProvider for Rotating {
    fn headers(
        &self,
        _: Extensions,
    ) -> impl Future<Output = Result<CacheableResource<HeaderMap>, CredentialsError>> + Send {
        let index = self.0.fetch_add(1, Ordering::SeqCst);
        let mut data = HeaderMap::new();
        data.insert(
            AUTHORIZATION,
            format!("Bearer synthetic-{index}").parse().expect("header"),
        );
        data.insert(
            "x-goog-user-project",
            "quota-project".parse().expect("project"),
        );
        data.insert("x-unrelated", "private".parse().expect("extra"));
        std::future::ready(Ok(CacheableResource::New {
            data,
            entity_tag: EntityTag::new(),
        }))
    }

    fn try_universe_domain(
        &self,
    ) -> impl Future<Output = Result<Option<String>, CredentialsError>> + Send {
        std::future::ready(Ok(Some("googleapis.com".into())))
    }
}

fn project() -> GcpProject {
    GcpProject::new(PROJECT).expect("project ID")
}

fn location(name: &str) -> Location {
    Location::new(name).expect("location")
}

fn local(server: &MockServer, credentials: impl Into<GoogleCredentials>) -> Vertex {
    local_project(server, &project(), credentials)
}

fn local_project(
    server: &MockServer,
    project: &GcpProject,
    credentials: impl Into<GoogleCredentials>,
) -> Vertex {
    let mut vertex = Vertex::with_credentials(
        project,
        &location("us-central1"),
        credentials.into(),
        HttpConfig {
            proxy: ProxyConfig::Disabled,
            ..HttpConfig::default()
        },
    )
    .expect("test transport");
    to_loopback(&mut vertex, &server.uri());
    vertex
}

// Only this private test module can change the origin.
fn to_loopback(client: &mut Vertex, origin: &str) {
    let mut url = Url::parse(origin).expect("loopback");
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    url.set_path(client.root.path());
    client.root = url;
}

fn question(model: &str) -> CanonicalRequest {
    let mut request = CanonicalRequest::new(model);
    request.output.max_output_tokens = Some(BilledTokens::new(1024));
    request.preamble.tools.push(ToolDefinition::function(
        "declaration",
        "read",
        "Read one file",
        json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
    ));
    request.items.push(RequestItem::new(
        "question",
        Item::text(Role::User, "Read file.txt."),
    ));
    request
}

fn prepare(client: &Vertex, request: &CanonicalRequest) -> (LoweredRequest, Value) {
    let prepared = client.lower(request).expect("lower");
    assert_eq!(prepared.unaccounted_sources(request).len(), 0);
    let value: Value = serde_json::from_slice(&prepared.body).expect("wire JSON");
    for mapping in prepared.source_map.mappings() {
        assert!(
            value.pointer(&mapping.pointer).is_some(),
            "{}",
            mapping.pointer
        );
    }
    assert!(!format!("{prepared:?}").contains("synthetic-"));
    (prepared, value)
}

async fn send(client: &Vertex, request: LoweredRequest) -> Result<DecodedResponse, ProviderError> {
    let mut stream = client.stream(request, Credentials::None, CancellationToken::new());
    let mut response = ResponseAccumulator::new();
    while let Some(event) = stream.try_next().await? {
        response.apply(&event).expect("canonical events");
    }
    Ok(response.finish())
}

async fn exchange(model: &str, operation: &str, call: &str, answer: &str) {
    let server = MockServer::start().await;
    let credentials = Rotating::default();
    let client = local(&server, credentials.clone());
    let expected =
        format!("/v1/projects/fixture-project/locations/us-central1/publishers/{operation}");
    for (index, body) in [call, answer].into_iter().enumerate() {
        Mock::given(method("POST"))
            .and(path(&expected))
            .and(header("authorization", format!("Bearer synthetic-{index}")))
            .and(header("x-goog-user-project", "quota-project"))
            .and(header("accept", "text/event-stream"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
            .expect(1)
            .mount(&server)
            .await;
    }

    let mut request = question(model);
    let (first, value) = prepare(&client, &request);
    assert_eq!(credentials.0.load(Ordering::SeqCst), 0);
    assert!(value.get("model").is_none());
    if model == CLAUDE {
        assert_eq!(value["anthropic_version"], "2026-10-21");
        assert_eq!(value["stream"], true);
        assert_eq!(value["max_tokens"], 1024);
        assert_eq!(value["tools"][0]["name"], "read");
    } else {
        assert_eq!(value["generationConfig"]["maxOutputTokens"], 1024);
        assert_eq!(value["tools"][0]["functionDeclarations"][0]["name"], "read");
    }
    let reply = send(&client, first.clone()).await.expect("call response");
    assert_eq!(reply.model, Some(model.into()));
    assert_eq!(reply.stop, Some(StopReason::ToolUse));
    assert_eq!(reply.usage.input_tokens, Some(BilledTokens::new(40)));
    assert_eq!(reply.usage.output_tokens, Some(BilledTokens::new(10)));
    assert!(
        reply
            .blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolCall(c)
        if c.id.as_str()=="read-01" && c.name.as_str()=="read" && c.arguments==json!({"path":"file.txt"})))
    );

    let stored = serde_json::to_vec(&reply.blocks).expect("store call");
    request.items.push(RequestItem::new(
        "assistant",
        Item::assistant(serde_json::from_slice(&stored).expect("read back")),
    ));
    request.items.push(RequestItem::new(
        "result",
        Item::user(vec![
            ToolResultBlock::new("read-01", vec![ContentBlock::text("Hello!")]).into(),
        ]),
    ));
    let (second, value) = prepare(&client, &request);
    if model == CLAUDE {
        assert_eq!(value["messages"][2]["content"][0]["tool_use_id"], "read-01");
    } else {
        let binding = reply
            .blocks
            .iter()
            .find_map(ContentBlock::binding)
            .expect("signed Gemini thought");
        assert_eq!(binding.provider, *verona_types::GOOGLE_NAMESPACE);
        assert_eq!(second.adapter.id.as_str(), "vertex");
        assert_eq!(
            value["contents"][1]["parts"][0]["thoughtSignature"],
            "c2lnbmF0dXJlLTE="
        );
        assert_eq!(
            value["contents"][2]["parts"][0]["functionResponse"]["id"],
            "read-01"
        );
        assert_signature_omitted(&client, &request);
    }
    let reply = send(&client, second.clone()).await.expect("answer");
    assert!(reply.is_complete());
    assert_eq!(reply.stop, Some(StopReason::EndTurn));
    assert_eq!(reply.blocks, [ContentBlock::text("Hello!")]);
    let sent = server.received_requests().await.expect("traffic");
    assert_eq!(sent.len(), 2);
    for (wire, prepared) in sent.iter().zip([first, second]) {
        assert_eq!(wire.body, prepared.body);
        assert_eq!(wire.url.query(), (model == GEMINI).then_some("alt=sse"));
        for forbidden in [
            "x-api-key",
            "x-goog-api-key",
            "anthropic-version",
            "x-unrelated",
        ] {
            assert!(!wire.headers.contains_key(forbidden));
        }
    }
}

fn assert_signature_omitted(client: &Vertex, request: &CanonicalRequest) {
    for copied in [true, false] {
        let mut changed = request.clone();
        if copied {
            changed.items[1].provenance = Provenance::Copy;
        } else {
            changed.model = "gemini-2.5-pro".into();
        }
        let (filtered, value) = prepare(client, &changed);
        assert!(!value.to_string().contains("thoughtSignature"));
        assert!(
            filtered
                .transformations
                .iter()
                .any(|t| t.change == Change::OmittedBound)
        );
    }
}

#[tokio::test]
async fn replay_claude_messages() {
    exchange(
        CLAUDE,
        "anthropic/models/claude-sonnet-4-6:streamRawPredict",
        CALL,
        ANSWER,
    )
    .await;
}

#[tokio::test]
async fn replay_gemini_content() {
    exchange(
        GEMINI,
        "google/models/gemini-2.5-flash:streamGenerateContent",
        GOOGLE_CALL,
        GOOGLE_ANSWER,
    )
    .await;
}

fn credentials_file(origin: &str) -> String {
    json!({
        "type":"authorized_user",
        "client_id":"fixture-client",
        "client_secret":"synthetic-secret",
        "refresh_token":"synthetic-refresh",
        "token_uri":format!("{origin}/token"),
        "quota_project_id":"quota-project"
    })
    .to_string()
}

// A fresh process isolates ADC discovery without modifying global environment
// variables in the test runner. Both OAuth and the inference URL are loopback.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test reruns itself in a child process to isolate ADC discovery"
)]
async fn sdk_application_default_credentials() {
    const CHILD: &str = "VERONA_VERTEX_TEST_PORT";
    const FILE: &str = "GOOGLE_APPLICATION_CREDENTIALS";
    if let Ok(port) = std::env::var(CHILD) {
        let port = port.parse::<u16>().expect("test port");
        let origin = format!("http://127.0.0.1:{port}");
        let file = std::env::var_os(FILE).expect("fixture path");
        assert!(std::fs::read_to_string(file).is_ok_and(|text| text == credentials_file(&origin)));
        let mut vertex = Vertex::new(&project(), &location("global")).expect("ADC");
        to_loopback(&mut vertex, &origin);
        let (prepared, _) = prepare(&vertex, &question(GEMINI));
        let reply = send(&vertex, prepared).await.expect("authorized response");
        assert_eq!(reply.blocks, [ContentBlock::text("Hello!")]);
        return;
    }
    let server = MockServer::start().await;
    let temp = tempfile::tempdir().expect("ADC home");
    let file = temp.path().join("test.json");
    std::fs::write(&file, credentials_file(&server.uri())).expect("write synthetic ADC");
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token":"synthetic-access","expires_in":3600,"token_type":"Bearer"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/projects/fixture-project/locations/global/publishers/google/models/gemini-2.5-flash:streamGenerateContent"))
        .and(header("authorization","Bearer synthetic-access"))
        .and(header("x-goog-user-project","quota-project"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(GOOGLE_ANSWER,"text/event-stream"))
        .expect(1).mount(&server).await;

    let output = tokio::time::timeout(
        Duration::from_secs(30),
        Command::new(std::env::current_exe().expect("test binary"))
            .env_clear()
            .env(FILE, &file)
            .env(CHILD, server.address().port().to_string())
            .env("HOME", temp.path())
            .args([
                "--exact",
                "vertex::tests::sdk_application_default_credentials",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("bounded child")
    .expect("run ADC child");
    assert!(output.status.success(), "{output:?}");
    server.verify().await;
    let requests = server.received_requests().await.expect("recorded traffic");
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].url.path(), "/token");
    let body = String::from_utf8_lossy(&requests[1].body);
    assert!(!body.contains("synthetic-"));
}

#[test]
fn locations_select_only_the_documented_google_hosts() {
    for (location, host) in [
        ("global", "aiplatform.googleapis.com"),
        ("us", "aiplatform.us.rep.googleapis.com"),
        ("eu", "aiplatform.eu.rep.googleapis.com"),
        ("europe-west4", "europe-west4-aiplatform.googleapis.com"),
    ] {
        let number = GcpProject::new("123456789012").expect("project number");
        let location = Location::new(location).expect("location");
        let root = endpoint::root(&number, &location).expect("root");
        let model = ModelId::new("claude-haiku-4-5@20251001");
        let url = Publisher::for_model(&model)
            .expect("dated model")
            .url(&root, &model)
            .expect("URL");
        assert_eq!(
            url.as_str(),
            format!(
                "https://{host}/v1/projects/123456789012/locations/{location}/publishers/anthropic/models/claude-haiku-4-5@20251001:streamRawPredict"
            )
        );
    }
    for bad in [
        "",
        "a/../b",
        "bad.example",
        "quoted?x",
        "test#key",
        "首都",
        "-leading",
        "trailing-",
    ] {
        assert!(matches!(GcpProject::new(bad), Err(ClientError::Project)));
        assert!(matches!(Location::new(bad), Err(ClientError::Location)));
    }
}

/// reqwest's error for this proxy quotes the whole URL.
#[test]
fn a_transport_that_cannot_be_built_does_not_show_a_proxy_password() {
    let config = HttpConfig {
        proxy: ProxyConfig::Url("user:private@proxy.example:99999".into()),
        ..HttpConfig::default()
    };
    let error = Vertex::with_credentials(
        &project(),
        &location("global"),
        Rotating::default().into(),
        config,
    )
    .expect_err("a refused transport");
    let shown = format!("{error:?} {}", ErrorChain::new(&error));
    assert!(!shown.contains("private"), "{shown}");
}

#[test]
fn projects_and_locations_keep_the_documented_lengths_and_characters() {
    let id = |len: usize| format!("a{}", "1".repeat(len - 1));
    let number = |len: usize| "1".repeat(len);
    for good in [
        id(6),
        id(30),
        number(1),
        number(20),
        PROJECT.into(),
        // A valid project ID that is also a location name: only the types
        // keep the two arguments of `Vertex::new` apart.
        "global".into(),
        // A project ID goes into the URL path, not the host, so the reserved
        // hyphens a location refuses are fine here.
        "ab--cd".into(),
        "xn--project".into(),
    ] {
        assert_eq!(
            GcpProject::new(good.as_str()).expect("project").as_str(),
            good
        );
    }
    for bad in [
        id(5),
        id(31),
        number(21),
        "1-project".into(),
        "Fixture-project".into(),
        "fixture_project".into(),
        "fixture-project-".into(),
        " fixture-project".into(),
    ] {
        assert!(
            matches!(GcpProject::new(bad.as_str()), Err(ClientError::Project)),
            "{bad}"
        );
    }
    for good in [
        id(1),
        id(52),
        "us".into(),
        "eu".into(),
        "us-central1".into(),
    ] {
        assert_eq!(
            Location::new(good.as_str()).expect("location").to_string(),
            good
        );
    }
    for bad in [
        id(53),
        "US".into(),
        "1us".into(),
        "us_central1".into(),
        "us-central1-".into(),
        "us central1".into(),
        "xn--0".into(),
        "xn--us-central1".into(),
        "ab--c".into(),
    ] {
        assert!(
            matches!(Location::new(bad.as_str()), Err(ClientError::Location)),
            "{bad}"
        );
    }
    assert_eq!(
        "global".parse::<Location>().expect("parse"),
        location("global")
    );
    assert_eq!(PROJECT.parse::<GcpProject>().expect("parse"), project());
}

/// Model ids by the publisher each selects, or `None` for one that is refused.
const PUBLISHERS: &[(Option<Publisher>, &[&str])] = &[
    (
        Some(Publisher::Claude),
        &[
            "claude-sonnet-4-6",
            "claude-3.7-sonnet",
            "claude-haiku-4-5@20251001",
            "claude-3-5-sonnet-v2@20241022",
            "claude-sonnet-4-5-20250929",
            "claude-sonnet-4-5-20250929@20250929",
            "claude-3-5-sonnet-latest",
            "claude-opus-4-6-v1",
            "claude-Opus_4",
            "claude-4",
            // `ModelIdParts` reads a platform prefix in these.
            "claude-sonnet.x",
            "claude-sonnet.x@20250101",
            "claude-sonnet.claude-opus-4",
            "claude-sonnet.gemini-pro",
        ],
    ),
    (
        Some(Publisher::Gemini),
        &[
            "gemini-2.5-flash",
            "gemini-flash-latest",
            "gemini-2.0-flash-001",
            "gemini-Pro_1",
            "gemini-flash.x",
            "gemini-flash.gemini-pro",
            "gemini-flash.claude-opus-4",
        ],
    ),
    (
        None,
        &[
            // No family, another one, or nothing after it.
            "",
            "-",
            "claude",
            "gemini",
            "claude-",
            "gemini-",
            "-claude-sonnet-4-6",
            "Claude-sonnet-4-6",
            "Gemini-2.5-flash",
            "claudes-sonnet-4-6",
            "claude3-sonnet",
            "gpt-5",
            "mistral-large@20240701",
            // The name after the family starts with a letter or digit.
            "claude--sonnet",
            "claude-.x",
            "claude-_x",
            "claude-@20250101",
            "gemini--flash",
            "gemini-.x",
            "gemini-@20250101",
            // A Claude version is one 8-digit date; Gemini has none.
            "claude-haiku-4-5@",
            "claude-haiku-4-5@2025100",
            "claude-haiku-4-5@202510011",
            "claude-haiku-4-5@2025100x",
            "claude-haiku-4-5@latest",
            "claude-haiku-4-5@20251001@20251001",
            "claude-haiku-4-5@\u{661}\u{661}\u{661}\u{661}",
            "claude-sonnet-4-5-20250929@latest",
            "claude-sonnet.x@latest",
            "claude@20251001-x",
            "gemini-2.5-flash@20251001",
            "gemini-2.5-flash@",
            "gemini-flash.x@20251001",
            // Routing and platform prefixes belong to other providers and
            // to resource names.
            "anthropic/claude-sonnet-4-6",
            "google/gemini-2.5-flash",
            "publishers/anthropic/models/claude-sonnet-4-6",
            "publishers/google/models/gemini-2.5-flash",
            "claude-x/claude-sonnet-4-6",
            "anthropic.claude-sonnet-4-6",
            "us.anthropic.claude-sonnet-4-6",
            "google.gemini-2.5-flash",
            "claude.claude-sonnet-4-6",
            "gemini.gemini-2.5-flash",
            // Characters outside the set allowed in the URL path segment.
            "claude-sonnet-4-6:thinking",
            "claude-opus-4-6-v1:0",
            "claude-sonnet:x@20250101",
            "claude-sonnet 4",
            "claude-sonnet%2F4",
            "claude-sonnet?x",
            "claude-sonnet#x",
            "claude-sonnet\\x",
            "claude-sonnet\n",
            "claude-sonn\u{e9}t",
            "claude-\u{e9}",
            "claude-sonnet/../x",
            "gemini-2.5-flash:x",
            "gemini-2.5-flash?x",
            "gemini-2.5-flash/x",
            "gemini-fl\u{e4}sh",
        ],
    ),
];

#[test]
fn model_ids_select_a_publisher_only_in_the_checked_forms() {
    for &(publisher, ids) in PUBLISHERS {
        for &id in ids {
            assert_eq!(Publisher::for_model(&ModelId::new(id)), publisher, "{id:?}");
        }
    }
}

proptest! {
    #[test]
    fn identifiers_cannot_change_the_origin_or_resource(
        text in ".{0,60}", separator in prop::sample::select(vec!["/", "?", "#", ":", "%", "@@", "\\", "\n"]),
    ) {
        let input = format!("{text}{separator}");
        prop_assert!(GcpProject::new(input.as_str()).is_err());
        prop_assert!(Location::new(input.as_str()).is_err());
        for model in [CLAUDE, GEMINI] {
            let changed = ModelId::new(format!("{model}{input}"));
            prop_assert!(Publisher::for_model(&changed).is_none());
        }
    }

    #[test]
    fn every_checked_location_names_a_google_host(name in "[a-z]([a-z0-9-]{0,50}[a-z0-9])?") {
        // Reserved labels such as `xn--0` are refused; see the unit test above.
        prop_assume!(name.get(2..4) != Some("--"));
        let location = Location::new(name.as_str()).expect("checked location");
        let root = endpoint::root(&project(), &location).expect("root");
        prop_assert_eq!(root.scheme(), "https");
        prop_assert!(root.host_str().is_some_and(|host| host.ends_with(".googleapis.com")));
        prop_assert_eq!(
            root.path(),
            format!("/v1/projects/{PROJECT}/locations/{name}/publishers")
        );
    }
}

#[tokio::test]
async fn only_a_frozen_vertex_request_with_google_authorization_can_send() {
    let server = MockServer::start().await;
    let credentials = Rotating::default();
    let client = local(&server, credentials.clone());
    assert!(client.lower(&question("unknown")).is_err());
    let mut question = question(CLAUDE);
    question.extras.insert(
        "anthropic".into(),
        json!({"betas":["fast-mode-2026-02-01"]})
            .as_object()
            .expect("map")
            .clone(),
    );
    let (prepared, _) = prepare(&client, &question);
    assert_eq!(
        prepared.headers,
        [("anthropic-beta".into(), "fast-mode-2026-02-01".into())]
    );
    let mut invalid = question.clone();
    invalid
        .extras
        .get_mut("anthropic")
        .expect("flags")
        .insert("betas".into(), json!(["invalid\nflag"]));
    assert!(client.lower(&invalid).is_err());
    question
        .extras
        .get_mut("anthropic")
        .expect("extras")
        .insert("anthropic_version".into(), json!("overwrite"));
    assert!(client.lower(&question).is_err());
    let mut altered = prepared.clone();
    altered
        .headers
        .push(("authorization".into(), "not-allowed".into()));
    assert!(matches!(
        send(&client, altered).await,
        Err(ProviderError::InvalidRequest(_))
    ));
    let mut foreign = prepared.clone();
    foreign.adapter.id = "anthropic".into();
    assert!(matches!(
        send(&client, foreign).await,
        Err(ProviderError::InvalidRequest(_))
    ));
    let key = Credentials::ApiKey(Secret::new("not-a-google-credential"));
    let mut stream = client.stream(prepared.clone(), key, CancellationToken::new());
    assert!(matches!(
        stream.next().await,
        Some(Err(ProviderError::Auth(_)))
    ));
    assert!(stream.next().await.is_none());
    assert_eq!(credentials.0.load(Ordering::SeqCst), 0);

    let anonymous = google_cloud_auth::credentials::anonymous::Builder::new().build();
    let absent = local(&server, anonymous);
    assert!(matches!(
        send(&absent, prepared).await,
        Err(ProviderError::Auth(_))
    ));
    assert!(
        server
            .received_requests()
            .await
            .expect("traffic")
            .is_empty()
    );
}

/// Has a token, but answers `universe` when asked which Google Cloud it is for.
#[derive(Debug)]
struct Universe {
    token: Rotating,
    universe: Result<&'static str, bool>,
}

impl CredentialsProvider for Universe {
    async fn headers(
        &self,
        extensions: Extensions,
    ) -> Result<CacheableResource<HeaderMap>, CredentialsError> {
        self.token.headers(extensions).await
    }

    fn try_universe_domain(
        &self,
    ) -> impl Future<Output = Result<Option<String>, CredentialsError>> + Send {
        std::future::ready(match self.universe {
            Ok(domain) => Ok(Some(domain.into())),
            Err(transient) => Err(CredentialsError::from_msg(transient, "private lookup")),
        })
    }
}

#[tokio::test]
async fn a_token_for_another_or_an_unknown_google_cloud_is_never_requested_or_sent() {
    let server = MockServer::start().await;
    let unavailable = ProviderError::Network {
        detail: ErrorDetail::new("Vertex credential service unavailable"),
        should_retry: None,
    };
    for (universe, expected) in [
        (Ok("example.test"), auth()),
        (Err(false), auth()),
        (Err(true), unavailable),
    ] {
        let token = Rotating::default();
        let client = local(
            &server,
            Universe {
                token: token.clone(),
                universe,
            },
        );
        let (prepared, _) = prepare(&client, &question(CLAUDE));
        assert_eq!(send(&client, prepared).await.unwrap_err(), expected);
        assert_eq!(token.0.load(Ordering::SeqCst), 0);
    }
    assert!(
        server
            .received_requests()
            .await
            .expect("traffic")
            .is_empty()
    );
}

#[tokio::test]
async fn vertex_context_limits_are_distinct_from_other_bad_requests_and_never_echo_input() {
    let server = MockServer::start().await;
    let client = local(&server, Rotating::default());
    let cases = [
        (
            CLAUDE,
            json!({"type":"error","error":{"type":"invalid_request_error",
            "message":"Prompt is too long: 1000001 tokens > 1000000 maximum. private text"}}),
            true,
        ),
        (
            GEMINI,
            json!({"error":{"code":400,"status":"INVALID_ARGUMENT",
            "message":"The input token count (200) exceeds the maximum number of tokens allowed (100). private text"}}),
            true,
        ),
        (
            CLAUDE,
            json!({"error":{"code":400,"status":"INVALID_ARGUMENT",
            "message":"Request exceeds the model's input token limit. private text"}}),
            true,
        ),
        (
            GEMINI,
            json!({"error":{"code":400,"status":"INVALID_ARGUMENT",
            "message":"Output token count exceeds limit. private text","details":[{"note":"prompt is too long"}]}}),
            false,
        ),
        (
            CLAUDE,
            json!({"error":{"type":"invalid_request_error",
            "message":"Invalid tool. private text"}}),
            false,
        ),
    ];
    for (model, body, context) in cases {
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(400)
                    .insert_header("request-id", "req-context")
                    .set_body_json(body),
            )
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        let (prepared, _) = prepare(&client, &question(model));
        let err = send(&client, prepared).await.expect_err("bad request");
        assert!(!format!("{err:?}").contains("private text"));
        let detail = match err {
            ProviderError::ContextTooLong(d) if context => d,
            ProviderError::InvalidRequest(d) if !context => d,
            other => panic!("unexpected {model} error {other:?}"),
        };
        assert_eq!(detail.status, Some(400));
        assert_eq!(detail.request_id, Some("req-context".into()));
    }
}

#[tokio::test]
async fn publishers_share_a_quota_only_within_the_project() {
    use verona_provider::ratelimit::{Limits, RateLimits};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "120"))
        .expect(2)
        .mount(&server)
        .await;
    let limits = RateLimits::new(Limits::default(), Duration::ZERO);
    for project in [PROJECT, "second-project"] {
        let id = GcpProject::new(project).unwrap();
        let mut client = local_project(&server, &id, Rotating::default());
        client.http = client.http.with_rate_limits(limits.clone());
        assert_eq!(client.quota.as_str(), format!("vertex/{project}"));
        let (claude, _) = prepare(&client, &question(CLAUDE));
        assert!(matches!(
            send(&client, claude).await,
            Err(ProviderError::RateLimited { .. })
        ));
        let (gemini, _) = prepare(&client, &question(GEMINI));
        assert!(matches!(
            send(&client, gemini).await,
            Err(ProviderError::Admission(_))
        ));
    }
}

#[tokio::test]
async fn failures_preserve_retry_information_without_echoing_or_retrying() {
    let server = MockServer::start().await;
    let client = local(&server, Rotating::default());
    for (status, model) in [(429, CLAUDE), (307, GEMINI)] {
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("retry-after", "3")
                    .insert_header("request-id", "req-001")
                    .insert_header("location", format!("{}/elsewhere", server.uri()))
                    .set_body_string("private echoed prompt"),
            )
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        let (prepared, _) = prepare(&client, &question(model));
        let err = send(&client, prepared)
            .await
            .expect_err("no retry or redirect");
        assert!(!format!("{err:?}").contains("private echoed"));
        match err {
            ProviderError::RateLimited {
                detail,
                retry_after,
                ..
            } if status == 429 => {
                assert_eq!(detail.request_id, Some("req-001".into()));
                assert_eq!(retry_after, Some(Duration::from_secs(3)));
            }
            ProviderError::InvalidRequest(detail) if status == 307 => {
                assert_eq!(detail.status, Some(307));
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(server.received_requests().await.expect("traffic").len(), 2);
}

#[test]
fn a_rejection_takes_the_shared_default_for_its_status() {
    let retry_after = Some(Duration::from_secs(3));
    for code in 300..=599 {
        // Only a 400 can mean that the prompt is too long.
        let message = match code {
            400 => "private",
            _ => "prompt is too long: private",
        };
        let body = json!({"error": {"message": message}}).to_string();
        for should_retry in [None, Some(true), Some(false)] {
            let status = http::StatusCode::from_u16(code).unwrap();
            let error = protocol::http(HttpError::Status(Box::new(HttpStatusError {
                status,
                headers: HeaderMap::new(),
                request_id: Some("req-001".into()),
                retry_after,
                should_retry,
                body: body.clone(),
            })));
            let detail = ErrorDetail {
                request_id: Some("req-001".into()),
                ..ErrorDetail::new("Vertex request failed")
            };
            let expected = ProviderError::from_status(status, detail, retry_after, should_retry);
            assert_eq!(error, expected, "{code} {should_retry:?}");
        }
    }
}

#[test]
fn transport_failures_keep_the_request_id_and_a_fixed_message() {
    let error = protocol::http(HttpError::IdleTimeout {
        after: Duration::from_secs(3),
        request_id: Some("req-001".into()),
    });
    let detail = ErrorDetail {
        request_id: Some("req-001".into()),
        ..ErrorDetail::new("Vertex transport failed")
    };
    assert_eq!(
        error,
        ProviderError::Network {
            detail,
            should_retry: None
        }
    );
}

#[derive(Debug)]
struct Pending(Arc<tokio::sync::Notify>);

impl CredentialsProvider for Pending {
    async fn headers(
        &self,
        _: Extensions,
    ) -> Result<CacheableResource<HeaderMap>, CredentialsError> {
        self.0.notify_one();
        std::future::pending().await
    }
    fn try_universe_domain(
        &self,
    ) -> impl Future<Output = Result<Option<String>, CredentialsError>> + Send {
        std::future::ready(Ok(None))
    }
}

#[tokio::test]
async fn cancellation_interrupts_sdk_lookup_before_inference() {
    let server = MockServer::start().await;
    let waiting = Arc::new(tokio::sync::Notify::new());
    let client = local(&server, Pending(Arc::clone(&waiting)));
    let (prepared, _) = prepare(&client, &question(GEMINI));
    let cancel = CancellationToken::new();
    let mut stream = client.stream(prepared, Credentials::None, cancel.clone());
    let events = tokio::time::timeout(Duration::from_secs(5), async {
        let cancel_pending = async {
            waiting.notified().await;
            cancel.cancel();
        };
        tokio::join!(stream.next(), cancel_pending).0
    })
    .await
    .expect("cancelled without waiting on SDK timeout");
    assert_eq!(events, Some(Err(ProviderError::Cancelled)));
    assert!(stream.next().await.is_none());
    assert!(
        server
            .received_requests()
            .await
            .expect("traffic")
            .is_empty()
    );
}

#[tokio::test]
async fn truncated_messages_stream_preserves_received_text() {
    let server = MockServer::start().await;
    let client = local(&server, Rotating::default());
    let (partial, _) = ANSWER
        .split_once("event: message_delta")
        .expect("truncated fixture");
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(partial, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let (prepared, _) = prepare(&client, &question(CLAUDE));
    let err = send(&client, prepared).await.expect_err("interrupted");
    let ProviderError::StreamInterrupted { decoded, .. } = err else {
        panic!("expected partial output")
    };
    assert_eq!(decoded.blocks, [ContentBlock::text("Hello!")]);
    assert!(!decoded.is_complete());
}

#[tokio::test]
async fn transient_sdk_errors_remain_retryable_without_automatic_dispatch() {
    let server = MockServer::start().await;
    for transient in [false, true] {
        let credentials = google_cloud_auth::credentials::testing::error_credentials(transient);
        let client = local(&server, credentials);
        let (prepared, _) = prepare(&client, &question(CLAUDE));
        let error = send(&client, prepared)
            .await
            .expect_err("credential failure");
        assert_eq!(error.is_retryable(), transient);
        assert!(!format!("{error:?}").contains("test-only"));
    }
    assert_eq!(server.received_requests().await.expect("requests").len(), 0);
}

fn tool_turn(request: &mut CanonicalRequest, name: &str, block: ContentBlock) {
    request.items.push(RequestItem::new(
        "call",
        Item::assistant(vec![ToolCallBlock::new("lookup", name, json!({})).into()]),
    ));
    request.items.push(RequestItem::new(
        "tool-result",
        Item::user(vec![ToolResultBlock::new("lookup", vec![block]).into()]),
    ));
}

#[tokio::test]
async fn google_managed_claude_loads_manuals_and_keeps_ordinary_system_messages() {
    let server = MockServer::start().await;
    let client = local(&server, Rotating::default());
    let mut request = question("claude-opus-5-5");
    request.preamble.tools.push(ToolDefinition::function(
        ToolLoad::SEARCH_SOURCE,
        "tool_search",
        "find a tool",
        json!({"type":"object"}),
    ));
    tool_turn(&mut request, "tool_search", ContentBlock::text("found"));
    let load = ToolLoad {
        call_id: "lookup".into(),
        name: "mcp__local__weather".into(),
        description: "Forecast".into(),
        input_schema: json!({"type":"object"}),
    };
    let mut entry = RequestItem::new("definition", load.manual());
    entry.tool_load = Some(load);
    request.items.push(entry);
    let direct = lower::lower(&request).expect("first-party inline tool");
    assert!(
        direct
            .headers
            .iter()
            .any(|(_, v)| v.contains("inline-tools"))
    );
    let (prepared, body) = prepare(&client, &request);
    assert_eq!(prepared.headers.len(), 0);
    assert!(!body.to_string().contains("tool_addition"));
    let source = "definition".into();
    let mapping = prepared.source_map.locate(&source).next().expect("manual");
    let manual = &body.pointer(&mapping.pointer).expect("source")["text"];
    assert!(
        manual
            .as_str()
            .is_some_and(|s| s.contains("call_tool") && s.contains("mcp__local__weather"))
    );
    request.items.push(RequestItem::new(
        "notice",
        Item::text(Role::System, "A system update"),
    ));
    let (_, body) = prepare(&client, &request);
    assert_eq!(
        body["messages"]
            .as_array()
            .expect("messages")
            .last()
            .expect("system")["role"],
        "system"
    );
    request
        .extras
        .entry("anthropic".into())
        .or_default()
        .insert("betas".into(), json!(["a-beta", "inline-tools-2026-09-15"]));
    assert!(matches!(
        client.lower(&request),
        Err(LowerError::Unsupported { .. })
    ));
}

#[tokio::test]
async fn google_managed_claude_reports_and_enforces_its_own_request_size() {
    const LIMIT: usize = 30_000_000;
    let server = MockServer::start().await;
    let client = local(&server, Rotating::default());
    let model = ModelId::new(CLAUDE);
    let limits = client.capabilities(&model).media_limits.expect("limits");
    assert_eq!(limits.inline_bytes, LIMIT);
    let first_party = AnthropicClient::with_http(client.http.clone()).capabilities(&model);
    let mut first_party = first_party.media_limits.expect("limits");
    assert_eq!(first_party.inline_bytes, 128 * 1024 * 1024);
    first_party.inline_bytes = LIMIT;
    assert_eq!(limits, first_party, "only the size differs");

    let mut request = question(CLAUDE);
    request
        .items
        .push(RequestItem::new("padding", Item::text(Role::User, "a")));
    let (small, _) = prepare(&client, &request);
    let mut pad = |bytes: usize| {
        let text = "a".repeat(1 + bytes - small.body.len());
        request.items[1].item = Item::text(Role::User, text);
        request.clone()
    };
    let largest = client.lower(&pad(LIMIT)).expect("at the limit");
    assert_eq!(largest.body.len(), LIMIT);
    let over = pad(LIMIT + 1);
    let refused = client.lower(&over).expect_err("above the limit");
    assert_eq!(
        refused,
        LowerError::Unsupported {
            what: "Vertex Claude request exceeds 30,000,000 bytes".into()
        }
    );
    lower::lower(&over).expect("within the first-party limit");
}

#[tokio::test]
async fn google_managed_claude_counts_documents_toward_the_large_image_threshold() {
    let server = MockServer::start().await;
    let client = local(&server, Rotating::default());
    // The header of a GIF of 3,001 by 1 pixels, which is all that lowering reads.
    let image = ContentBlock::Image(ImageBlock {
        source: MediaSource::Base64 {
            media_type: MediaType::IMAGE_GIF,
            data: "R0lGODlhuQsBAAAAADs=".into(),
        },
    });
    let document = ContentBlock::Document(DocumentBlock {
        source: MediaSource::Text {
            media_type: MediaType::TEXT_PLAIN,
            text: "Notes".into(),
        },
        title: None,
        context: None,
        enable_citations: false,
    });
    let mut request = question(CLAUDE);
    let content = &mut request.items[0].item.content;
    content.push(image);
    content.extend(vec![document.clone(); 19]);
    client.lower(&request).expect("20 images and documents");
    request.items[0].item.content.push(document);
    lower::lower(&request).expect("the Claude API counts one image");
    let refused = client.lower(&request).expect_err("21 images and documents");
    assert!(
        matches!(&refused, LowerError::Unsupported { what }
            if what.contains("is 3001, above the limit of 3000")),
        "{refused}"
    );
}

#[tokio::test]
async fn vertex_gemini_keeps_its_own_inline_media_support() {
    let server = MockServer::start().await;
    let client = local(&server, Rotating::default());
    assert_eq!(
        client.info().version,
        format!(
            "v1-messages-{}-gemini-generate-content-v1",
            lower::ADAPTER_VERSION
        )
    );
    let mut request = question(GEMINI);
    let capabilities = client.capabilities(&request.model);
    assert!(capabilities.images && capabilities.documents);
    let pdf = ContentBlock::Document(DocumentBlock {
        source: MediaSource::Base64 {
            media_type: MediaType::APPLICATION_PDF,
            data: "YQ==".into(),
        },
        title: None,
        context: None,
        enable_citations: false,
    });
    tool_turn(&mut request, "read", pdf);
    let wire = client.lower(&request).unwrap();
    let body: Value = serde_json::from_slice(&wire.body).unwrap();
    assert_eq!(
        body["contents"][2]["parts"][0]["functionResponse"]["parts"][0]["inlineData"]["mimeType"],
        "application/pdf"
    );
    let ContentBlock::ToolResult(result) = &mut request.items[2].item.content[0] else {
        panic!("tool result")
    };
    let ContentBlock::Document(doc) = &mut result.content[0] else {
        panic!("PDF")
    };
    doc.title = Some("manual.pdf".into());
    assert!(matches!(
        client.lower(&request),
        Err(LowerError::Unsupported { .. })
    ));
}

#[tokio::test]
async fn google_managed_claude_requires_inline_media_in_messages_and_results() {
    let server = MockServer::start().await;
    let credentials = Rotating::default();
    let client = local(&server, credentials.clone());
    let document = |source| {
        ContentBlock::Document(DocumentBlock {
            source,
            title: None,
            context: None,
            enable_citations: false,
        })
    };
    for source in [
        MediaSource::Url {
            url: "https://example.org/sample".into(),
        },
        MediaSource::File {
            provider: "anthropic".into(),
            file_id: "file-example".into(),
        },
    ] {
        for block in [
            ContentBlock::Image(ImageBlock {
                source: source.clone(),
            }),
            document(source.clone()),
        ] {
            for nested in [true, false] {
                let mut request = question(CLAUDE);
                if nested {
                    tool_turn(&mut request, "read", block.clone());
                } else {
                    request.items[0].item.content.push(block.clone());
                }
                lower::lower(&request).expect("valid first-party media");
                assert!(
                    matches!(client.lower(&request), Err(LowerError::Unsupported { .. })),
                    "source {source:?}, nested {nested}"
                );
            }
        }
    }
    let mut request = question(CLAUDE);
    tool_turn(
        &mut request,
        "read",
        document(MediaSource::Text {
            media_type: MediaType::TEXT_PLAIN,
            text: "inline".into(),
        }),
    );
    let (_, body) = prepare(&client, &request);
    assert_eq!(
        body["messages"][2]["content"][0]["content"][0]["source"]["data"],
        "inline"
    );
    assert!(
        server
            .received_requests()
            .await
            .expect("no dispatch")
            .is_empty()
    );
    assert_eq!(credentials.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_catalog_that_lists_a_new_claude_model_enables_its_media_input() {
    const NEW: &str = "claude-fixture-9";
    let server = MockServer::start().await;
    let bundled = local(&server, Rotating::default());
    // The new model accepts what claude-sonnet-4-6 does. The catalog lists no
    // other, so claude-sonnet-4-6 itself loses its media input.
    let mut listed = lower::bundled_catalog()
        .get("anthropic", CLAUDE)
        .expect("bundled model")
        .clone();
    listed.id = NEW.into();
    listed.aliases.clear();
    let catalog = Catalog::new(None, [listed]).expect("catalog");
    let refreshed = bundled.clone().with_catalog(Arc::new(catalog));
    assert_eq!(format!("{refreshed:?}"), "Vertex { .. }");

    let known = bundled.capabilities(&CLAUDE.into());
    assert!(known.images && known.documents);
    let unlisted = bundled.capabilities(&NEW.into());
    assert!(!unlisted.images && !unlisted.documents);
    assert_eq!(refreshed.capabilities(&NEW.into()), known);
    assert_eq!(refreshed.capabilities(&CLAUDE.into()), unlisted);

    // The header of a GIF of one pixel, which is all that lowering reads.
    let pixel = "R0lGODlhAQABAAAAADs=";
    let with_image = |model| {
        let mut request = question(model);
        let source = MediaSource::Base64 {
            media_type: MediaType::IMAGE_GIF,
            data: pixel.into(),
        };
        request.items[0]
            .item
            .content
            .push(ContentBlock::Image(ImageBlock { source }));
        request
    };
    for (accepts, refuses, model) in [(&refreshed, &bundled, NEW), (&bundled, &refreshed, CLAUDE)] {
        let (_, body) = prepare(accepts, &with_image(model));
        let sent = &body["messages"][0]["content"][1];
        assert_eq!(sent["source"]["data"], pixel, "{model}");
        let refused = refuses
            .lower(&with_image(model))
            .expect_err("no image input");
        assert!(
            matches!(&refused, LowerError::Unsupported { what }
                if what.contains("does not advertise this media input")),
            "{model}: {refused}"
        );
    }
}

#[tokio::test]
async fn the_dialect_and_extras_key_follow_the_publisher() {
    let server = MockServer::start().await;
    let client = local(&server, Rotating::default());
    let id = client.info().id;
    for (model, dialect, key) in [
        (CLAUDE, WireDialect::Messages, "anthropic"),
        (
            "claude-opus-4-1@20250805",
            WireDialect::Messages,
            "anthropic",
        ),
        (GEMINI, WireDialect::Gemini, "vertex"),
    ] {
        let found = client.dialect(&ModelId::new(model));
        assert_eq!(found, dialect, "{model}");
        assert_eq!(found.extras_key(&id).as_str(), key, "{model}");
    }

    // The Anthropic lowerer sends unrecognized extras as top-level fields.
    let key = client.dialect(&ModelId::new(CLAUDE)).extras_key(&id);
    let mut request = question(CLAUDE);
    request
        .extras
        .entry(key)
        .or_default()
        .insert("temperature".into(), json!(0.25));
    let (_, body) = prepare(&client, &request);
    assert_eq!(body["temperature"], 0.25);

    // The adapter id is not a Messages namespace.
    let mut request = question(CLAUDE);
    request
        .extras
        .entry("vertex".into())
        .or_default()
        .insert("temperature".into(), json!(0.25));
    assert!(matches!(
        client.lower(&request),
        Err(LowerError::Unsupported { .. })
    ));
    assert!(
        server
            .received_requests()
            .await
            .expect("no dispatch")
            .is_empty()
    );
}
