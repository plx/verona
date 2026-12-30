//! The log of an OAuth server holds nothing of its URL past the port (#1312).
//!
//! A sign-in and a refresh run on other threads, so the log is the global
//! one. It takes every record of every crate, which needs a process with no
//! other test.

#![cfg(test)]

use std::{
    io::{Read, Write},
    net::TcpStream,
    sync::Arc,
    time::Duration,
};

use serde_json::{Value, json};
use url::Url;
use verona_config::paths::StorageLayout;
use verona_credentials::{
    keychain::CredentialStore,
    oauth::mcp::{ClientMetadata, Target, TokenStore},
};
use verona_log as vl;
use verona_mcp::{
    Endpoint, Lifecycle, McpSource,
    authorization::{AuthorizedEndpoint, discover},
};
use verona_telemetry::init::{FileSink, LogConfig};
use verona_tools::source::ToolSource;
use verona_types::time::{ManualClock, Timestamp};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{body_string_contains, method, path},
};

const PATH: &str = "/mcp/PATH-SENTINEL";
const DOCUMENT: &str = "/.well-known/oauth-protected-resource/mcp/PATH-SENTINEL";
/// `rmcp` rejects a metadata address of this kind for every server.
const REJECTED: &str = "http://169.254.169.254/metadata";

/// The MCP server and its issuer. Dropping it checks that each request came,
/// among them one sign-in and one refresh.
async fn server() -> MockServer {
    let web = MockServer::start().await;
    let name = web.uri();
    let answer = |status, body: Value| ResponseTemplate::new(status).set_body_json(body);
    for (verb, at, response) in [
        // `rmcp` asks the server itself for a challenge. `wiremock` logs a
        // request that nothing here expects.
        ("GET", PATH, answer(405, json!({}))),
        (
            "GET",
            DOCUMENT,
            answer(
                200,
                json!({"resource": format!("{name}{PATH}"), "authorization_servers": [name],
                       "scopes_supported": ["tools"]}),
            ),
        ),
        (
            "GET",
            "/.well-known/oauth-authorization-server",
            answer(
                200,
                json!({"issuer": name, "authorization_endpoint": format!("{name}/authorize"),
                       "token_endpoint": format!("{name}/token"),
                       "registration_endpoint": format!("{name}/register"),
                       "code_challenge_methods_supported": ["S256"]}),
            ),
        ),
        (
            "POST",
            "/register",
            answer(201, json!({"client_id": "client"})),
        ),
    ] {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(response)
            .expect(1..)
            .mount(&web)
            .await;
    }
    for (grant, token) in [("authorization_code", "first"), ("refresh_token", "second")] {
        Mock::given(path("/token"))
            .and(body_string_contains(format!("grant_type={grant}")))
            .respond_with(answer(
                200,
                json!({"access_token": token, "refresh_token": "refresh",
                       "token_type": "Bearer", "expires_in": 3600}),
            ))
            .expect(1)
            .mount(&web)
            .await;
    }
    Mock::given(method("POST"))
        .and(path(PATH))
        .respond_with(move |request: &Request| {
            if !request.headers.contains_key("authorization") {
                let challenge = format!("Bearer scope=\"tools\", resource_metadata=\"{REJECTED}\"");
                return ResponseTemplate::new(401).insert_header("WWW-Authenticate", challenge);
            }
            let request: Value = request.body_json().unwrap();
            let result = if request["method"] == "server/discover" {
                json!({"resultType": "complete", "supportedVersions": ["2026-07-28"],
                       "capabilities": {"tools": {}}, "ttlMs": 0, "cacheScope": "private"})
            } else {
                json!({"tools": [{"name": "probe", "inputSchema": {"type": "object"}}]})
            };
            answer(
                200,
                json!({"jsonrpc": "2.0", "id": request["id"], "result": result}),
            )
        })
        .mount(&web)
        .await;
    web
}

/// Approve the sign-in as a browser does after the issuer's page.
fn approve(url: &Url) {
    let field = |name| {
        let mut pairs = url.query_pairs();
        pairs.find(|(key, _)| key == name).unwrap().1.into_owned()
    };
    let redirect = Url::parse(&field("redirect_uri")).unwrap();
    let state = field("state");
    let address = redirect.socket_addrs(|| None).unwrap()[0];
    #[expect(
        clippy::disallowed_methods,
        reason = "the listener answers once this function has returned, and the test awaits the sign-in"
    )]
    std::thread::spawn(move || {
        let mut stream = TcpStream::connect(address).unwrap();
        let path = redirect.path();
        write!(
            stream,
            "GET {path}?code=code&state={state} HTTP/1.1\r\nHost: {address}\r\n\r\n"
        )
        .unwrap();
        stream.read_to_end(&mut Vec::new()).unwrap();
    });
}

#[tokio::test]
async fn the_log_of_an_oauth_server_leaves_out_its_path_and_query() {
    let home = tempfile::tempdir().unwrap();
    let log = home.path().join("log.jsonl");
    verona_telemetry::init(&LogConfig {
        filter: Some("trace".into()),
        stderr: None,
        file: Some(FileSink::json(&log)),
        ..LogConfig::default()
    })
    .unwrap();

    let web = server().await;
    let name = web.uri();
    let url = Url::parse(&format!("{name}{PATH}?q=QUERY-SENTINEL")).unwrap();
    let target = Target::new(&name, url.as_str()).unwrap();
    let accepted = format!("{name}{DOCUMENT}");
    let mut found = None;
    for address in [accepted.as_str(), REJECTED] {
        let challenge = format!("Bearer resource_metadata=\"{address}\"");
        // The server's path leads to its metadata after a rejection too.
        let (server, scopes) = discover(&url, &target, Some(&challenge)).await.unwrap();
        assert_eq!((&server.issuer, scopes), (&name, vec!["tools".into()]));
        found = Some(server);
    }

    // A registration, a sign-in and a refresh.
    let clock = Arc::new(ManualClock::new(Timestamp::UNIX_EPOCH));
    let store = CredentialStore::simulated(&StorageLayout::under_home(home.path()));
    let endpoint = AuthorizedEndpoint::new(
        url,
        target.clone(),
        found.unwrap(),
        ClientMetadata::new("https://verona.example/client.json", "Verona").unwrap(),
        TokenStore::new(&store).with_clock(Arc::<ManualClock>::clone(&clock)),
        Vec::new(),
        |url| {
            approve(url);
            Ok(())
        },
    )
    .unwrap();
    let source = McpSource::connect(
        Endpoint::AuthorizedHttp(endpoint),
        Lifecycle::Discover,
        Duration::from_secs(12),
    )
    .await
    .unwrap();
    clock.advance(Duration::from_secs(7200));
    assert_eq!(source.list().await.unwrap()[0].name.as_str(), "probe");
    source.shutdown().await;
    vl::trace!("control");

    let log = std::fs::read_to_string(log).unwrap();
    // The log is complete, and has what `rmcp` logs about other work.
    for part in ["control", "\"target\":\"rmcp::"] {
        assert!(log.contains(part), "no {part} in {log}");
    }
    let leaks: Vec<_> = log.lines().filter(|l| l.contains("SENTINEL")).collect();
    assert!(leaks.is_empty(), "{leaks:#?}");
}
