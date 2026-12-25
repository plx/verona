//! A run with a proxy variable whose value cannot be read (#1497).

use super::*;

const PROXY: &str = "socks9://user:synthetic-password@127.0.0.1:1";
const REFUSAL: &str =
    "cannot read a proxy address in `HTTPS_PROXY`; correct the value or unset the variable";

/// Whether a file under `directory` holds the password of [`PROXY`].
fn holds_the_password(directory: &std::path::Path) -> bool {
    std::fs::read_dir(directory).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        if path.is_dir() {
            holds_the_password(&path)
        } else {
            let bytes = std::fs::read(path).unwrap();
            bytes.windows(9).any(|window| window == b"synthetic")
        }
    })
}

#[tokio::test]
async fn a_model_request_is_not_sent_and_the_error_names_the_variable() {
    let provider = MockServer::start().await;
    let fixture = Fixture::new();
    let log = fixture.root.join("run.log");
    let output = fixture
        .command(&provider.uri())
        .env("HTTPS_PROXY", PROXY)
        .args(["Hello", "--log-level", "trace", "--log-file"])
        .arg(&log)
        .output()
        .await
        .expect("run verona");
    assert_eq!(output.status.code(), Some(1));
    let shown = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
    assert!(!shown.contains("synthetic"), "the output shows the value");
    let message = format!("verona run: invalid request: {REFUSAL}");
    // A second attempt could not help.
    assert_eq!(shown.matches(&message).count(), 1, "{shown}");
    assert!(provider.received_requests().await.unwrap().is_empty());
    assert!(log.exists());
    assert!(!holds_the_password(&fixture.root), "a file has the value");
}

/// The local server's answers: one call of each web tool, then the last text.
fn local_model(request: &wiremock::Request, page: &str) -> ResponseTemplate {
    let body: Value = request.body_json().expect("semantic body");
    let results = body["messages"].as_array().expect("messages").iter();
    let results: Vec<_> = results.filter(|row| row["role"] == "tool").collect();
    let call = |name: &str, arguments: Value| {
        let function = json!({"name":name, "arguments":arguments.to_string()});
        let call = json!({"index":0, "id":name, "type":"function", "function":function});
        chat::frame(
            &json!({"role":"assistant", "tool_calls":[call]}),
            Some("tool_calls"),
        )
    };
    let frame = match results.as_slice() {
        [] => call("web_fetch", json!({"url":page})),
        [fetched] => {
            let text = fetched["content"].to_string();
            let expected = format!("Web fetch sent no request: {REFUSAL}.");
            assert!(text.contains(&expected), "{text}");
            call("web_search", json!({"query":"verona"}))
        }
        [_, searched] => {
            let text = searched["content"].to_string();
            let expected = format!("Web search sent no request: {REFUSAL}.");
            assert!(text.contains(&expected), "{text}");
            chat::frame(&json!({"content":"Offline."}), Some("stop"))
        }
        _ => unreachable!("two tool calls"),
    };
    ResponseTemplate::new(200).set_body_raw(frame + "data: [DONE]\n\n", "text/event-stream")
}

#[tokio::test]
async fn a_local_model_still_answers_and_each_web_tool_names_the_variable() {
    let (model, page) = (MockServer::start().await, MockServer::start().await);
    let url = page.uri();
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |request: &wiremock::Request| local_model(request, &url))
        .expect(3)
        .mount(&model)
        .await;
    let fixture = Fixture::new();
    // A client for a local profile ignores the proxy variables on purpose.
    let settings = format!(
        r#"
[chat_completions.lab]
base_url="{}/v1"
profile="ollama"
auth="none"

[chat_completions.lab.models.demo]
context_window=65536
tools=true

[providers.priority]
global=["lab"]

[providers.lab.roles.main]
model="demo"

[web_search]
searxng_url="{}/search"

[[permissions.rules]]
effect="allow"
tool={{name="web_fetch"}}

[[permissions.rules]]
effect="allow"
tool={{name="web_search"}}
"#,
        model.uri(),
        page.uri()
    );
    let directory = fixture.root.join("home/config");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("config.toml"), settings).unwrap();
    let output = fixture
        .command("http://127.0.0.1:1")
        .env_remove("ANTHROPIC_API_KEY")
        .env("HTTPS_PROXY", PROXY)
        .args(["Look it up.", "--output-format", "json"])
        .output()
        .await
        .expect("run verona");
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{errors}");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["text"], "Offline.");
    assert!(page.received_requests().await.unwrap().is_empty());
}
