//! What a client does with the proxy variables of its process (#1497).
//!
//! Each case runs in a child process, because a test must not change its own
//! environment. Every server is on loopback.

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the test reruns itself with the proxy variables in the child's environment, and compares the client with a bare reqwest client"
)]

use std::env;

use http::{HeaderMap, Method};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use verona_provider::error::ProviderError;
use verona_provider::http::{HttpClient, HttpConfig, HttpError, ProxyConfig};
use verona_provider::retry::Retryable;
use verona_provider::ws::WsClient;
use verona_types::error::ErrorChain;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

/// In the child: the URL to send a request to, and the message that the client
/// should refuse it with. An empty message means that it should send it.
const TARGET: &str = "VERONA_TEST_PROXY_TARGET";
const REFUSAL: &str = "VERONA_TEST_PROXY_REFUSAL";

/// The path that the child asks for with a client that ignores the variables.
const DIRECT: &str = "/direct";
/// The path that the child asks for with a client that Verona did not build.
const BARE: &str = "/bare";

/// Where the request of a case goes.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    Proxied,
    Direct,
    /// Nowhere. The error names these variables.
    Refused(&'static str),
}

use Way::{Direct, Proxied, Refused};

/// `PROXY` stands for a loopback proxy, with a user name and a password.
const PROXY: &str = "PROXY";
const BAD: &str = "socks9://user:synthetic-password@127.0.0.1:1";

/// The variables of each case, and the way of a request to an `http` URL.
const CASES: &[(&[(&str, &str)], Way)] = &[
    (&[], Direct),
    (&[("HTTP_PROXY", PROXY)], Proxied),
    (&[("http_proxy", PROXY)], Proxied),
    (&[("ALL_PROXY", PROXY)], Proxied),
    (&[("all_proxy", PROXY)], Proxied),
    (&[("HTTPS_PROXY", PROXY)], Direct),
    (&[("HTTP_PROXY", "")], Direct),
    (&[("HTTP_PROXY", ""), ("http_proxy", PROXY)], Direct),
    (&[("HTTP_PROXY", ""), ("ALL_PROXY", PROXY)], Proxied),
    (&[("HTTP_PROXY", PROXY), ("http_proxy", BAD)], Proxied),
    (&[("HTTP_PROXY", PROXY), ("NO_PROXY", "127.0.0.1")], Direct),
    (
        &[
            ("HTTP_PROXY", PROXY),
            ("HTTPS_PROXY", PROXY),
            ("ALL_PROXY", BAD),
        ],
        Proxied,
    ),
    (&[("REQUEST_METHOD", "GET"), ("HTTP_PROXY", BAD)], Direct),
    (&[("HTTP_PROXY", BAD)], Refused("`HTTP_PROXY`")),
    (&[("http_proxy", BAD)], Refused("`http_proxy`")),
    (&[("ALL_PROXY", BAD)], Refused("`ALL_PROXY`")),
    (&[("all_proxy", BAD)], Refused("`all_proxy`")),
    (&[("HTTPS_PROXY", BAD)], Refused("`HTTPS_PROXY`")),
    (&[("https_proxy", BAD)], Refused("`https_proxy`")),
    (
        &[("HTTPS_PROXY", "http://[synthetic-password")],
        Refused("`HTTPS_PROXY`"),
    ),
    // The `@` in the password is not percent-encoded (#1504), so `reqwest`
    // would take the end of the password into the proxy's address.
    (
        &[("HTTPS_PROXY", "http://user:password@synthetic@127.0.0.1:1")],
        Refused("`HTTPS_PROXY`"),
    ),
    (
        &[("HTTP_PROXY", BAD), ("http_proxy", PROXY)],
        Refused("`HTTP_PROXY`"),
    ),
    (
        &[("HTTP_PROXY", BAD), ("ALL_PROXY", PROXY)],
        Refused("`HTTP_PROXY`"),
    ),
    (
        &[("HTTP_PROXY", BAD), ("ALL_PROXY", BAD)],
        Refused("`HTTP_PROXY` or `ALL_PROXY`"),
    ),
];

async fn server() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    server
}

/// The paths of the requests that `server` got since the last call.
async fn taken(server: &MockServer) -> Vec<String> {
    let requests = server.received_requests().await.expect("recorded");
    let paths = requests.iter().map(|request| request.url.path().to_owned());
    let paths = paths.collect();
    server.reset().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .mount(server)
        .await;
    paths
}

