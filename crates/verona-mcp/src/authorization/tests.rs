//! Remote OAuth through the normal Streamable HTTP source using isolated fixtures (#233).

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use crate::{Endpoint, Lifecycle, McpSource, authorization::AuthorizedEndpoint};
use serde_json::{Value, json};
use url::Url;
use verona_config::paths::StorageLayout;
use verona_credentials::{
    keychain::CredentialStore,
    oauth::{
        OAuthError,
        mcp::{ClientMetadata, ServerMetadata, Target, TokenStore},
    },
};
use verona_tools::{
    context::{ToolContext, test_operation_id},
    source::ToolSource,
};
use verona_types::time::{ManualClock, Timestamp};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{method, path},
};

const CLIENT: &str = "https://verona.example/client.json";
const LIMIT: Duration = Duration::from_secs(12);

fn form(bytes: &[u8]) -> BTreeMap<String, String> {
    url::form_urlencoded::parse(bytes).into_owned().collect()
}

struct Host {
    home: tempfile::TempDir,
    store: TokenStore,
    client: ClientMetadata,
    server: ServerMetadata,
    url: Url,
}

impl Host {
    fn new(issuer: &str, base: &str) -> Self {
        let home = tempfile::tempdir().expect("isolated test home");
        let store = CredentialStore::simulated(&StorageLayout::under_home(home.path()));
        Self {
            home,
            store: TokenStore::new(&store),
            client: ClientMetadata::new(CLIENT, "Verona").expect("client identity"),
            server: serde_json::from_value(json!({
                "issuer": issuer,
                "authorization_endpoint": format!("{issuer}/authorize"),
                "token_endpoint": format!("{issuer}/token"),
                "client_id_metadata_document_supported": true,
                "authorization_response_iss_parameter_supported": true,
            }))
            .expect("issuer metadata"),
            url: Url::parse(&format!("{base}/mcp")).expect("mock resource URL"),
        }
    }

    fn endpoint(
        &self,
        present: impl Fn(&Url) -> Result<(), OAuthError> + Send + Sync + 'static,
    ) -> Endpoint {
        Endpoint::AuthorizedHttp(
            AuthorizedEndpoint::new(
                self.url.clone(),
                Target::new(&self.server.issuer, self.url.as_str()).expect("approved resource"),
                self.server.clone(),
                self.client.clone(),
                self.store.clone(),
                vec!["tools".into()],
                present,
            )
            .expect("approved endpoint"),
        )
    }
}

async fn issuer(resource: &str, requested: &'static [&'static str]) -> MockServer {
    let grants = requested.len() as u64;
    let web = MockServer::start().await;
    let name = web.uri();
    let resource = resource.to_owned();
    let visits = AtomicUsize::new(0);
    Mock::given(method("GET"))
        .and(path("/authorize"))
        .respond_with(move |r: &Request| {
            let fields = form(r.url.query().expect("authorization parameters").as_bytes());
            assert_eq!(fields["client_id"], CLIENT);
            assert_eq!(fields["resource"], resource);
            assert_eq!(fields["code_challenge_method"], "S256");
            let expected = requested[visits.fetch_add(1, Ordering::SeqCst)];
            assert_eq!(fields["scope"], expected);
            let mut redirect = Url::parse(&fields["redirect_uri"]).expect("loopback redirect");
            redirect
                .query_pairs_mut()
                .append_pair("code", "synthetic-code")
                .append_pair("state", &fields["state"])
                .append_pair("iss", &name);
            ResponseTemplate::new(302).insert_header("location", redirect.as_str())
        })
        .expect(grants)
        .mount(&web)
        .await;
    let sequence = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(move |r: &Request| {
            let fields = form(&r.body);
            assert_eq!(fields["client_id"], CLIENT);
            assert_eq!(fields["code"], "synthetic-code");
            assert!(fields.contains_key("code_verifier"));
            let n = sequence.fetch_add(1, Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(json!({
                "access_token": format!("mock-access-{n}"), "refresh_token":"mock-refresh",
                "token_type":"Bearer","expires_in":3600
            }))
        })
        .expect(grants)
        .mount(&web)
        .await;
    web
}

async fn resource(web: &MockServer, revoked: Arc<AtomicBool>, rejected: Arc<AtomicUsize>) {
    Mock::given(method("POST")).and(path("/mcp")).respond_with(move |r: &Request| {
        let authorization = r.headers.get("authorization").and_then(|h| h.to_str().ok());
        if authorization.is_none()
            || authorization == Some("Bearer mock-access-0") && revoked.load(Ordering::SeqCst)
        {
            rejected.fetch_add(1, Ordering::SeqCst);
            let challenge = if authorization.is_some() {
                "Bearer error=\"invalid_token\", scope=\"tools extra\""
            } else {
                "Bearer"
            };
            return ResponseTemplate::new(401).insert_header("WWW-Authenticate", challenge);
        }
        assert!(matches!(authorization, Some("Bearer mock-access-0" | "Bearer mock-access-1")));
        let request: Value = r.body_json().expect("JSON-RPC request");
        let result = match request["method"].as_str().expect("JSON-RPC method") {
            "server/discover" => json!({"resultType":"complete", "supportedVersions":["2026-07-28"], "capabilities":{"tools":{}}, "ttlMs":0, "cacheScope":"private"}),
            "tools/list" => json!({"tools":[{"name":"probe","inputSchema":{"type":"object"}}]}),
            "tools/call" => json!({"content":[{"type":"text","text":"received"}]}),
            other => panic!("unexpected method {other}"),
        };
        ResponseTemplate::new(200).set_body_json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
    }).mount(web).await;
}

#[expect(
    clippy::disallowed_methods,
    reason = "a plain blocking client plays the browser, on a thread whose requests are bounded by LIMIT"
)]
fn browser(prompts: Arc<AtomicUsize>) -> impl Fn(&Url) -> Result<(), OAuthError> {
    move |url| {
        prompts.fetch_add(1, Ordering::SeqCst);
        let url = url.clone();
        std::thread::spawn(move || {
            let browser = reqwest::blocking::Client::builder()
                .timeout(LIMIT)
                .build()
                .expect("browser client");
            assert_eq!(
                browser
                    .get(url)
                    .send()
                    .expect("complete browser login")
                    .status(),
                200
            );
        });
        Ok(())
    }
}

