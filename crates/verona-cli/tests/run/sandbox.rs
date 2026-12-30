//! Exercise the regular scheduler, shell and OS enforcement through the CLI (#215).

use super::{Fixture, response, response_with};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::symlink};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

pub(super) fn enabled() -> String {
    let path = std::env::var("VERONA_TEST_NONO").expect("path to verona-nono");
    format!(
        "[sandbox]\nenabled=true\nworker={}\n{ALLOW}",
        toml::Value::String(path)
    )
}
const ALLOW: &str = "[[permissions.rules]]\neffect = 'allow'\ntool = { name = 'shell' }\n";

pub(super) async fn provider(args: Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = req.body_json().expect("valid provider request");
            let events = if body["messages"].as_array().expect("messages").len() == 1 {
                response_with(
                    &json!({"type":"tool_use","id":"cmd","name":"shell","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":args.to_string()}),
                    "tool_use",
                )
            } else {
                response()
            };
            ResponseTemplate::new(200).set_body_raw(events, "text/event-stream")
        })
        .mount(&server)
        .await;
    server
}

pub(super) fn fixture(config: &str) -> Fixture {
    let f = Fixture::new();
    fs::create_dir_all(f.root.join("home/config")).expect("create host config");
    fs::write(f.root.join("home/config/config.toml"), config).expect("write host settings");
    fs::create_dir_all(f.root.join("project/.verona")).expect("create project");
    fs::create_dir_all(f.root.join("project/sub dir")).expect("create working directory");
    fs::create_dir(f.root.join("sibling")).expect("create sibling");
    fs::write(f.root.join("sibling/keep"), "existing").expect("write sibling");
    symlink("../sibling", f.root.join("project/outside")).expect("link sibling");
    f
}

async fn shell(f: &Fixture, mode: &str, args: Value) -> Value {
    let server = provider(args).await;
    let result = f
        .command(&server.uri())
        .current_dir(f.root.join("project"))
        .env("SHELL", "/bin/sh")
        .env("VERONA_TEST_PRIVATE", "should-not-reach-shell")
        .args(["--permission-mode", mode, "Use the shell.", "-o", "json"])
        .output()
        .await
        .expect("run verona");
    assert!(result.status.success(), "{result:?}");
    let requests = server
        .received_requests()
        .await
        .expect("capture provider requests");
    assert_eq!(requests.len(), 2);
    let sent: Value = requests
        .last()
        .expect("last request")
        .body_json()
        .expect("request body");
    let block = &sent["messages"]
        .as_array()
        .expect("messages")
        .last()
        .expect("last message")["content"][0];
    assert_eq!(block["type"], "tool_result", "{block}");
    block.clone()
}

#[tokio::test]
#[ignore = "requires the isolated verona-nono worker"]
async fn permitted_shell_can_work_in_the_workspace_but_cannot_write_through_its_boundary() {
    for mode in ["default", "accept-edits", "bypass"] {
        let f = fixture(&enabled());
        // Even a trusted project cannot turn off a host restriction.
        fs::write(
            f.root.join("project/.verona/config.toml"),
            "[sandbox]\nenabled=false\n",
        )
        .unwrap();
        let trust = f
            .subcommand("http://127.0.0.1:1", "trust")
            .current_dir(f.root.join("project"))
            .arg("--yes")
            .output()
            .await
            .unwrap();
        assert!(trust.status.success(), "{trust:?}");
        let command = r#"
            test -z "$VERONA_TEST_PRIVATE$ANTHROPIC_API_KEY" || exit 21
            printf 'inside' > '../work file' || exit 22
            /bin/cat '../work file' || exit 23
            if (printf changed > ../../sibling/keep); then exit 24; fi
            if /bin/sh -c 'printf new > ../outside/new'; then exit 25; fi
            printf ' confined'
        "#;
        fs::write(f.root.join("project/sub dir/check"), command).unwrap();
        let block = shell(&f, mode, json!({"command":"/bin/sh check","cwd":"sub dir"})).await;
        assert!(
            !block["is_error"].as_bool().unwrap_or(false),
            "{mode}: {block}"
        );
        let output = block["content"].to_string();
        assert!(
            output.contains("inside") && output.contains(" confined"),
            "{output}"
        );
        assert_eq!(
            fs::read_to_string(f.root.join("project/work file")).unwrap(),
            "inside"
        );
        assert_eq!(
            fs::read_to_string(f.root.join("sibling/keep")).unwrap(),
            "existing"
        );
        assert!(!f.root.join("sibling/new").exists());
    }
}

