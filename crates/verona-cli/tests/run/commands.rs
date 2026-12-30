//! The real command invocation client executes local Markdown against a fixture server.
#[cfg(unix)]
#[path = "commands/first_session.rs"]
pub(super) mod first_session;

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn command_argument_reaches_the_provider_as_a_plain_expansion() {
    let f = Fixture::new();
    let dir = f.root.join(".verona/commands");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("greet.md"),
        "---\ndescription: Greet someone\n---\nGreet {{ args[0] }}.",
    )
    .unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let out = f
        .command(&server.uri())
        .args([
            "--command",
            "greet",
            "--command-arg",
            "two words",
            "--output-format",
            "json",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["status"], "completed");
    assert!(result.get("command_result").is_none());
    let received = server.received_requests().await.unwrap();
    let request: Value = received[0].body_json().unwrap();
    assert!(request["messages"].to_string().contains("Greet two words."));
}

#[tokio::test]
async fn the_headless_contract_needs_a_valid_result_and_an_authorized_finish() {
    for (granted, denied, success) in [
        (true, false, true),
        (false, false, false),
        (true, true, false),
    ] {
        let f = Fixture::new();
        let dir = f.root.join(".verona/commands");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("review.md"),"---\ndescription: Review\ntool_grants: [scope_finish]\nresult_contract: {type: boolean}\n---\nReview the branch.").unwrap();
        if denied {
            let config = f.root.join("home/config");
            std::fs::create_dir_all(&config).unwrap();
            std::fs::write(
                config.join("config.toml"),
                "[[permissions.rules]]\neffect='deny'\ntool={name='scope_finish'}\n",
            )
            .unwrap();
        }
        let server = MockServer::start().await;
        let n = AtomicUsize::new(0);
        Mock::given(method("POST")).respond_with(move |_:&wiremock::Request|{
            let stream=if n.fetch_add(1,Ordering::SeqCst)==0 {
                response_with(&json!({"type":"tool_use","id":"complete","name":"scope_finish","input":{}}),&json!({"type":"input_json_delta","partial_json":"{\"structured\":true}"}),"tool_use")
            } else {response()};
            ResponseTemplate::new(200).set_body_raw(stream,"text/event-stream")
        }).expect(2).mount(&server).await;
        let mut cli = f.command(&server.uri());
        cli.args(["--command", "review", "--output-format", "json"]);
        if granted {
            cli.args(["--command-grant", "scope_finish"]);
        }
        let out = cli.output().await.unwrap();
        assert_eq!(
            out.status.success(),
            success,
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        if success {
            assert_eq!(result["status"], "completed");
            assert_eq!(result["command_result"], true);
        } else {
            assert_eq!(result["status"], "incomplete");
            assert!(result.get("command_result").is_none());
        }
    }
}
