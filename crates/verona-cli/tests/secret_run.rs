//! End-to-end credential isolation across transport, shell, output and logging (#165).

use serde_json::{Value, json};
use std::{fs, path::Path, process::Stdio};
use tokio::process::Command;
use verona_model::id::{IdGen, SessionId, SystemIdGen};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::header};

fn turn(block: Value, delta: Value, stop: &str) -> String {
    let chunks = [
        json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","model":"fixture","content":[],"stop_reason":null,"usage":{"input_tokens":2,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":block}),
        json!({"type":"content_block_delta","index":0,"delta":delta}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":1}}),
        json!({"type":"message_stop"}),
    ];
    chunks
        .iter()
        .map(|c| format!("event: {}\ndata: {c}\n\n", c["type"].as_str().unwrap()))
        .collect()
}

fn assert_storage_scrubbed(dir: &Path, needle: &[u8]) {
    for item in fs::read_dir(dir).unwrap() {
        let entry = item.unwrap();
        if entry.file_type().unwrap().is_dir() {
            assert_storage_scrubbed(&entry.path(), needle);
        } else {
            let bytes = fs::read(entry.path()).unwrap();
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
            // The log receives the tool description. The shell reads only
            // synthetic values from the fixture directory.
            let arguments = json!({
                "command": "printf 'env=<%s,%s,%s> normal=<%s>\\n' \"$WORK_PROVIDER_KEY\" \"$ANTHROPIC_API_KEY\" \"$OPENROUTER_API_KEY\" \"$NORMAL\"; cat fixture-values",
                "description": "log-check fixture-log-token"
            });
            turn(json!({"type":"tool_use","id":"call","name":"shell","input":{}}),json!({"type":"input_json_delta","partial_json":arguments.to_string()}),"tool_use")
        } else {
            turn(json!({"type":"text","text":""}),json!({"type":"text_delta","text":"done"}),"end_turn")
        };
        ResponseTemplate::new(200).set_body_raw(response, "text/event-stream")
    }).expect(2).mount(&server).await;
    let root = std::env::temp_dir().join(format!(
        "verona-scrub-{}",
        SystemIdGen.next_id::<SessionId>()
    ));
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
    let output = Command::new(env!("CARGO_BIN_EXE_verona"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.join("user"))
        .env("VERONA_HOME", &home)
        .env("WORK_PROVIDER_KEY", "fixture-resolved-token")
        .env("ANTHROPIC_API_KEY", "fixture-fallback-token")
        .env("OPENROUTER_API_KEY", "fixture-log-token")
        .env("ANTHROPIC_BASE_URL", server.uri())
        .env("NORMAL", "retained")
        .current_dir(&root)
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
    assert!(logs.contains("log-check [REDACTED]"), "{logs}");
    assert!(!logs.contains("fixture-log-token"));
    fs::remove_dir_all(root).unwrap();
}
