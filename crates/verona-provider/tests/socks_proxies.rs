//! Requests through the SOCKS proxy that a proxy variable names (#1504).
//!
//! Each case runs in a child process, because a test must not change its own
//! environment. Every server is on loopback. The proxy sends each connection
//! to the test's server, whatever it was asked for, so `verona.invalid` needs
//! no name server.

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the test reruns itself with the proxy variables in the child's environment"
)]

use std::env;
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use http::{HeaderMap, Method};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpSocket};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use verona_provider::http::{HttpClient, HttpConfig, ProxyConfig};
use verona_provider::ws::WsClient;
use verona_testkit::socks::{Asked, Host, SocksProxy};
use verona_types::error::ErrorChain;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

/// In the child: the URL to send a request to, and a part of the error that it
/// should end with. An empty text means that the request gets an answer.
const TARGET: &str = "VERONA_TEST_SOCKS_TARGET";
const FAILURE: &str = "VERONA_TEST_SOCKS_FAILURE";

const USER: &str = "synthetic-user";
const PASSWORD: &str = "synthetic@password";
/// Both as they stand in a variable.
const LOGIN: &str = "synthetic-user:synthetic%40password";

/// A name that no name server knows (RFC 6761).
const UNKNOWN: &str = "verona.invalid";

/// Runs the test `name` again as a child with one proxy variable.
async fn rerun(name: &str, target: &str, failure: &str, variable: &str, value: &str) {
    let child = Command::new(env::current_exe().expect("test executable"))
        .args(["--exact", name])
        .env_clear()
        .env(TARGET, target)
        .env(FAILURE, failure)
        .env(variable, value)
        .output()
        .await
        .expect("run the child");
    let output = [child.stdout, child.stderr].concat();
    let output = String::from_utf8_lossy(&output);
    // Checked first, so that no failure prints a value.
    assert!(!output.contains("synthetic"), "{variable} shows its value");
    assert!(child.status.success(), "{variable}: {output}");
    assert!(output.contains("1 passed"), "{variable}: {output}");
}

/// Sends the request of [`rerun`]. Returns whether this process is the child.
async fn is_child() -> bool {
    let Ok(target) = env::var(TARGET) else {
        return false;
    };
    let failure = env::var(FAILURE).expect("the expected failure");
    assert_eq!(ProxyConfig::Environment.check(), Ok(()));
    let client = HttpClient::new(HttpConfig::default()).expect("a client");
    let sent = client.send(client.request(Method::GET, &target)).await;
    // The WebSocket client takes the same way. The server has no WebSocket, so
    // this one always fails.
    let socket = WsClient::new(HttpConfig::default()).expect("a client");
    let url = target.replacen("http", "ws", 1).parse().expect("a URL");
    let refused = socket
        .send(url, HeaderMap::new(), "{}".into(), CancellationToken::new())
        .await
        .expect_err("no WebSocket");
    let chain = sent.as_ref().map_or_else(
        |error| ErrorChain::new(error).to_string(),
        |_| String::new(),
    );
    let shown = format!("{chain} {sent:?} {refused} {refused:?} {client:?}");
    // Checked first, so that no failure prints a value.
    assert!(!shown.contains("synthetic"), "a text shows the value");
    assert_eq!(sent.is_ok(), failure.is_empty(), "{chain}");
    assert!(chain.contains(&failure), "{chain}");
    true
}

async fn server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    server
}

async fn requests(server: &MockServer) -> usize {
    server.received_requests().await.expect("recorded").len()
}

/// The address that a client uses for `localhost` if it looks the name up.
async fn localhost() -> IpAddr {
    let mut found = tokio::net::lookup_host(("localhost", 0)).await.unwrap();
    found.next().expect("an address").ip()
}

