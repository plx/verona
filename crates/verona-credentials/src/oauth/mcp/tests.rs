//! Mock issuers, resource identities and native vault tests for MCP (#200).

use std::{collections::BTreeMap, thread};

use serde_json::json;
use tempfile::TempDir;
use verona_config::paths::StorageLayout;
use verona_types::{
    error::ErrorChain,
    time::{ManualClock, Timestamp},
};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{method, path},
};

use super::*;
use verona_types::secret::ExposeSecret;

const DOCUMENT: &str = "https://client.example/metadata.json";
const AUDIENCE: &str = "https://service.example/projects";
const ACCESS: &str = "private-synthetic-access";

fn fixture() -> (TempDir, CredentialStore, TokenStore, ClientMetadata) {
    let home = TempDir::new().unwrap();
    let native = CredentialStore::simulated(&StorageLayout::under_home(home.path()));
    let store = TokenStore::new(&native);
    (
        home,
        native,
        store,
        ClientMetadata::new(DOCUMENT, "Verona").unwrap(),
    )
}

fn metadata(base: &str, documents: bool) -> ServerMetadata {
    serde_json::from_value(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "registration_endpoint": format!("{base}/register"),
        "authorization_response_iss_parameter_supported": true,
        "client_id_metadata_document_supported": documents
    }))
    .unwrap()
}

fn form(bytes: &[u8]) -> BTreeMap<String, String> {
    url::form_urlencoded::parse(bytes).into_owned().collect()
}

async fn resource_server(issuer: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/.well-known/oauth-protected-resource"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "resource": AUDIENCE, "authorization_servers": [issuer]
        })))
        .mount(&server)
        .await;
    Mock::given(path("/mcp"))
        .and(wiremock::matchers::header(
            "authorization",
            format!("Bearer {ACCESS}"),
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    server
}

#[expect(
    clippy::disallowed_methods,
    reason = "a plain blocking client reads the fixture server's small metadata document whole"
)]
fn advertised_target(base: &str) -> Target {
    let metadata: serde_json::Value =
        reqwest::blocking::get(format!("{base}/.well-known/oauth-protected-resource"))
            .unwrap()
            .json()
            .unwrap();
    Target::new(
        metadata["authorization_servers"][0].as_str().unwrap(),
        metadata["resource"].as_str().unwrap(),
    )
    .unwrap()
}

