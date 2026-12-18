//! Actual proxy traffic with loopback-only upstream connections (#239).

use super::*;
use crate::{NetworkRule, Sandbox};
use serde_json::json;
use std::path::Path;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};
use verona_exec::{local::LocalEnvironment, shell_tool::ShellTool};
use verona_tools::{
    context::{EnvironmentHandle, ToolContext, test_operation_id},
    tool::Tool,
};
use verona_types::PermissionMode;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path, query_param},
};

const DOMAIN: &str = "docs.example";

fn local(server: &MockServer) -> Proxy {
    let mut proxy = Proxy::new(DOMAIN, test_operation_id(1));
    proxy.fixture = Some(*server.address());
    proxy
}

async fn request(socket: &Path, line: &str, headers: &str) -> String {
    let mut client = UnixStream::connect(socket).await.unwrap();
    client
        .write_all(format!("{line} HTTP/1.1\r\n{headers}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut reply = String::new();
    client.read_to_string(&mut reply).await.unwrap();
    reply
}

#[tokio::test]
async fn forwards_only_a_bound_origin_form_request_and_discards_headers() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/check"))
        .and(query_param("value", "a b"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("fixture")
                .insert_header("set-cookie", "ignored"),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("HEAD"))
        .and(path("/header"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let mut worker = Shell::system();
    let service = local(&server)
        .open(test_operation_id(1), &mut worker)
        .unwrap();
    let socket = Path::new(worker.args.last().unwrap());
    assert!(socket.exists());
    let run = async {
        let response = request(
            socket,
            "GET /check?value=a%20b",
            "Host: DOCS.EXAMPLE\r\nX-Private: ignored\r\nCookie: ignored",
        )
        .await;
        assert!(
            response.starts_with("HTTP/1.1 200") && response.ends_with("fixture"),
            "{response}"
        );
        assert!(!response.contains("ignored"));
        let response = request(socket, "HEAD /header", "Host: docs.example").await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        for (line, headers) in [
            ("GET /", "Host: other.example"),
            ("GET /", "Host: sub.docs.example"),
            ("GET /", "Host: docs.example:443"),
            ("GET http://other.example/", "Host: docs.example"),
            ("GET //other.example/", "Host: docs.example"),
            ("POST /", "Host: docs.example"),
            ("CONNECT docs.example:443", "Host: docs.example"),
            ("GET /", "Host: docs.example\r\nContent-Length: 1"),
            ("GET /", "Host: docs.example\r\nUpgrade: websocket"),
            ("GET /", "Host: docs.example\r\nHost: other.example"),
        ] {
            let response = request(socket, line, headers).await;
            assert!(
                response.starts_with("HTTP/1.1 403"),
                "{line} {headers}: {response}"
            );
        }
        let incoming = server.received_requests().await.unwrap();
        assert_eq!(incoming.len(), 2);
        assert!(
            incoming
                .iter()
                .all(|r| !r.headers.contains_key("x-private") && !r.headers.contains_key("cookie"))
        );
    };
    tokio::select! {
        () = service => panic!("listener stopped"),
        () = run => {}
    }
    assert!(!socket.exists());
}

#[tokio::test]
async fn redirects_size_and_connection_limits_are_enforced_on_the_proxy() {
    let server = MockServer::start().await;
    Mock::given(path("/next"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/redirected"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/large"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'x'; LIMIT + 1]))
        .expect(1)
        .mount(&server)
        .await;
    let mut worker = Shell::system();
    let service = local(&server)
        .open(test_operation_id(1), &mut worker)
        .unwrap();
    let socket = Path::new(worker.args.last().unwrap());
    let run = async {
        for (url, code) in [("/next", 502), ("/large", 413)] {
            let reply = request(socket, &format!("GET {url}"), "Host: docs.example").await;
            assert!(reply.starts_with(&format!("HTTP/1.1 {code}")), "{reply}");
        }
        for _ in 2..CONNECTIONS {
            let reply = request(socket, "GET /", "Host: other.example").await;
            assert!(reply.starts_with("HTTP/1.1 403"));
        }
        let reply = request(socket, "GET /next", "Host: docs.example").await;
        assert!(reply.starts_with("HTTP/1.1 429"));
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    };
    tokio::select! {
        () = service => panic!("listener stopped"),
        () = run => {}
    }
}

#[tokio::test]
#[ignore = "requires the isolated verona-nono worker and curl"]
#[expect(
    clippy::disallowed_methods,
    reason = "VERONA_TEST_NONO names the sandbox worker for this opt-in test"
)]
async fn shell_reads_one_domain_and_cannot_switch_hosts() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/manual"))
        .respond_with(ResponseTemplate::new(200).set_body_string("from-the-fixture"))
        .expect(1)
        .mount(&server)
        .await;
    let workspace = tempfile::tempdir().unwrap();
    let worker = std::env::var_os("VERONA_TEST_NONO").unwrap();
    let mut sandbox = Sandbox::new(workspace.path(), Path::new(&worker)).unwrap();
    sandbox.network.insert(DOMAIN.into(), NetworkRule::Allow);
    let env = Arc::new(LocalEnvironment::new(workspace.path()).unwrap());
    let mut access = sandbox.bind_egress(
        env,
        PermissionMode::Default,
        DOMAIN,
        test_operation_id(1),
        None,
    );
    assert_eq!(access.egress.as_ref().unwrap().domain(), DOMAIN);
    // Only this test build permits a loopback HTTP origin.
    access.egress = Some(Arc::new(local(&server)));
    let context =
        ToolContext::new(test_operation_id(1)).with_environment(EnvironmentHandle::new(access));
    let tool = ShellTool::new().with_egress(true);
    let refused = tool
        .call(
            &context,
            json!({"command":"touch unexpected","egress":"other.example"}),
        )
        .await;
    assert!(refused.is_err());
    assert!(!workspace.path().join("unexpected").exists());
    let command = r#"
        curl -qfsS --unix-socket "$VERONA_PROXY" http://docs.example/manual || exit 1
        curl -qsS --unix-socket "$VERONA_PROXY" -w '%{http_code}' http://other.example/manual
    "#;
    let result = tool
        .call(&context, json!({"command":command,"egress":DOMAIN}))
        .await
        .unwrap();
    let value = result.structured.unwrap();
    assert_eq!(value["exit_code"], 0, "{value}");
    let output = value["output"].as_str().unwrap();
    assert!(
        output.contains("from-the-fixture") && output.ends_with("403"),
        "{value}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn the_proxy_cannot_be_moved_to_another_operation_or_used_twice() {
    let (one, other) = (test_operation_id(1), test_operation_id(2));
    let proxy = Proxy::new(DOMAIN, one);
    let mut worker = Shell::system();
    assert!(proxy.open(other, &mut worker).is_err());
    let listener = proxy.open(one, &mut worker).unwrap();
    let socket = std::path::PathBuf::from(worker.args.last().unwrap());
    assert!(socket.exists());
    assert!(proxy.clone().open(one, &mut worker).is_err());
    drop(listener);
    assert!(!socket.exists());
    assert!(proxy.open(one, &mut worker).is_err());
}