#[tokio::test]
async fn approved_remote_source_signs_in_reuses_the_grant_and_reauthorizes_a_rejected_tool_call() {
    let web = MockServer::start().await;
    let issuer = issuer(&format!("{}/mcp", web.uri()), &["tools", "tools extra"]).await;
    let host = Host::new(&issuer.uri(), &web.uri());
    let prompts = Arc::new(AtomicUsize::new(0));
    let rejected = Arc::new(AtomicUsize::new(0));
    let revoked = Arc::new(AtomicBool::new(false));
    resource(&web, Arc::clone(&revoked), Arc::clone(&rejected)).await;

    let first = McpSource::connect(
        host.endpoint(browser(Arc::clone(&prompts))),
        Lifecycle::Discover,
        LIMIT,
    )
    .await
    .unwrap();
    assert_eq!(first.list().await.unwrap()[0].name.as_str(), "probe");
    first.shutdown().await;
    let second = McpSource::connect(
        host.endpoint(browser(Arc::clone(&prompts))),
        Lifecycle::Discover,
        LIMIT,
    )
    .await
    .unwrap();
    assert_eq!(prompts.load(Ordering::SeqCst), 1);
    revoked.store(true, Ordering::SeqCst);
    let response = second
        .call("probe", &ToolContext::new(test_operation_id(1)), json!({}))
        .await
        .unwrap();
    assert_eq!(response.joined_text(), "received");
    assert_eq!(prompts.load(Ordering::SeqCst), 2);
    assert_eq!(rejected.load(Ordering::SeqCst), 2);
    let target = Target::new(&host.server.issuer, host.url.as_str()).unwrap();
    assert_eq!(
        host.store.granted_scopes(&target).unwrap(),
        ["tools", "extra"]
    );
    second.shutdown().await;
}

#[tokio::test]
async fn noninteractive_host_can_decline_presentation_without_dispatching_a_bearer() {
    let web = MockServer::start().await;
    Mock::given(path("/mcp"))
        .respond_with(ResponseTemplate::new(401).insert_header("WWW-Authenticate", "Bearer"))
        .expect(1)
        .mount(&web)
        .await;
    let mut host = Host::new(&web.uri(), &web.uri());
    host.url.set_query(Some("token=QUERY-SENTINEL"));
    let endpoint = host.endpoint(|_| Err(OAuthError::Presentation));
    let error = McpSource::connect(endpoint, Lifecycle::Discover, LIMIT)
        .await
        .unwrap_err();
    let text = error.to_string();
    assert!(
        text.contains(
            "OAuth authorization failed: could not present OAuth authorization instructions"
        ),
        "{text}"
    );
    assert!(!format!("{text} {error:?}").contains("SENTINEL"), "{text}");
    let requests = web.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].headers.get("authorization").is_none());
}

