//! Exercise the regular scheduler, shell and OS enforcement through the CLI (#215).

use super::{Fixture, response, response_with};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::symlink};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

fn enabled() -> String {
    let path = std::env::var("VERONA_TEST_NONO").expect("path to verona-nono");
    format!(
        "[sandbox]\nenabled=true\nworker={}\n{ALLOW}",
        toml::Value::String(path)
    )
}
const ALLOW: &str = "[[permissions.rules]]\neffect = 'allow'\ntool = { name = 'shell' }\n";

async fn provider(args: Value) -> MockServer {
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

fn fixture(config: &str) -> Fixture {
    let f = Fixture::new();
    fs::create_dir_all(f.0.join("home/config")).expect("create host config");
    fs::write(f.0.join("home/config/config.toml"), config).expect("write host settings");
    fs::create_dir_all(f.0.join("project/.verona")).expect("create project");
    fs::create_dir_all(f.0.join("project/sub dir")).expect("create working directory");
    fs::create_dir(f.0.join("sibling")).expect("create sibling");
    fs::write(f.0.join("sibling/keep"), "existing").expect("write sibling");
    symlink("../sibling", f.0.join("project/outside")).expect("link sibling");
    f
}

async fn shell(f: &Fixture, mode: &str, args: Value) -> Value {
    let server = provider(args).await;
    let result = f
        .command(&server.uri())
        .current_dir(f.0.join("project"))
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
            f.0.join("project/.verona/config.toml"),
            "[sandbox]\nenabled=false\n",
        )
        .unwrap();
        let trust = f
            .subcommand("http://127.0.0.1:1", "trust")
            .current_dir(f.0.join("project"))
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
        fs::write(f.0.join("project/sub dir/check"), command).unwrap();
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
            fs::read_to_string(f.0.join("project/work file")).unwrap(),
            "inside"
        );
        assert_eq!(
            fs::read_to_string(f.0.join("sibling/keep")).unwrap(),
            "existing"
        );
        assert!(!f.0.join("sibling/new").exists());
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
    assert!(f.0.join("project/ready").is_file());
    assert!(!f.0.join("sibling/new").exists());
    let plan = shell(&f, "plan", json!({"command":"touch plan"})).await;
    assert_eq!(plan["is_error"], true, "{plan}");
    assert!(!f.0.join("project/plan").exists());
}

#[tokio::test]
async fn disabled_keeps_the_existing_shell_and_invalid_configuration_never_falls_back() {
    let f = fixture(ALLOW);
    let block = shell(&f, "default", json!({"command":"touch ../sibling/control"})).await;
    assert!(!block["is_error"].as_bool().unwrap_or(false), "{block}");
    assert!(f.0.join("sibling/control").is_file());

    for settings in [
        "unknown_setting=true",
        "enabled=true",
        "enabled=true\nworker='relative'",
        "enabled=true\nworker='/bin/echo'",
    ] {
        fs::write(
            f.0.join("home/config/config.toml"),
            format!("[sandbox]\n{settings}\n"),
        )
        .unwrap();
        let server = provider(json!({"command":"printf unexpected > unexpected"})).await;
        let result = f
            .command(&server.uri())
            .current_dir(f.0.join("project"))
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
        assert!(!f.0.join("project/unexpected").exists());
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