#[tokio::test]
#[ignore = "requires the isolated verona-nono worker"]
async fn denied_write_is_an_error_and_plan_still_denies_the_entire_call() {
    let f = fixture(&enabled());
    let block = shell(
        &f,
        "default",
        json!({"command":"touch ready ../sibling/new"}),
    )
    .await;
    assert_eq!(block["is_error"], true, "{block}");
    assert!(f.root.join("project/ready").is_file());
    assert!(!f.root.join("sibling/new").exists());
    let plan = shell(&f, "plan", json!({"command":"touch plan"})).await;
    assert_eq!(plan["is_error"], true, "{plan}");
    assert!(!f.root.join("project/plan").exists());
}

#[tokio::test]
async fn disabled_keeps_the_existing_shell_and_invalid_configuration_never_falls_back() {
    let f = fixture(ALLOW);
    let block = shell(&f, "default", json!({"command":"touch ../sibling/control"})).await;
    assert!(!block["is_error"].as_bool().unwrap_or(false), "{block}");
    assert!(f.root.join("sibling/control").is_file());

    for settings in [
        "unknown_setting=true",
        "enabled=true",
        "enabled=true\nworker='relative'",
        "enabled=true\nworker='/bin/echo'",
        "network.'docs.example'='allow'",
        "enabled=true\nworker='/bin/sh'\nnetwork.'*.example'='allow'",
    ] {
        fs::write(
            f.root.join("home/config/config.toml"),
            format!("[sandbox]\n{settings}\n"),
        )
        .unwrap();
        let server = provider(json!({"command":"printf unexpected > unexpected"})).await;
        let result = f
            .command(&server.uri())
            .current_dir(f.root.join("project"))
            .args(["--permission-mode", "bypass", "Use the shell."])
            .output()
            .await
            .unwrap();
        assert!(!result.status.success());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("sandbox"),
            "{result:?}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
        assert!(!f.root.join("project/unexpected").exists());
    }
}

#[tokio::test]
#[ignore = "requires the isolated verona-nono worker"]
async fn sandbox_preserves_the_process_manager_deadline() {
    let f = fixture(&enabled());
    let block = shell(
        &f,
        "bypass",
        json!({"command":"sleep 60","timeout_ms":1000}),
    )
    .await;
    assert_eq!(block["is_error"], true, "{block}");
    assert!(
        block["content"].to_string().contains("Timed out"),
        "{block}"
    );
}