#[expect(
    clippy::disallowed_methods,
    reason = "a plain blocking client plays the browser, on a thread that the caller joins"
)]
fn callback(url: &Url, expected_client: &str, issuer: Option<&str>) -> thread::JoinHandle<u16> {
    let args = form(url.query().unwrap().as_bytes());
    assert_eq!(args["client_id"], expected_client);
    assert_eq!(args["code_challenge_method"], "S256");
    assert_eq!(args["resource"], AUDIENCE);
    let mut callback = Url::parse(&args["redirect_uri"]).unwrap();
    {
        let mut query = callback.query_pairs_mut();
        query
            .append_pair("state", &args["state"])
            .append_pair("code", "synthetic");
        if let Some(value) = issuer {
            query.append_pair("iss", value);
        }
    }
    thread::spawn(move || reqwest::blocking::get(callback).unwrap().status().as_u16())
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "a plain blocking client calls the fixture resource with the stored token"
)]
async fn server_aliases_share_only_the_same_issuer_and_resource_grant() {
    let web = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/register"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&web)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(|r: &Request| {
            let body = form(&r.body);
            assert_eq!(body["client_id"], DOCUMENT);
            assert_eq!(body["resource"], AUDIENCE);
            let token = match body["grant_type"].as_str() {
                "authorization_code" => ACCESS,
                "refresh_token" => {
                    assert_eq!(body["refresh_token"], "synthetic-refresh");
                    "rotated-access"
                }
                _ => panic!("unexpected grant type"),
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "access_token": token,
                "refresh_token": "synthetic-refresh",
                "token_type": "Bearer",
                "expires_in": 3600
            }))
        })
        .expect(2)
        .mount(&web)
        .await;

    let (_home, native, store, client) = fixture();
    let server = metadata(&web.uri(), true);
    let first = resource_server(&server.issuer).await;
    let second = resource_server(&server.issuer).await;
    let servers = [first.uri(), second.uri()];
    tokio::task::spawn_blocking(move || {
        let original = advertised_target(&servers[0]);
        let alias = advertised_target(&servers[1]);
        let other_resource = Target::new(&server.issuer, "https://service.example/other").unwrap();
        let other_issuer = Target::new(&format!("{}/", server.issuer), AUDIENCE).unwrap();
        let active = || true;
        let mut browser = None;
        store
            .sign_in_while(&original, &server, &client, &[], active, |url| {
                browser = Some(callback(url, DOCUMENT, Some(&server.issuer)));
                Ok(())
            })
            .unwrap();
        assert_eq!(browser.unwrap().join().unwrap(), 200);
        let clock = Arc::new(ManualClock::default());
        let reopened = TokenStore::new(&native).with_clock(Arc::<ManualClock>::clone(&clock));
        assert_eq!(
            reopened
                .access_token(&alias)
                .unwrap()
                .unwrap()
                .expose_secret(),
            ACCESS
        );
        for endpoint in servers {
            let token = reopened
                .access_token(&advertised_target(&endpoint))
                .unwrap()
                .unwrap();
            let response = reqwest::blocking::Client::new()
                .get(format!("{endpoint}/mcp"))
                .bearer_auth(token.expose_secret())
                .send()
                .unwrap();
            assert_eq!(response.status(), 200);
        }
        // The grant is due by the store's clock, though not by the system's.
        clock.set(Timestamp::MAX);
        assert_eq!(
            reopened
                .access_token(&original)
                .unwrap()
                .unwrap()
                .expose_secret(),
            "rotated-access"
        );
        assert!(reopened.access_token(&other_issuer).unwrap().is_none());
        assert!(reopened.access_token(&other_resource).unwrap().is_none());
        assert_eq!(OAuthAccount::names(&native).unwrap(), []);
        assert!(matches!(
            store.sign_in_while(&other_issuer, &server, &client, &[], active, |_| panic!(
                "wrong issuer"
            )),
            Err(McpError::Issuer)
        ));
        assert!(reopened.remove(&alias).unwrap());
        assert!(store.access_token(&original).unwrap().is_none());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn client_registration_is_native_single_flight_and_pinned_to_the_advertised_issuer() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    for (issuer, name) in [(&first, "client-first"), (&second, "client-second")] {
        Mock::given(method("POST"))
            .and(path("/register"))
            .respond_with(move |r: &Request| {
                let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                assert_eq!(body["application_type"], "native");
                assert_eq!(body["token_endpoint_auth_method"], "none");
                assert_eq!(
                    body["redirect_uris"],
                    json!(["http://127.0.0.1/oauth/callback"])
                );
                assert!(body.get("client_id").is_none());
                ResponseTemplate::new(201).set_body_json(json!({"client_id": name}))
            })
            .expect(1)
            .mount(issuer)
            .await;
    }

    let (_home, _, store, client) = fixture();
    let first = metadata(&first.uri(), false);
    let second = metadata(&second.uri(), false);
    tokio::task::spawn_blocking(move || {
        thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    assert_eq!(
                        client.client_id(&store.registrations, &first).unwrap(),
                        "client-first"
                    );
                });
            }
        });
        assert_eq!(
            client.client_id(&store.registrations, &second).unwrap(),
            "client-second"
        );
        let mut no_endpoint = first.clone();
        no_endpoint.registration_endpoint = None;
        assert_eq!(
            client
                .client_id(&store.registrations, &no_endpoint)
                .unwrap(),
            "client-first"
        );
        let doc = client.document();
        assert_eq!(doc["client_id"], DOCUMENT);
        assert_eq!(doc["client_name"], "Verona");
        let known = client
            .with_registration(&first.issuer, "previously-registered")
            .unwrap();
        assert_eq!(
            known.client_id(&store.registrations, &first).unwrap(),
            "previously-registered"
        );
        assert_eq!(
            known.client_id(&store.registrations, &second).unwrap(),
            "client-second"
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_registration_that_does_not_parse_is_refused_without_the_answer() {
    let web = MockServer::start().await;
    Mock::given(path("/register"))
        .respond_with(
            ResponseTemplate::new(201)
                .set_body_json(json!({"client_id": "app", "token_endpoint_auth_method": 5150})),
        )
        .mount(&web)
        .await;
    let (_home, _, store, client) = fixture();
    let metadata = metadata(&web.uri(), false);
    let error = tokio::task::spawn_blocking(move || {
        client
            .client_id(&store.registrations, &metadata)
            .unwrap_err()
    })
    .await
    .unwrap();
    assert!(matches!(error, McpError::Registration), "{error:?}");
    let shown = format!("{error:?} {}", ErrorChain::new(&error));
    assert!(!shown.contains("5150"), "{shown}");
}

#[tokio::test]
async fn issuer_mismatch_or_missing_required_issuer_prevents_code_exchange() {
    let web = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&web)
        .await;
    let (_home, _, store, client) = fixture();
    let metadata = metadata(&web.uri(), true);
    tokio::task::spawn_blocking(move || {
        let target = Target::new(&metadata.issuer, AUDIENCE).unwrap();
        let active = || true;
        for (value, required) in [(Some("https://other.example"), false), (None, true)] {
            let mut server = metadata.clone();
            server.authorization_response_iss_parameter_supported = required;
            let mut browser = None;
            let result = store.sign_in_while(&target, &server, &client, &[], active, |url| {
                browser = Some(callback(url, DOCUMENT, value));
                Ok(())
            });
            assert!(matches!(result, Err(McpError::OAuth(OAuthError::Exchange))));
            assert_eq!(browser.unwrap().join().unwrap(), 400);
            assert!(store.access_token(&target).unwrap().is_none());
        }
    })
    .await
    .unwrap();
}