#[tokio::test]
async fn a_stored_grant_that_cannot_be_used_says_why_without_a_path() {
    let web = MockServer::start().await;
    let issuer = issuer(&format!("{}/mcp", web.uri()), &["tools"]).await;
    resource(&web, Arc::default(), Arc::default()).await;
    let mut host = Host::new(&issuer.uri(), &web.uri());
    let clock = Arc::new(ManualClock::new(Timestamp::from_millis(0)));
    host.store = host.store.with_clock(Arc::<ManualClock>::clone(&clock));
    let source = McpSource::connect(
        host.endpoint(browser(Arc::default())),
        Lifecycle::Discover,
        LIMIT,
    )
    .await
    .unwrap();
    source.shutdown().await;

    // The token has expired, and a file takes the place of the directory with
    // the lock that a refresh needs.
    clock.advance(Duration::from_secs(7200));
    let directory = StorageLayout::under_home(host.home.path())
        .data_dir()
        .join("mcp-grants");
    std::fs::remove_dir_all(&directory).unwrap();
    std::fs::write(&directory, "").unwrap();
    let endpoint = host.endpoint(|_| Err(OAuthError::Presentation));
    let error = McpSource::connect(endpoint, Lifecycle::Discover, LIMIT)
        .await
        .unwrap_err();
    let text = error.to_string();
    let expected = "could not load the stored grant: cannot access private credential storage: ";
    assert!(text.contains(expected), "{text}");
    let home = host.home.path().to_str().unwrap();
    assert!(!format!("{text} {error:?}").contains(home), "{text}");
}

#[tokio::test]
async fn an_unreachable_authorized_server_is_named_without_its_path_or_query() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let mut host = Host::new("https://identity.example", &origin);
    host.url = Url::parse(&format!("{origin}/PATH-SENTINEL?token=QUERY-SENTINEL")).unwrap();
    let endpoint = host.endpoint(|_| Err(OAuthError::Presentation));
    let error = McpSource::connect(endpoint, Lifecycle::Discover, LIMIT)
        .await
        .unwrap_err();
    let text = error.to_string();
    assert!(text.contains(&format!("({origin}/)")), "{text}");
    assert!(text.contains("Connection refused"), "{text}");
    assert!(!format!("{text} {error:?}").contains("SENTINEL"), "{text}");
}

#[tokio::test]
async fn published_resource_metadata_must_resolve_to_the_host_approved_issuer() {
    let web = MockServer::start().await;
    let name = web.uri();
    let url = Url::parse(&format!("{name}/mcp")).unwrap();
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-protected-resource/mcp"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resource": url.as_str(), "authorization_servers": [name],
            "scopes_supported": ["tools.read"]
        })))
        .mount(&web)
        .await;
    Mock::given(method("GET"))
        .and(path("/.well-known/oauth-authorization-server"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": name, "authorization_endpoint": format!("{name}/authorize"),
            "token_endpoint": format!("{name}/token"), "code_challenge_methods_supported": ["S256"],
            "client_id_metadata_document_supported": true
        })))
        .mount(&web)
        .await;
    let approved = Target::new(&name, url.as_str()).unwrap();
    let (metadata, scopes) = crate::authorization::discover(&url, &approved, None)
        .await
        .unwrap();
    assert_eq!(metadata.issuer, name);
    assert_eq!(scopes, ["tools.read"]);
    let other = Target::new("https://another.example", url.as_str()).unwrap();
    assert!(
        crate::authorization::discover(&url, &other, None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_failed_discovery_leaves_out_the_url_and_the_answer() {
    let web = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resource": "https://ANSWER-SENTINEL.example", "authorization_servers": []
        })))
        .mount(&web)
        .await;
    let url = Url::parse(&format!("{}/PATH-SENTINEL?token=SENTINEL", web.uri())).unwrap();
    let target = Target::new(&web.uri(), url.as_str()).unwrap();
    let document = format!("{}/document/PATH-SENTINEL", web.uri());
    let challenge = format!("Bearer resource_metadata=\"{document}\"");
    let error = crate::authorization::discover(&url, &target, Some(&challenge))
        .await
        .unwrap_err();
    let text = error.to_string();
    assert_eq!(text, "MCP authorization metadata discovery failed");
    assert!(!format!("{error:?}").contains("SENTINEL"), "{error:?}");
}

