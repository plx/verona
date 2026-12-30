//! Checkout trust and filtered MCP tools through the actual CLI (#231).

use super::*;
use verona_testkit::checkout::python;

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
    let script = PathBuf::from(verona_testkit::package_path!(
        "../verona-mcp/tests/fixtures/server.py"
    ));
    let server = json!({"command":python(), "args":[script,"legacy"]});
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

/// Settings of the checkout that make a server of the user invalid count only
/// after the approval. Until then the server runs as the user set it up, and
/// `doctor` warns (#1517).
#[tokio::test]
async fn an_unapproved_checkout_that_breaks_a_server_of_the_user_is_only_reported() {
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .mount(&model)
        .await;
    let f = Fixture::new();
    let script = PathBuf::from(verona_testkit::package_path!(
        "../verona-mcp/tests/fixtures/server.py"
    ));
    let config = f.root.join("home/config");
    std::fs::create_dir_all(&config).unwrap();
    let server = format!(
        "command={}\nargs=['{}','legacy']\n",
        json!(python()),
        script.display()
    );
    let settings = format!("[mcp.servers.local]\n{server}enabled_tools=['echo']\n");
    std::fs::write(config.join("config.toml"), settings).unwrap();
    std::fs::create_dir_all(f.root.join(".verona")).unwrap();
    std::fs::write(
        f.root.join(".verona/config.toml"),
        "[mcp.servers.local]\nenabled_tools=[]\nenabled='private-sentinel'\n",
    )
    .unwrap();
    // A server from the user's settings starts in the directory of that file.
    let launches = || std::fs::read_to_string(config.join("starts")).unwrap_or_default();
    let error = format!(
        "{}/.verona/config.toml:3:1 (project layer): invalid MCP server setting \
         mcp.servers.local.enabled: enablement must be a boolean",
        f.root.canonicalize().unwrap().display()
    );
    let ok = "Enabled. Connectivity is checked at session startup.";
    let pending = format!("Awaits checkout approval. After that, no session can start: {error}");
    for trusted in [false, true] {
        if trusted {
            let mut trust = f.subcommand(&model.uri(), "trust");
            let approved = trust.arg("--yes").output().await.unwrap();
            assert!(approved.status.success(), "{approved:?}");
        }
        let mut validate = f.subcommand(&model.uri(), "config");
        let validate = validate
            .args(["validate", "--json"])
            .output()
            .await
            .unwrap();
        let mut doctor = f.subcommand(&model.uri(), "doctor");
        let doctor = doctor.arg("--json").output().await.unwrap();
        // Neither of them starts the server or sends a request.
        assert_eq!(launches().lines().count(), usize::from(trusted));
        let requests = model.received_requests().await.unwrap();
        assert_eq!(requests.len(), usize::from(trusted));
        let run = f.run(&model.uri(), "json").await;
        for output in [&validate, &doctor, &run] {
            assert_eq!(output.status.success(), !trusted, "{output:?}");
            assert!(
                !format!("{output:?}").contains("private-sentinel"),
                "{output:?}"
            );
        }
        let validate: Value = serde_json::from_slice(&validate.stdout).unwrap();
        let doctor: Value = serde_json::from_slice(&doctor.stdout).unwrap();
        let checks = doctor["checks"].as_array().unwrap().iter();
        let checks: Vec<_> = checks
            .filter(|check| check["name"] == "server.local")
            .map(|check| (&check["status"], &check["message"]))
            .collect();
        // The run before the approval started the server, and nothing did later.
        assert_eq!(launches().lines().count(), 1);
        let requests = model.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        if trusted {
            assert_eq!(checks, [(&json!("failed"), &json!(error))]);
            assert_eq!(validate["error"], error);
            let stderr = String::from_utf8_lossy(&run.stderr);
            assert!(stderr.contains(&error), "{stderr}");
        } else {
            let (ok, pending) = (json!(ok), json!(pending));
            let expected = [(&json!("ok"), &ok), (&json!("warning"), &pending)];
            assert_eq!(checks, expected);
            assert_eq!(validate, json!({"valid":true, "warnings":[]}));
            // The user's filter applies, and not the one of the checkout.
            let sent: Value = requests[0].body_json().unwrap();
            let tools = sent["tools"].as_array().unwrap().iter();
            let names = tools.filter_map(|tool| tool["name"].as_str());
            let names: Vec<_> = names.filter(|name| name.starts_with("mcp__")).collect();
            assert_eq!(names, ["mcp__local__echo"]);
        }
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
    let script = PathBuf::from(verona_testkit::package_path!(
        "../verona-mcp/tests/fixtures/server.py"
    ));
    std::fs::write(
        f.root.join(".mcp.json"),
        json!({"mcpServers":{
            "local":{"command":python(), "args":[script,"legacy"]},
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
