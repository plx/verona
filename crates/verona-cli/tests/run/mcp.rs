//! Checkout trust and filtered MCP tools through the actual CLI (#231).

use super::*;

#[path = "mcp_catalog.rs"]
mod catalog;
#[path = "mcp_private_url.rs"]
mod private_url;

/// The user's filter for a server that only the checkout declares stops no
/// session before the approval, and it applies from then on (#1512).
#[tokio::test]
async fn the_users_filter_for_a_project_server_survives_the_approval() {
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(2)
        .mount(&model)
        .await;
    let f = Fixture::new();
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../verona-mcp/tests/fixtures/server.py");
    let server = json!({"command":"python3", "args":[script,"legacy"]});
    let manifest = json!({"mcpServers":{"local":server}});
    std::fs::write(f.root.join(".mcp.json"), manifest.to_string()).unwrap();
    let config = f.root.join("home/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        "[mcp.servers.local]\nenabled_tools=['echo']\n",
    )
    .unwrap();
    for expected in [&[][..], &["mcp__local__echo"]] {
        if !expected.is_empty() {
            let mut trust = f.subcommand(&model.uri(), "trust");
            let approved = trust.arg("--yes").output().await.unwrap();
            assert!(approved.status.success(), "{approved:?}");
        }
        let output = f.run(&model.uri(), "json").await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        let calls = model.received_requests().await.unwrap();
        let sent: Value = calls.last().unwrap().body_json().unwrap();
        let tools = sent["tools"].as_array().unwrap().iter();
        let names = tools.filter_map(|tool| tool["name"].as_str());
        let names: Vec<_> = names.filter(|name| name.starts_with("mcp__")).collect();
        assert_eq!(names, expected);
        assert_eq!(f.root.join("starts").exists(), !expected.is_empty());
    }
}

#[tokio::test]
async fn project_server_starts_only_in_the_approved_checkout() {
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(3)
        .mount(&model)
        .await;
    let f = Fixture::new();
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../verona-mcp/tests/fixtures/server.py");
    std::fs::write(
        f.root.join(".mcp.json"),
        json!({"mcpServers":{
            "local":{"command":"python3", "args":[script,"legacy"]},
            "off":{"command":"must-never-be-launched", "disabled":true}
        }})
        .to_string(),
    )
    .unwrap();
    std::fs::create_dir_all(f.root.join(".verona")).unwrap();
    std::fs::write(
        f.root.join(".verona/config.toml"),
        "[mcp.servers.local]\nenabled_tools=['echo','crash']\ndisabled_tools=['crash']\n",
    )
    .unwrap();
    for decision in [None, Some("--yes"), Some("--revoke")] {
        if let Some(flag) = decision {
            let changed = f
                .subcommand(&model.uri(), "trust")
                .arg(flag)
                .output()
                .await
                .unwrap();
            assert!(
                changed.status.success(),
                "{}",
                String::from_utf8_lossy(&changed.stderr)
            );
        }
        let output = f.run(&model.uri(), "json").await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let calls = model.received_requests().await.unwrap();
        let sent: Value = calls.last().unwrap().body_json().unwrap();
        let names: Vec<_> = sent["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| d["name"].as_str())
            .filter(|name| name.starts_with("mcp__"))
            .collect();
        if decision == Some("--yes") {
            assert_eq!(names, ["mcp__local__echo"]);
            assert!(!sent["system"].to_string().contains("mcp__local__echo"));
        } else {
            assert_eq!(names, Vec::<&str>::new());
        }
        let launches = std::fs::read_to_string(f.root.join("starts")).unwrap_or_default();
        assert_eq!(launches.lines().count(), usize::from(decision.is_some()));
    }
}
