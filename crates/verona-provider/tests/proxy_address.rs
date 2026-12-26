//! What a client does with the proxy address in its configuration.
//!
//! The address can hold a password. Every server is on loopback, and
//! `verona.invalid` is a name that only a proxy can take (RFC 6761).

#![cfg(test)]

use std::net::Ipv4Addr;

use http::{HeaderMap, Method};
use tokio::net::TcpSocket;
use tokio_util::sync::CancellationToken;
use verona_provider::http::{HttpClient, HttpConfig, HttpError, ProxyConfig};
use verona_provider::retry::Retryable;
use verona_provider::ws::WsClient;
use verona_testkit::socks::SocksProxy;
use verona_types::error::ErrorChain;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

const TARGET: &str = "http://verona.invalid/";

const USER: &str = "user";
const PASSWORD: &str = "synthetic@fixture";
/// Both in a `Proxy-Authorization` header.
const LOGIN: &str = "Basic dXNlcjpzeW50aGV0aWNAZml4dHVyZQ==";

fn through(address: &str) -> HttpConfig {
    HttpConfig {
        proxy: ProxyConfig::Url(address.into()),
        ..HttpConfig::default()
    }
}

#[cfg(feature = "blocking")]
fn blocking(address: &str) -> Result<verona_provider::http::BlockingHttpClient, HttpError> {
    verona_provider::http::BlockingHttpClient::new(
        through(address),
        reqwest::redirect::Policy::none(),
        std::time::Duration::from_secs(5),
    )
}

/// Fails if `shown` has a part of the password. The number of the case stands
/// for the address, which no failure shows.
fn assert_hidden(case: usize, shown: &str) {
    for part in ["synthetic", "fixture", "zeW50aGV0aWNA"] {
        assert!(!shown.contains(part), "case {case} shows a part of it");
    }
}

fn assert_refused(case: usize, error: &HttpError) {
    assert_hidden(case, &format!("{} {error:?}", ErrorChain::new(error)));
    assert!(matches!(error, HttpError::ProxyAddress), "case {case}");
    assert!(!error.is_retryable());
}

#[test]
fn an_address_that_cannot_be_read_is_refused_without_a_part_of_it() {
    for (case, address) in [
        "",
        "http://",
        "http://[synthetic",
        "http://synthetic fixture",
        "http://user:synthetic-fixture@127.0.0.1:99999",
        "user:synthetic-fixture@127.0.0.1:99999",
        "socks5:user:synthetic-fixture@127.0.0.1:99999",
        // The client has no such scheme, and would go on without the proxy.
        "socks9://user:synthetic-fixture@127.0.0.1:1",
        "ftp://user:synthetic-fixture@127.0.0.1:1",
        // A character in the password that must be percent-encoded.
        "http://user:synthetic/fixture@127.0.0.1:1",
        "user:synthetic/fixture@127.0.0.1:1",
        "http://user:1/synthetic@127.0.0.1:1",
        "http://user:1?synthetic@127.0.0.1:1",
        "http://user:1#synthetic@127.0.0.1:1",
        "http://user:1\\synthetic@127.0.0.1:1",
        "http://synthetic/fixture@127.0.0.1:1",
        "user:1/synthetic@127.0.0.1:1",
        "socks5h://synthetic:1/fixture@127.0.0.1:1",
        // The scheme has one slash.
        "socks5:/user:synthetic@127.0.0.1:1",
        // The URL parser resolves `..`, which drops the last `@` here.
        "http://synthetic/fixture@127.0.0.1:1/..",
        "http://user@synthetic:1/fixture@127.0.0.1:1/..",
        "synthetic:1/fixture@127.0.0.1:1/a/%2e%2e/..",
        "socks5h://synthetic/fixture@127.0.0.1:1/..",
    ]
    .into_iter()
    .enumerate()
    {
        assert_hidden(case, &format!("{:?}", through(address)));
        let Err(error) = HttpClient::new(through(address)) else {
            panic!("case {case} gives a client");
        };
        assert_refused(case, &error);
        let Err(error) = WsClient::new(through(address)) else {
            panic!("case {case} gives a client");
        };
        assert_refused(case, &error);
        #[cfg(feature = "blocking")]
        {
            let Err(error) = blocking(address) else {
                panic!("case {case} gives a client");
            };
            assert_refused(case, &error);
        }
    }
}