#[tokio::test]
async fn a_request_never_goes_past_a_proxy_whose_address_cannot_be_read() {
    if let Ok(target) = env::var(TARGET) {
        return child(&target, &env::var(REFUSAL).expect("the expected message")).await;
    }
    let (target, proxy) = (server().await, server().await);
    let address = format!("http://user:synthetic-password@{}", proxy.address());
    for (variables, way) in CASES {
        let refusal = match way {
            Refused(names) => format!(
                "cannot read a proxy address in {names}; correct the value or unset the variable"
            ),
            Proxied | Direct => String::new(),
        };
        let variables = variables
            .iter()
            .map(|(name, value)| (*name, value.replace(PROXY, &address)));
        let child = Command::new(env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "a_request_never_goes_past_a_proxy_whose_address_cannot_be_read",
            ])
            .env_clear()
            .env(TARGET, target.uri())
            .env(REFUSAL, refusal)
            .envs(variables)
            .output()
            .await
            .expect("run the child");
        let output = [child.stdout, child.stderr].concat();
        let output = String::from_utf8_lossy(&output);
        // Checked first, so that no failure prints a value.
        assert!(!output.contains("synthetic"), "{way:?} shows a value");
        assert!(child.status.success(), "{way:?}: {output}");
        assert!(output.contains("1 passed"), "{way:?}: {output}");
        let (to_target, to_proxy) = (taken(&target).await, taken(&proxy).await);
        match way {
            Proxied => assert_eq!((to_target, to_proxy), (vec![], vec!["/".into()])),
            Direct => assert_eq!((to_target, to_proxy), (vec!["/".into()], vec![])),
            // The bare client's request can go through another variable's proxy.
            Refused(_) => {
                let mut paths = [to_target, to_proxy].concat();
                paths.sort();
                assert_eq!(paths, [BARE, DIRECT], "{way:?}");
            }
        }
    }
}

async fn child(target: &str, refusal: &str) {
    let client = HttpClient::new(HttpConfig::default()).expect("a client");
    let sent = client.send(client.request(Method::GET, target)).await;
    if refusal.is_empty() {
        assert_eq!(ProxyConfig::Environment.check(), Ok(()));
        sent.expect("an answer");
        return;
    }

    // Without Verona's check, the same request goes out with no word about the
    // variable.
    reqwest::Client::new()
        .get(format!("{target}{BARE}"))
        .send()
        .await
        .expect("an answer");

    let error = sent.expect_err("a refusal");
    assert!(matches!(error, HttpError::Proxy(_)));
    assert!(!error.is_retryable());
    assert_eq!(ErrorChain::new(&error).to_string(), refusal);
    assert!(!format!("{error:?} {client:?}").contains("synthetic"));
    let checked = ProxyConfig::Environment.check().expect_err("a refusal");
    assert_eq!(checked.to_string(), refusal);

    // The model never sees the difference between the two transports.
    let as_provider = ProviderError::from_http(error, |_| panic!("no response"), |_| String::new());
    let socket = WsClient::new(HttpConfig::default()).expect("a client");
    let url = target.replace("http://", "ws://").parse().expect("a URL");
    let refused = socket
        .send(url, HeaderMap::new(), "{}".into(), CancellationToken::new())
        .await
        .expect_err("a refusal");
    assert_eq!(refused, as_provider);
    assert_eq!(refused.to_string(), format!("invalid request: {refusal}"));
    assert!(!refused.is_retryable());

    #[cfg(feature = "blocking")]
    {
        use verona_provider::http::{BlockingHttpClient, proxy::ProxyVariableError};

        let url = target.to_owned();
        let error = tokio::task::spawn_blocking(move || {
            let limit = std::time::Duration::from_secs(5);
            let redirects = reqwest::redirect::Policy::none();
            BlockingHttpClient::new(HttpConfig::default(), redirects, limit)
                .expect("a client")
                .request(Method::GET, url)
                .send()
                .expect_err("a refusal")
        })
        .await
        .expect("the blocking request");
        assert_eq!(ProxyVariableError::find(&error), Some(&checked));
    }

    // A client that ignores the variables on purpose still connects.
    let direct = HttpClient::new(HttpConfig {
        proxy: ProxyConfig::Disabled,
        ..HttpConfig::default()
    })
    .expect("a client");
    let url = format!("{target}{DIRECT}");
    direct
        .send(direct.request(Method::GET, url))
        .await
        .expect("an answer");
}