#[tokio::test]
#[ignore = "requires the isolated verona-nono worker and curl"]
async fn domain_policy_applies_even_in_bypass_and_proxy_lives_only_during_the_command() {
    let origin = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("control"))
        .mount(&origin)
        .await;
    let direct = format!("curl -qsS --noproxy '*' --max-time 3 {}", origin.uri());
    let control = shell(&fixture(ALLOW), "default", json!({"command":direct})).await;
    assert!(
        control["content"].to_string().contains("control"),
        "{control}"
    );
    let f = fixture(&format!(
        "{}\n[sandbox.network]\n'docs.example'='allow'\n'review.example'='ask'\n",
        enabled()
    ));
    let denied = shell(&f, "bypass", json!({"command":direct})).await;
    assert_eq!(denied["is_error"], true, "{denied}");
    for (domain, expected) in [
        ("elsewhere.example", "denied for this domain"),
        ("review.example", "needs an explicit answer"),
    ] {
        let block = shell(
            &f,
            "bypass",
            json!({"command":"touch unexpected","egress":domain}),
        )
        .await;
        assert_eq!(block["is_error"], true, "{block}");
        assert!(block["content"].to_string().contains(expected), "{block}");
        assert!(!f.root.join("project/unexpected").exists());
    }
    let command = format!(
        r#"
        test -n "$VERONA_PROXY" || exit 2
        printf '%s' "$VERONA_PROXY" > lease
        if {direct}; then exit 3; fi
        curl -qsS --max-time 3 --unix-socket "$VERONA_PROXY" --write-out 'status=%{{http_code}}' http://elsewhere.example/
    "#
    );
    fs::write(f.root.join("project/check"), command).unwrap();
    let result = shell(
        &f,
        "default",
        json!({"command":"/bin/sh check", "egress":"docs.example"}),
    )
    .await;
    assert!(!result["is_error"].as_bool().unwrap_or(false), "{result}");
    assert!(
        result["content"].to_string().contains("status=403"),
        "{result}"
    );
    let path = fs::read_to_string(f.root.join("project/lease")).unwrap();
    assert!(!std::path::Path::new(&path).exists());
    assert_eq!(origin.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
#[ignore = "requires the isolated verona-nono worker"]
async fn a_timeout_releases_the_socket_and_an_offline_call_has_no_endpoint() {
    let f = fixture(&format!(
        "{}\n[sandbox.network]\n'docs.example'='allow'\n",
        enabled()
    ));
    let root = f.root.join("project");
    fs::write(
        root.join("capture"),
        r#"printf '%s' "$VERONA_PROXY" > captured; sleep 60"#,
    )
    .unwrap();
    let block = shell(
        &f,
        "default",
        json!({"command":"/bin/sh capture","egress":"docs.example","timeout_ms":1000}),
    )
    .await;
    assert!(
        block["content"].to_string().contains("Timed out"),
        "{block}"
    );
    let captured = fs::read_to_string(root.join("captured")).unwrap();
    assert!(!captured.is_empty() && !std::path::Path::new(&captured).exists());
    fs::write(
        root.join("capture"),
        r#"printf '%s' "$VERONA_PROXY" > captured"#,
    )
    .unwrap();
    let block = shell(&f, "default", json!({"command":"/bin/sh capture"})).await;
    assert!(!block["is_error"].as_bool().unwrap_or(false), "{block}");
    assert_eq!(fs::read(root.join("captured")).unwrap(), b"");
}

#[tokio::test]
#[ignore = "requires the isolated verona-nono worker"]
async fn shadow_freezes_the_domain_rule_before_the_approval_answer() {
    let mut revisions = std::collections::BTreeSet::new();
    for (rule, restriction) in [("ask", "human"), ("deny", "deny"), ("allow", "none")] {
        let f = fixture(&format!(
            r#"{}
[sandbox.network]
"docs.example" = "{rule}"
"unrelated.example" = "allow"

[decision.shadow]
revision = "domains"
sample = "challenge"
max_requests = 1
concurrency = 1
timeout_ms = 2000
min_probability = 0.98
min_confidence = 0.95

[[decision.rules]]
question = "."
section = "Pre-action evidence"
state = "docs.example"
option = "deny"
confidence = 1.0
"#,
            enabled()
        ));
        let server = provider(json!({"command":"touch ran", "egress":"docs.example"})).await;
        let directory = f.root.join("project");
        let output = f
            .command(&server.uri())
            .current_dir(&directory)
            .args([
                "--permission-mode",
                "bypass",
                "Test the domain.",
                "-o",
                "json",
            ])
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let session: Value = serde_json::from_slice(&output.stdout).unwrap();
        let inspect = f
            .subcommand(&server.uri(), "inspect")
            .current_dir(&directory)
            .args([
                "approval-shadow",
                "--session",
                session["session"].as_str().unwrap(),
                "--json",
            ])
            .output()
            .await
            .unwrap();
        assert!(inspect.status.success(), "{inspect:?}");
        let groups: Value = serde_json::from_slice(&inspect.stdout).unwrap();
        let input = &groups[0]["evaluation"]["corpus"]["cases"][0]["input"];
        assert_eq!(input["restriction"], restriction, "{input}");
        assert!(revisions.insert(input["policy_revision"].as_str().unwrap().to_owned()));
        let facts = input["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["source"] == "control" && v["kind"] == "context")
            .unwrap();
        let policy: Value = serde_json::from_str(facts["text"].as_str().unwrap()).unwrap();
        assert_eq!(policy["network_rule"], rule);
        assert!(!input.to_string().contains("unrelated.example"));
        assert_eq!(directory.join("ran").exists(), rule == "allow");
    }
}
