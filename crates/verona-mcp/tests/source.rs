//! Real child processes and loopback HTTP exercise both MCP protocol eras (#206, #648).

#![cfg(test)]

#[path = "source/elicitation.rs"]
mod elicitation;
#[path = "source/private_url.rs"]
mod private_url;
#[path = "source/resources.rs"]
mod resources;

use serde_json::{Value, json};
use std::{
    error::Error,
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use verona_mcp::{Endpoint, Health, Lifecycle, McpSource};
use verona_testkit::checkout::{config_root, python};
use verona_tools::{
    context::{ToolContext, test_operation_id},
    registry::{ToolOrigin, ToolRegistry},
    result::ToolError,
    source::{SourceError, SourceTrust, ToolSource},
};
use verona_types::{error::ErrorChain, escape::Escaped};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{header, method, path},
};

const LIMIT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn metadata_uses_remote_hints_only_for_host_trusted_sources() {
    use verona_tools::meta::ToolMeta;
    let dir = tempfile::tempdir().unwrap();
    let source = Arc::new(
        McpSource::connect(stdio(dir.path(), "modern"), Lifecycle::Discover, LIMIT)
            .await
            .unwrap(),
    );
    for (trust, expected) in [
        (SourceTrust::Trusted, ToolMeta::read_only()),
        (SourceTrust::Untrusted, ToolMeta::conservative()),
    ] {
        let mut registry = ToolRegistry::new();
        let origin = ToolOrigin::mcp("fixture".parse().unwrap());
        registry
            .attach_source(origin.clone(), trust, Arc::<McpSource>::clone(&source))
            .await
            .unwrap();
        assert_eq!(
            *registry
                .get(origin.qualify("echo").as_str())
                .unwrap()
                .meta(),
            expected
        );
        assert_eq!(
            *registry
                .get(origin.qualify("crash").as_str())
                .unwrap()
                .meta(),
            ToolMeta::conservative()
        );
    }
    source.shutdown().await;
}

fn stdio(dir: &Path, era: &str) -> Endpoint {
    stdio_fixture(dir, "server.py", era)
}

fn stdio_fixture(dir: &Path, file: &str, mode: &str) -> Endpoint {
    let script = PathBuf::from(verona_testkit::package_path!("tests/fixtures")).join(file);
    Endpoint::Stdio {
        program: python().into(),
        args: vec![script.into(), OsString::from(mode)],
        cwd: dir.into(),
        secrets: verona_credentials::environment::SecretEnvironment::default(),
    }
}

