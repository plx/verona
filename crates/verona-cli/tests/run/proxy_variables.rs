//! A run with a proxy variable whose value cannot be read (#1497), or that
//! names a SOCKS proxy (#1504).

use super::*;
use verona_testkit::socks::{Asked, Host, SocksProxy};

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
    for (case, proxy) in [
        PROXY,
        // The second `@` and the `/` are not percent-encoded, so the client
        // would take a part of the password into the proxy's address (#1504).
        "http://user:password@synthetic@127.0.0.1:1",
        "http://user:synthetic/password@127.0.0.1:1",
    ]
    .into_iter()
    .enumerate()
    {
        let fixture = Fixture::new();
        let log = fixture.root.join("run.log");
        let output = fixture
            .command(&provider.uri())
            .env("HTTPS_PROXY", proxy)
            .args(["Hello", "--log-level", "trace", "--log-file"])
            .arg(&log)
            .output()
            .await
            .expect("run verona");
        let shown = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
        // The number of the case stands for the value, which no failure shows.
        assert!(!shown.contains("synthetic"), "{case}: the output shows it");
        assert_eq!(output.status.code(), Some(1), "{case}: {shown}");
        let message = format!("verona run: invalid request: {REFUSAL}");
        // A second attempt could not help.
        assert_eq!(shown.matches(&message).count(), 1, "{case}: {shown}");
        assert!(provider.received_requests().await.unwrap().is_empty());
        assert!(log.exists());
        assert!(!holds_the_password(&fixture.root), "{case}: a file has it");
    }
}

#[tokio::test]
async fn a_model_request_goes_through_a_socks_proxy_and_no_file_has_the_password() {
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .mount(&provider)
        .await;
    let login = Some(("user", "synthetic@password"));
    let mut proxy = SocksProxy::start(*provider.address(), login).await.unwrap();
    // The second password is wrong, so the proxy refuses it.
    for (password, answered) in [("synthetic%40password", true), ("synthetic", false)] {
        let fixture = Fixture::new();
        let log = fixture.root.join("run.log");
        let value = format!("socks5h://user:{password}@{}", proxy.address());
        let output = fixture
            .command(&provider.uri())
            .env("HTTP_PROXY", value)
            .env("NO_PROXY", "")
            .args(["Hello", "--log-level", "trace", "--log-file"])
            .arg(&log)
            .output()
            .await
            .expect("run verona");
        let shown = String::from_utf8([output.stdout, output.stderr].concat()).unwrap();
        assert!(!shown.contains("synthetic"), "the output shows the value");
        assert_eq!(output.status.success(), answered, "{shown}");
        let expected = if answered {
            "Hello."
        } else {
            "SOCKS error: credentials not accepted"
        };
        assert!(shown.contains(expected), "{shown}");
        // The log has the lines of the HTTP client about the proxy.
        let written = std::fs::read_to_string(&log).unwrap();
        assert!(written.contains(&format!("proxy(socks5h://{}/)", proxy.address())));
        assert!(!holds_the_password(&fixture.root), "a file has the value");

        let asked = proxy.taken();
        let server = Asked {
            version: 5,
            host: Host::Address(provider.address().ip()),
            port: provider.address().port(),
        };
        assert_eq!(!asked.is_empty(), answered);
        assert!(asked.iter().all(|asked| *asked == server), "{asked:?}");
    }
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
        _ => panic!("two tool calls"),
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