#[tokio::test]
async fn each_scheme_reaches_the_server_and_only_two_leave_the_name_to_the_proxy() {
    const NAME: &str = "each_scheme_reaches_the_server_and_only_two_leave_the_name_to_the_proxy";
    if is_child().await {
        return;
    }
    let looked_up = localhost().await;
    let unknown = || Host::Name(UNKNOWN.to_owned());
    let literal = Host::Address(Ipv4Addr::LOCALHOST.into());
    let cases = [
        // The client looks the name up.
        (
            "HTTP_PROXY",
            "socks5",
            "localhost",
            Host::Address(looked_up),
        ),
        ("ALL_PROXY", "socks4", "localhost", Host::Address(looked_up)),
        // The proxy does. The client could not.
        ("HTTP_PROXY", "socks5h", UNKNOWN, unknown()),
        ("http_proxy", "socks4a", UNKNOWN, unknown()),
        (
            "all_proxy",
            "socks5h",
            "localhost",
            Host::Name("localhost".to_owned()),
        ),
        // There is no name to look up.
        ("HTTP_PROXY", "socks5", "127.0.0.1", literal.clone()),
        ("HTTP_PROXY", "socks5h", "127.0.0.1", literal.clone()),
        ("HTTP_PROXY", "socks4", "127.0.0.1", literal.clone()),
        ("HTTP_PROXY", "socks4a", "127.0.0.1", literal),
    ];
    for (variable, scheme, host, asked) in cases {
        let server = server().await;
        let port = server.address().port();
        let login = Some((USER, PASSWORD));
        let mut proxy = SocksProxy::start(*server.address(), login).await.unwrap();
        let version = if scheme.starts_with("socks4") { 4 } else { 5 };
        // SOCKS4 has no IPv6, and the client tries only the first address.
        let no_way = version == 4 && matches!(asked, Host::Address(IpAddr::V6(_)));
        let failure = if no_way { "IPV6 is not supported" } else { "" };
        let value = format!("{scheme}://{LOGIN}@{}", proxy.address());
        let target = format!("http://{host}:{port}");
        rerun(NAME, &target, failure, variable, &value).await;

        let asked = Asked {
            version,
            host: asked,
            port,
        };
        // One request of each client.
        let expected = if no_way { vec![] } else { vec![asked; 2] };
        assert_eq!(proxy.taken(), expected, "{scheme} {host}");
        assert_eq!(requests(&server).await, expected.len(), "{scheme} {host}");
    }
}

#[tokio::test]
async fn a_request_goes_nowhere_if_the_proxy_does_not_take_it() {
    const NAME: &str = "a_request_goes_nowhere_if_the_proxy_does_not_take_it";
    if is_child().await {
        return;
    }
    let server = server().await;
    let start = async |login| SocksProxy::start(*server.address(), login).await.unwrap();
    let mut other_login = start(Some((USER, "another"))).await;
    let mut no_login = start(None).await;
    // It is bound for the whole test and never listens, so it refuses each
    // connection and no other server can get its port.
    let closed = TcpSocket::new_v4().unwrap();
    closed.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let closed = (closed.local_addr().unwrap(), closed);
    for (address, failure) in [
        (other_login.address(), "credentials not accepted"),
        (no_login.address(), "SOCKS error: "),
        (closed.0, "failed to create underlying connection"),
    ] {
        let value = format!("socks5h://{LOGIN}@{address}");
        // The client could reach the server without the proxy.
        rerun(NAME, &server.uri(), failure, "HTTP_PROXY", &value).await;
    }
    assert_eq!(other_login.taken(), []);
    assert_eq!(no_login.taken(), []);
    assert_eq!(requests(&server).await, 0);
}

#[tokio::test]
async fn an_https_request_is_encrypted_for_the_server_behind_the_proxy() {
    const NAME: &str = "an_https_request_is_encrypted_for_the_server_behind_the_proxy";
    if is_child().await {
        return;
    }
    // It reads what a client sends first, and ends the connection.
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut proxy = SocksProxy::start(server.local_addr().unwrap(), None)
        .await
        .unwrap();
    let first_bytes = async {
        let (mut client, _) = server.accept().await.expect("a connection");
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") && !holds(&bytes, UNKNOWN) {
            assert_ne!(client.read_buf(&mut bytes).await.unwrap(), 0);
        }
        // Ended here, or the client would wait for its connect timeout.
        drop(client);
        // The WebSocket client's connection.
        drop(server.accept().await.expect("a connection"));
        bytes
    };
    let value = format!("socks5h://{}", proxy.address());
    let target = format!("https://{UNKNOWN}/");
    let ((), bytes) = tokio::join!(
        rerun(
            NAME,
            &target,
            "error sending request",
            "HTTPS_PROXY",
            &value
        ),
        tokio::time::timeout(Duration::from_mins(1), first_bytes),
    );
    let bytes = bytes.expect("both connections in time");
    // A TLS handshake record, with the server's name in its first message.
    assert_eq!(bytes[0], 22);
    assert!(holds(&bytes, UNKNOWN));
    let asked = Asked {
        version: 5,
        host: Host::Name(UNKNOWN.to_owned()),
        port: 443,
    };
    assert_eq!(proxy.taken(), [asked.clone(), asked]);
}

fn holds(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|part| part == text.as_bytes())
}