#[test]
fn metadata_checks_endpoints_without_changing_grant_identifiers() {
    let issuer = "https://ISSUER.example:443/";
    let target = Target::new(issuer, "https://SERVICE.example:443/projects").unwrap();
    assert_eq!(target.issuer(), issuer);
    assert_eq!(target.resource(), AUDIENCE);
    assert!(Target::new("http://localhost", AUDIENCE).is_err());
    assert!(Target::new(issuer, "http://localhost/projects").is_err());
    let mut document = json!({
        "issuer":issuer,
        "token_endpoint":"http://LOCALHOST/token?private=1",
        "registration_endpoint":"https://user:private@example.org/",
        "authorization_endpoint":"https://issuer.example/authorize?private=1"
    });
    let server: ServerMetadata = serde_json::from_value(document.clone()).unwrap();
    assert_eq!(
        server.token_endpoint.as_str(),
        "http://localhost/token?private=1"
    );
    assert!(!format!("{server:?}").contains("private"));
    let (_home, _, store, client) = fixture();
    assert!(client.client_id(&store.registrations, &server).is_err());
    let registered = client.with_registration(issuer, "registered").unwrap();
    assert_eq!(
        registered.client_id(&store.registrations, &server).unwrap(),
        "registered"
    );
    for field in ["token_endpoint", "authorization_endpoint"] {
        let saved = document[field].take();
        document[field] = json!("https://user:private@example.org/");
        let error = serde_json::from_value::<ServerMetadata>(document.clone()).unwrap_err();
        assert!(!error.to_string().contains("private"));
        document[field] = saved;
    }
}

#[test]
fn registration_without_advertised_support_stays_explicit_and_metadata_urls_are_https() {
    for url in [
        "https://example.com/",
        "http://127.0.0.1/metadata",
        "https://user@example.com/doc",
        "https://example.com/doc#fragment",
    ] {
        assert!(ClientMetadata::new(url, "Verona").is_err());
    }
    assert!(Target::new("https://issuer.example?tenant=A", AUDIENCE).is_err());
    let (_, _, store, client) = fixture();
    let mut issuer = metadata("https://issuer.example", false);
    issuer.registration_endpoint = None;
    assert!(matches!(
        client.client_id(&store.registrations, &issuer),
        Err(McpError::Unregistered)
    ));
}

proptest::proptest! {
    #[test]
    fn a_change_to_either_tuple_component_partitions_the_vault(
        left in "[a-z]{1,12}", right in "[a-z]{1,12}", extension in "[a-z]{1,12}",
    ) {
        let issuer = format!("https://issuer.example/{left}");
        let resource = format!("https://service.example/{right}");
        let base = key("verona.mcp.grant.v1", &issuer, &resource);
        proptest::prop_assert_ne!(&base, &key("verona.mcp.grant.v1", &format!("{issuer}{extension}"), &resource));
        proptest::prop_assert_ne!(&base, &key("verona.mcp.grant.v1", &issuer, &format!("{resource}{extension}")));
        proptest::prop_assert_ne!(&base, &key("verona.mcp.client.v1", &issuer, &resource));
    }
}