#[test]
fn the_debug_text_of_a_client_does_not_show_the_password() {
    let address = "http://user:synthetic-fixture@127.0.0.1:1";
    let client = HttpClient::new(through(address)).expect("a client");
    let shown = format!("{client:?}");
    assert_hidden(0, &shown);
    // `reqwest` shows the proxy that it found in the address.
    assert!(shown.contains("http://127.0.0.1:1/"), "{shown}");
    #[cfg(feature = "blocking")]
    assert_hidden(1, &format!("{:?}", blocking(address).expect("a client")));
}

#[test]
fn the_message_says_what_to_correct() {
    let error = HttpClient::new(through("http://")).expect_err("a refusal");
    assert_eq!(
        ErrorChain::new(&error).to_string(),
        "cannot read the proxy address in the HTTP client's configuration; use an address \
         such as http://proxy.example:3128, with `/`, `?` and `#` percent-encoded in a user \
         name or password"
    );
}

#[tokio::test]
async fn an_http_proxy_gets_the_user_name_and_password() {
    let proxy = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .mount(&proxy)
        .await;
    let place = proxy.address();
    for (case, address) in [
        format!("http://{USER}:synthetic%40fixture@{place}"),
        format!("http://{USER}:synthetic%40fixture@{place}/path?query"),
        format!("{USER}:synthetic%40fixture@{place}"),
        // Read from the last `@`, so this one needs no encoding here.
        format!("http://{USER}:{PASSWORD}@{place}"),
    ]
    .into_iter()
    .enumerate()
    {
        let client = HttpClient::new(through(&address)).expect("a client");
        let answer = client.send(client.request(Method::GET, TARGET)).await;
        assert_hidden(case, &format!("{client:?} {answer:?}"));
        answer.expect("an answer");
        let requests = proxy.received_requests().await.expect("recorded");
        assert_eq!(requests.len(), case + 1);
        let request = requests.last().expect("a request");
        assert_eq!(request.url.as_str(), TARGET);
        let login = request.headers.get("proxy-authorization");
        // Not `assert_eq`, which would show the password.
        assert!(
            login.is_some_and(|login| login == LOGIN),
            "case {case} has another login"
        );
    }
}

#[tokio::test]
async fn a_socks_proxy_gets_the_user_name_and_password_and_no_failure_shows_them() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let start = async |login| SocksProxy::start(*server.address(), login).await.unwrap();
    let mut same_login = start(Some((USER, PASSWORD))).await;
    let mut other_login = start(Some((USER, "another"))).await;
    // It is bound for the whole test and never listens, so it refuses each
    // connection and no other server can get its port.
    let closed = TcpSocket::new_v4().unwrap();
    closed.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    for (case, (scheme, address, failure)) in [
        ("socks5h", same_login.address(), None),
        (
            "socks5h",
            other_login.address(),
            Some("credentials not accepted"),
        ),
        (
            "http",
            closed.local_addr().unwrap(),
            Some("could not connect"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let config = through(&format!("{scheme}://{USER}:synthetic%40fixture@{address}"));
        let client = HttpClient::new(config.clone()).expect("a client");
        let sent = client.send(client.request(Method::GET, TARGET)).await;
        // The server has no WebSocket, so this one always fails.
        let refused = WsClient::new(config)
            .expect("a client")
            .send(
                "ws://verona.invalid/".parse().expect("a URL"),
                HeaderMap::new(),
                "{}".into(),
                CancellationToken::new(),
            )
            .await
            .expect_err("no WebSocket");
        let chain = sent.as_ref().map_or_else(
            |error| ErrorChain::new(error).to_string(),
            |_| String::new(),
        );
        assert_hidden(
            case,
            &format!("{chain} {sent:?} {refused} {refused:?} {client:?}"),
        );
        match failure {
            None => assert!(sent.is_ok(), "case {case}: {chain}"),
            Some(failure) => assert!(chain.contains(failure), "case {case}: {chain}"),
        }
    }
    assert_eq!(same_login.taken().len(), 2);
    assert_eq!(other_login.taken(), []);
}