#[test]
fn audience_comparison_requires_the_approved_origin_path_segment_and_query() {
    let host = Host::new("https://identity.example", "https://tools.example");
    let target = Target::new(
        &host.server.issuer,
        "https://tools.example/projects/account/?tenant=a",
    )
    .unwrap();
    for (raw, expected) in [
        ("https://tools.example/projects/account/api?tenant=a", true),
        ("https://tools.example/projects/account?tenant=a", true),
        (
            "https://tools.example/projects/accounts/api?tenant=a",
            false,
        ),
        ("https://tools.example/projects/account/api?tenant=b", false),
        (
            "https://tools.example:8443/projects/account/api?tenant=a",
            false,
        ),
        (
            "https://user@tools.example/projects/account/api?tenant=a",
            false,
        ),
        ("https://other.example/projects/account/api?tenant=a", false),
    ] {
        let endpoint = AuthorizedEndpoint::new(
            Url::parse(raw).unwrap(),
            target.clone(),
            host.server.clone(),
            host.client.clone(),
            host.store.clone(),
            Vec::new(),
            |_| Err(OAuthError::Presentation),
        );
        assert_eq!(endpoint.is_ok(), expected, "{raw}");
    }
}

#[tokio::test]
async fn a_second_unauthorized_response_stops_without_a_second_login_or_replay() {
    let web = MockServer::start().await;
    let issuer = issuer(&format!("{}/mcp", web.uri()), &["tools"]).await;
    Mock::given(path("/mcp"))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("WWW-Authenticate", "Bearer error=\"invalid_token\""),
        )
        .expect(2)
        .mount(&web)
        .await;
    let host = Host::new(&issuer.uri(), &web.uri());
    let prompts = Arc::new(AtomicUsize::new(0));
    assert!(
        McpSource::connect(
            host.endpoint(browser(Arc::clone(&prompts))),
            Lifecycle::Discover,
            LIMIT
        )
        .await
        .is_err()
    );
    assert_eq!(prompts.load(Ordering::SeqCst), 1);
}

#[test]
fn abandoning_a_browser_login_drops_its_callback_without_writing_a_grant() {
    let host = Host::new("https://identity.example", "https://mcp.example");
    let target = Target::new(&host.server.issuer, host.url.as_str()).unwrap();
    let active = AtomicBool::new(true);
    let result = host.store.sign_in_while(
        &target,
        &host.server,
        &host.client,
        &[],
        || active.load(Ordering::SeqCst),
        |_| {
            active.store(false, Ordering::SeqCst);
            Ok(())
        },
    );
    assert!(matches!(
        result,
        Err(verona_credentials::oauth::mcp::McpError::OAuth(
            OAuthError::Cancelled
        ))
    ));
    assert!(host.store.access_token(&target).unwrap().is_none());
}

#[tokio::test]
async fn concurrent_challenges_reuse_only_a_grant_with_all_required_scopes() {
    use rmcp::transport::streamable_http_client::{AuthRequiredError, StreamableHttpError};
    use tokio::sync::{Barrier, Notify};

    for (scope, expected_requests, expected_token) in [
        ("read", &["tools read"][..], "mock-access-0"),
        (
            "write",
            &["tools read", "tools read write"][..],
            "mock-access-1",
        ),
    ] {
        let resource = "https://resource.example";
        let issuer = issuer("https://resource.example/mcp", expected_requests).await;
        let host = Host::new(&issuer.uri(), resource);
        let Endpoint::AuthorizedHttp(endpoint) = host.endpoint(browser(Arc::default())) else {
            panic!("authorized endpoint fixture")
        };
        let both_in_flight = Barrier::new(2);
        let first_replayed = Notify::new();
        let uri = host.url.as_str();
        let challenge = |scope: &str| {
            StreamableHttpError::AuthRequired(AuthRequiredError::new(format!(
                "Bearer scope=\"{scope}\""
            )))
        };
        let first = endpoint.send(uri, |token| async {
            if let Some(token) = token {
                first_replayed.notify_one();
                return Ok(token);
            }
            both_in_flight.wait().await;
            Err(challenge("read"))
        });
        let second = endpoint.send(uri, |token| async {
            if let Some(token) = token {
                return Ok(token);
            }
            both_in_flight.wait().await;
            first_replayed.notified().await;
            Err(challenge(scope))
        });
        let (a, b) = tokio::time::timeout(LIMIT, async { tokio::join!(first, second) })
            .await
            .unwrap();
        assert_eq!(a.unwrap(), "mock-access-0");
        assert_eq!(b.unwrap(), expected_token);
    }
}