async fn wait_file(path: &Path) -> String {
    timeout(LIMIT, async {
        loop {
            if let Ok(data) = tokio::fs::read_to_string(path).await
                && !data.is_empty()
            {
                return data;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("fixture should have recorded the request before the deadline")
}

/// A stdio server that starts a background job before it serves. The job adds
/// a line to `alive` every 50 milliseconds, for at least 30 seconds.
#[cfg(unix)]
fn stdio_with_grandchild(dir: &Path) -> Endpoint {
    let script = PathBuf::from(verona_testkit::package_path!("tests/fixtures/server.py"));
    Endpoint::Stdio {
        program: "/bin/sh".into(),
        // `exec` replaces the shell, so the job becomes a child of the server.
        args: vec![
            "-c".into(),
            r#"(for _ in $(seq 600); do echo >> alive; sleep 0.05; done) </dev/null >/dev/null 2>&1 & exec "$1" "$0" modern"#.into(),
            script.into(),
            python().into(),
        ],
        cwd: dir.into(),
        secrets: verona_credentials::environment::SecretEnvironment::default(),
    }
}

/// Start [`stdio_with_grandchild`], stop the source with `stop`, and check
/// that the server's background job did not outlive it.
#[cfg(unix)]
async fn assert_stopping_kills_the_server_tree<F: Future<Output = ()>>(
    stop: impl FnOnce(McpSource) -> F,
) {
    let dir = tempfile::tempdir().expect("create a scratch directory");
    let source = McpSource::connect(
        stdio_with_grandchild(dir.path()),
        Lifecycle::Discover,
        LIMIT,
    )
    .await
    .expect("start the server");
    let alive = dir.path().join("alive");
    wait_file(&alive).await;
    stop(source).await;
    // A dropped source stops its server a little later, so wait for the job to
    // fall silent. No guess of how long that takes is right on every machine.
    timeout(LIMIT, async {
        let mut before = 0;
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let now = std::fs::metadata(&alive).expect("the job wrote it").len();
            if now == before {
                break;
            }
            before = now;
        }
    })
    .await
    .expect("the server's background job outlived the source");
}

#[cfg(unix)]
#[tokio::test]
async fn dropping_a_stdio_source_kills_the_servers_process_tree() {
    assert_stopping_kills_the_server_tree(|source| async move { drop(source) }).await;
}

#[cfg(unix)]
#[tokio::test]
async fn shutting_down_a_stdio_source_kills_the_servers_process_tree() {
    assert_stopping_kills_the_server_tree(|source| async move { source.shutdown().await }).await;
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test awaits the call it cancels"
)]
async fn legacy_source_lists_pages_calls_notifies_cancels_and_reconnects_after_exit() {
    let dir = tempfile::tempdir().unwrap();
    let source = Arc::new(
        McpSource::connect(stdio(dir.path(), "legacy"), Lifecycle::Auto, LIMIT)
            .await
            .unwrap(),
    );
    let origin = ToolOrigin::mcp("fixture".parse().unwrap());
    let mut registry = ToolRegistry::new();
    registry
        .attach_source(
            origin.clone(),
            SourceTrust::Untrusted,
            Arc::<McpSource>::clone(&source),
        )
        .await
        .unwrap();
    let echo = registry
        .try_call(
            origin.qualify("echo").as_str(),
            &ToolContext::new(test_operation_id(1)),
            json!({"value":5}),
        )
        .await
        .unwrap();
    assert_eq!(echo.structured, Some(json!({"value":5})));
    assert_eq!(echo.joined_text(), "from fixture");
    assert_eq!(echo.mcp_tool.as_deref(), Some("echo"));
    assert!(registry.contains(origin.qualify("crash").as_str()));
    let mut changes = source.subscribe().unwrap();
    source
        .call("change", &ToolContext::new(test_operation_id(1)), json!({}))
        .await
        .unwrap();
    timeout(LIMIT, changes.changed()).await.unwrap().unwrap();
    let cancel = CancellationToken::new();
    let pending = {
        let source = Arc::clone(&source);
        let ctx = ToolContext::new(test_operation_id(1)).with_cancellation(cancel.clone());
        tokio::spawn(async move { source.call("hold", &ctx, json!({})).await })
    };
    let expected = wait_file(&dir.path().join("waiting")).await;
    cancel.cancel();
    assert!(matches!(pending.await.unwrap(), Err(ToolError::Cancelled)));
    assert_eq!(wait_file(&dir.path().join("cancelled")).await, expected);
    assert!(
        source
            .call("crash", &ToolContext::new(test_operation_id(1)), json!({}))
            .await
            .is_err()
    );
    timeout(LIMIT, async {
        while source.health().await == Health::Connected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(source.list().await.unwrap().len(), 4);
    assert_eq!(source.health().await, Health::Connected);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("starts"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("crashes"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    source.shutdown().await;
    assert_eq!(source.health().await, Health::Stopped);
    assert!(source.list().await.is_err());
    assert!(changes.has_changed().is_err());
}

#[tokio::test]
async fn explicit_initialize_and_discover_use_the_selected_handshake_on_restart() {
    for (era, mode, handshake) in [
        ("legacy", Lifecycle::Initialize, "initialize"),
        ("modern", Lifecycle::Discover, "server/discover"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = McpSource::connect(stdio(dir.path(), era), mode, LIMIT)
            .await
            .unwrap();
        source.restart().await.unwrap();
        let started = std::fs::read_to_string(dir.path().join("methods")).unwrap();
        assert_eq!(started.lines().filter(|s| *s == handshake).count(), 2);
        source.shutdown().await;
        assert!(source.restart().await.is_err());
    }
}

#[tokio::test]
async fn modern_subscriptions_invalidate_the_catalogue_and_unresponsive_startup_times_out() {
    let dir = tempfile::tempdir().unwrap();
    let source = McpSource::connect(stdio(dir.path(), "subscribe"), Lifecycle::Discover, LIMIT)
        .await
        .unwrap();
    let mut changes = source.subscribe().unwrap();
    source
        .call("change", &ToolContext::new(test_operation_id(1)), json!({}))
        .await
        .unwrap();
    timeout(LIMIT, changes.changed()).await.unwrap().unwrap();
    assert!(
        std::fs::read_to_string(dir.path().join("methods"))
            .unwrap()
            .lines()
            .any(|method| method == "subscriptions/listen")
    );
    source.shutdown().await;
    let result = McpSource::connect(
        stdio(dir.path(), "silent"),
        Lifecycle::Discover,
        Duration::from_millis(150),
    )
    .await;
    assert!(matches!(result, Err(ToolError::Timeout { .. })));
}

#[tokio::test]
async fn http_failures_identify_the_transport_before_and_after_startup() {
    use rmcp::{
        RoleClient,
        transport::{StreamableHttpClientTransport, Transport},
    };

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(|req: &Request| {
            let request: Value = req.body_json().unwrap();
            if req.url.path() == "/running" && request["method"] == "server/discover" {
                let result = json!({
                    "resultType":"complete","supportedVersions":["2026-07-28"],
                    "capabilities":{"tools":{},"resources":{}},"ttlMs":0,"cacheScope":"private"
                });
                return ResponseTemplate::new(200)
                    .set_body_json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}));
            }
            if req.url.path() == "/rejected" {
                return ResponseTemplate::new(400);
            }
            ResponseTemplate::new(500)
        })
        .mount(&server)
        .await;
    let endpoint = |path| Endpoint::Http(format!("{}/{path}", server.uri()).parse().unwrap());
    let rejected = McpSource::connect(endpoint("rejected"), Lifecycle::Discover, LIMIT)
        .await
        .expect_err("rejected discovery");
    assert!(
        rejected
            .to_string()
            .starts_with("MCP server: JSON-RPC error: -32600:")
    );
    let startup = McpSource::connect(endpoint("starting"), Lifecycle::Discover, LIMIT)
        .await
        .expect_err("failed discovery");
    let source = McpSource::connect(endpoint("running"), Lifecycle::Discover, LIMIT)
        .await
        .unwrap();
    let list = source.list().await.unwrap_err();
    let call = source
        .call("probe", &ToolContext::new(test_operation_id(1)), json!({}))
        .await
        .unwrap_err();
    let resources = source
        .call(
            "verona_list_resources",
            &ToolContext::new(test_operation_id(1)),
            json!({}),
        )
        .await
        .unwrap_err();
    source.shutdown().await;

    let name = <StreamableHttpClientTransport<reqwest::Client> as Transport<RoleClient>>::name();
    let transport = format!("Transport [{name}] error: HTTP 500");
    assert_eq!(
        startup.to_string(),
        format!("MCP server: Send message error {transport}, when send discover request")
    );
    assert_eq!(
        list.to_string(),
        format!("MCP server: Transport send error: {transport}")
    );
    assert_eq!(call.to_string(), list.to_string());
    assert_eq!(resources.to_string(), "MCP server: transport failed");
}

#[tokio::test]
async fn a_failed_attachment_names_the_server_and_keeps_its_cause() {
    use verona_config::load::Loader;
    use verona_credentials::environment::SecretEnvironment;
    use verona_mcp::config::{Servers, ServersError};

    const DEADLINE: Duration = Duration::from_secs(2);

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(|req: &Request| {
            if req.url.path() == "/rejected" {
                return ResponseTemplate::new(400);
            }
            let request: Value = req.body_json().unwrap();
            if request["method"] == "server/discover" {
                let result = json!({
                    "resultType":"complete","supportedVersions":["2026-07-28"],
                    "capabilities":{"tools":{}},"ttlMs":0,"cacheScope":"private"
                });
                let found = ResponseTemplate::new(200)
                    .set_body_json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}));
                if req.url.path() == "/silent" {
                    // The listing has a deadline as long as the whole
                    // attachment's, from the end of the handshake. If a busy
                    // machine sees both pass at once, the listing's error
                    // comes first, so keep the two far apart.
                    return found.set_delay(DEADLINE / 2);
                }
                return found;
            }
            let failed = ResponseTemplate::new(500);
            if req.url.path() == "/silent" {
                return failed.set_delay(LIMIT);
            }
            failed
        })
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user.toml");
    let attach = async |path: &str, limit| {
        std::fs::write(
            &user,
            format!("[mcp.servers.docs]\nurl = '{}/{path}'\n", server.uri()),
        )
        .unwrap();
        let config = Loader::new().user_file(&user).load().unwrap();
        let secrets = SecretEnvironment::default();
        let servers = Servers::discover(
            &config,
            &config_root(dir.path()),
            dir.path(),
            false,
            None,
            &secrets,
        )
        .unwrap();
        let mut tools = ToolRegistry::new();
        let error = servers.attach(&mut tools, limit).await.unwrap_err();
        assert_eq!(tools.definitions().len(), 0);
        error
    };

    let error = attach("rejected", LIMIT).await;
    assert!(
        matches!(&error, ServersError::Start { name, .. } if name.as_str() == "docs"),
        "{error:?}"
    );
    assert_eq!(error.to_string(), "starting MCP server docs");
    let cause = error.source().expect("why the server did not start");
    assert!(cause.is::<Escaped<ToolError>>(), "{cause:?}");

    let error = attach("unlisted", LIMIT).await;
    assert!(
        matches!(&error, ServersError::Catalogue { name, .. } if name.as_str() == "docs"),
        "{error:?}"
    );
    assert_eq!(error.to_string(), "starting MCP server docs");
    let cause = error.source().expect("why the tools were not listed");
    assert!(cause.is::<Escaped<SourceError>>(), "{cause:?}");

    let error = attach("silent", DEADLINE).await;
    assert!(
        matches!(&error, ServersError::TimedOut { name, .. } if name.as_str() == "docs"),
        "{error:?}"
    );
    assert_eq!(
        ErrorChain::new(&error).to_string(),
        "MCP server docs timed out: deadline has elapsed"
    );
}

#[tokio::test]
async fn stateless_http_lists_then_calls_with_the_negotiated_request_metadata() {
    let server = MockServer::start().await;
    Mock::given(method("POST")).and(path("/mcp")).respond_with(|req: &Request| {
        let request:Value = req.body_json().unwrap();
        let result = match request["method"].as_str().unwrap() {
            "server/discover" => json!({"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},"ttlMs":0,"cacheScope":"private"}),
            "tools/list" => json!({"resultType":"complete","tools":[{"name":"probe","inputSchema":{"type":"object"}}]}),
            "tools/call" => json!({"resultType":"complete","isError":true,"content":[{"type":"text","text":"fixture refusal"}],"structuredContent":null}),
            other => panic!("unexpected method {other}"),
        };
        ResponseTemplate::new(200).set_body_json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
    }).expect(3).mount(&server).await;
    let url = format!("{}/mcp", server.uri()).parse().unwrap();
    let source = McpSource::connect(Endpoint::Http(url), Lifecycle::Auto, LIMIT)
        .await
        .unwrap();
    assert_eq!(source.list().await.unwrap()[0].name.as_str(), "probe");
    let output = source
        .call("probe", &ToolContext::new(test_operation_id(1)), json!({}))
        .await
        .unwrap();
    assert!(output.is_error);
    assert_eq!(output.structured, Some(Value::Null));
    assert_eq!(output.joined_text(), "fixture refusal");
    source.shutdown().await;
    for request in server.received_requests().await.unwrap().iter().skip(1) {
        let request: Value = request.body_json().unwrap();
        assert_eq!(
            request["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
            "2026-07-28"
        );
    }
}

#[tokio::test]
async fn streamable_http_requests_send_the_verona_user_agent() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .and(header("user-agent", verona_provider::http::USER_AGENT))
        .respond_with(|req: &Request| {
            let request: Value = req.body_json().unwrap();
            let result = match request["method"].as_str().unwrap() {
                "server/discover" => json!({"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},"ttlMs":0,"cacheScope":"private"}),
                "tools/list" => json!({"resultType":"complete","tools":[{"name":"probe","inputSchema":{"type":"object"}}]}),
                other => panic!("unexpected method {other}"),
            };
            ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
        })
        .expect(2)
        .mount(&server)
        .await;
    let url = format!("{}/mcp", server.uri()).parse().unwrap();
    let source = McpSource::connect(Endpoint::Http(url), Lifecycle::Discover, LIMIT)
        .await
        .unwrap();
    assert_eq!(source.list().await.unwrap()[0].name.as_str(), "probe");
    source.shutdown().await;
}
