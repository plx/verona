//! End-to-end credential isolation across transport, shell, output and logging (#165).

use serde_json::{Value, json};
use std::{fs, path::Path, process::Stdio};
use tokio::process::Command;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::header};

use super::{Fixture, response, response_with};

pub(super) fn assert_storage_scrubbed(dir: &Path, needle: &[u8]) {
    for item in fs::read_dir(dir).expect("read temporary storage directory") {
        let entry = item.expect("read temporary directory entry");
        if entry
            .file_type()
            .expect("inspect temporary file type")
            .is_dir()
        {
            assert_storage_scrubbed(&entry.path(), needle);
        } else {
            let bytes = fs::read(entry.path()).expect("read temporary data file");
            assert!(
                !bytes.windows(needle.len()).any(|w| w == needle),
                "raw output in {}",
                entry.path().display()
            );
        }
    }
}

#[tokio::test]
async fn custom_and_builtin_keys_are_absent_from_children_and_scrubbed_from_output_and_logs() {
    let server = MockServer::start().await;
    Mock::given(header("x-api-key", "fixture-resolved-token")).respond_with(|req: &wiremock::Request| {
        let input: Value = req.body_json().unwrap();
        let response = if input["messages"].as_array().unwrap().len() == 1 {
            // The description must stay out of the event, including its
            // ordinary text that credential scrubbing would leave behind.
            let arguments = json!({
                "command": "printf 'env=<%s,%s,%s> normal=<%s>\\n' \"$WORK_PROVIDER_KEY\" \"$ANTHROPIC_API_KEY\" \"$OPENROUTER_API_KEY\" \"$NORMAL\"; cat fixture-values",
                "description": "log-check fixture-log-token"
            });
            response_with(&json!({"type":"tool_use","id":"call","name":"shell","input":{}}),&json!({"type":"input_json_delta","partial_json":arguments.to_string()}),"tool_use")
        } else {
            response()
        };
        ResponseTemplate::new(200).set_body_raw(response, "text/event-stream")
    }).expect(2).mount(&server).await;
    let fixture = Fixture::new();
    let root = &fixture.root;
    let home = root.join("host");
    fs::create_dir_all(home.join("config")).unwrap();
    fs::write(
        home.join("config/config.toml"),
        "[credentials.anthropic]\nenv=['WORK_PROVIDER_KEY']\n",
    )
    .unwrap();
    fs::write(
        root.join("fixture-values"),
        "fixture-resolved-token fixture-fallback-token fixture-log-token\n",
    )
    .unwrap();
    let log = root.join("diagnostics.log");
    let output = Command::new(verona_testkit::binary_path!("verona"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.join("user"))
        .env("VERONA_HOME", &home)
        .env("WORK_PROVIDER_KEY", "fixture-resolved-token")
        .env("ANTHROPIC_API_KEY", "fixture-fallback-token")
        .env("OPENROUTER_API_KEY", "fixture-log-token")
        .env("ANTHROPIC_BASE_URL", server.uri())
        .env("NORMAL", "retained")
        .current_dir(root)
        .args(["--log-level", "debug", "--log-file"])
        .arg(&log)
        .args([
            "run",
            "--permission-mode",
            "bypass",
            "--output-format",
            "json",
            "Run the fixture.",
        ])
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.received_requests().await.unwrap();
    let body: Value = requests[1].body_json().unwrap();
    let block = &body["messages"].as_array().unwrap().last().unwrap()["content"][0];
    assert_eq!(block["type"], "tool_result");
    let content = block["content"].to_string();
    assert!(content.contains("env=<,,> normal=<retained>"), "{content}");
    assert!(
        content.contains("[REDACTED] [REDACTED] [REDACTED]"),
        "{content}"
    );
    assert!(!content.contains("fixture-resolved-token"));
    assert_storage_scrubbed(&home.join("data"), b"fixture-resolved-token");
    let logs = fs::read_to_string(log).unwrap();
    let mut starts = logs
        .lines()
        .filter(|line| line.contains("running a shell command"));
    let start = starts.next().expect("shell debug event");
    assert!(starts.next().is_none(), "{logs}");
    assert!(
        start.contains("DEBUG") && start.contains("verona_exec::shell_tool"),
        "{start}"
    );
    assert!(!logs.contains("log-check"), "{logs}");
    assert!(start.contains(r#"operation="opn_"#), "{start}");
    let timeout = verona_exec::shell_tool::DEFAULT_TIMEOUT.as_nanos();
    assert!(start.contains(&format!("timeout_ns={timeout}")), "{start}");
    assert!(!logs.contains("fixture-log-token"));
}
