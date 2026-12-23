//! No part of a server's URL past the port reaches an error (#1298).

use super::*;
use std::{collections::BTreeMap, net::SocketAddr};
use tokio::net::TcpListener;
use verona_commands::registry::mcp::PromptClient;

#[path = "../fixtures/http.rs"]
mod http;

/// The part of every URL here that an error must not show.
const PRIVATE: &str = "/mcp/PATH-SENTINEL?token=QUERY-SENTINEL";

fn endpoint(address: SocketAddr) -> Endpoint {
    let url = format!("http://{address}{PRIVATE}#FRAGMENT-SENTINEL");
    Endpoint::Http(url.parse().unwrap())
}

/// How the server fails a request after the handshake.
#[derive(Clone, Copy, Debug)]
enum Failure {
    /// Close the connection without an answer.
    Dropped,
    /// Announce an event stream and close the connection inside an event.
    TruncatedStream,
    /// Answer with this status line, header and body.
    Response(&'static str, &'static str, &'static str),
}

const PAGE: &str = "Cannot POST /mcp/PATH-SENTINEL?token=QUERY-SENTINEL";

/// Every failure, with the words that tell it from the others.
const FAILURES: [(Failure, &str); 6] = [
    (
        Failure::Dropped,
        "connection closed before message completed",
    ),
    (Failure::TruncatedStream, "closed"),
    (
        Failure::Response("404 Not Found", "Content-Type: text/html", PAGE),
        "HTTP 404 Not Found",
    ),
    (
        Failure::Response(
            "307 Temporary Redirect",
            "Location: /mcp/PATH-SENTINEL/?token=QUERY-SENTINEL",
            PAGE,
        ),
        "HTTP 307 Temporary Redirect",
    ),
    (
        Failure::Response("200 OK", "Content-Type: application/json", PAGE),
        "the body is not a JSON-RPC message",
    ),
    (
        Failure::Response(
            "401 Unauthorized",
            "WWW-Authenticate: Bearer resource_metadata=\"/mcp/PATH-SENTINEL\"",
            PAGE,
        ),
        "Auth required",
    ),
];

/// Answer `server/discover` if `starts`, and fail every other request.
async fn server(failure: Failure, starts: bool) -> SocketAddr {
    http::serve(move |request| {
        if starts && request["method"] == "server/discover" {
            let result = json!({
                "resultType":"complete", "supportedVersions":["2026-07-28"],
                "capabilities":{"tools":{}, "resources":{}, "prompts":{}},
                "ttlMs":0, "cacheScope":"private"
            });
            return Some(http::result(request, &result, ""));
        }
        match failure {
            Failure::Dropped => None,
            Failure::TruncatedStream => Some(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                 Content-Length: 999\r\n\r\ndata: {"
                    .into(),
            ),
            Failure::Response(status, header, body) => Some(http::response(status, header, body)),
        }
    })
    .await
}

#[track_caller]
fn assert_private(text: &str) {
    for part in ["SENTINEL", "token", "/mcp"] {
        assert!(!text.contains(part), "{text}");
    }
}

#[tokio::test]
async fn a_server_that_refuses_the_connection_is_named_by_scheme_host_and_port() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    for mode in [Lifecycle::Auto, Lifecycle::Discover, Lifecycle::Initialize] {
        let error = McpSource::connect(endpoint(address), mode, LIMIT)
            .await
            .unwrap_err();
        let text = error.to_string();
        assert!(text.contains(&format!("http://{address}/")), "{text}");
        assert!(text.contains("Connection refused"), "{text}");
        assert_private(&format!("{text} {error:?}"));
    }
}

#[tokio::test]
async fn a_failed_start_says_what_went_wrong_and_not_where() {
    for (failure, expected) in FAILURES {
        let address = server(failure, false).await;
        for mode in [Lifecycle::Auto, Lifecycle::Discover, Lifecycle::Initialize] {
            let error = McpSource::connect(endpoint(address), mode, LIMIT)
                .await
                .unwrap_err();
            let text = format!("{error} {error:?}");
            assert!(text.contains(expected), "{failure:?} {mode:?}: {text}");
            assert_private(&text);
        }
    }
}

#[tokio::test]
async fn a_failed_request_says_what_went_wrong_and_not_where() {
    for (failure, expected) in FAILURES {
        let address = server(failure, true).await;
        let source = McpSource::connect(endpoint(address), Lifecycle::Discover, LIMIT)
            .await
            .unwrap();
        assert_private(&format!("{source:?}"));
        let call = async |name, arguments| {
            source
                .call(name, &ToolContext::new(test_operation_id(1)), arguments)
                .await
                .unwrap_err()
        };
        for error in [
            source.list().await.unwrap_err(),
            call("probe", json!({})).await,
        ] {
            let text = format!("{error} {error:?}");
            assert!(text.contains(expected), "{failure:?}: {text}");
            assert_private(&text);
        }
        // These say only that the transport failed.
        for text in [
            call("verona_list_resources", json!({})).await.to_string(),
            call("verona_read_resource", json!({"uri":"notes://today"}))
                .await
                .to_string(),
            source.list_prompts().await.unwrap_err().to_string(),
            source
                .get("greet", BTreeMap::new())
                .await
                .unwrap_err()
                .to_string(),
        ] {
            assert_private(&text);
        }
        source.shutdown().await;
    }
}
