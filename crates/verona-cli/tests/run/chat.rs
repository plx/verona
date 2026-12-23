//! Run with a provider, limits and model declared only in host settings (#157).

use super::*;

fn config(f: &Fixture, base: &str, auth: &str, tools: bool) {
    let path = f.root.join("home/config");
    std::fs::create_dir_all(&path).expect("create host directory");
    let body = format!(
        r#"
[chat_completions.lab]
base_url="{base}/deploy/v1"
auth="{auth}"
headers={{"X-App"="host-application"}}

[chat_completions.lab.models."company/demo:tag"]
context_window=256000
output_limit=4096
tools={tools}

[providers.priority]
global=["lab"]

[providers.lab.roles.main]
model="company/demo:tag"
params={{temperature=0.25}}

[credentials.lab]
env=["VERONA_TEST_LAB_KEY"]
"#
    );
    std::fs::write(path.join("config.toml"), body).expect("write provider settings");
}

fn command(f: &Fixture, name: &str) -> Command {
    let mut cmd = f.subcommand("http://127.0.0.1:1", name);
    cmd.env_remove("ANTHROPIC_API_KEY")
        .env_remove("VERONA_TEST_LAB_KEY");
    cmd
}

async fn success(cmd: &mut Command) -> Value {
    let out = cmd.output().await.expect("start CLI");
    assert!(
        out.status.success(),
        "{} {}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    serde_json::from_slice(&out.stdout).expect("command JSON")
}

pub(super) fn frame(delta: &Value, reason: Option<&str>) -> String {
    let packet = json!({"id":"reply","choices":[{"index":0,"delta":delta,"finish_reason":reason}]});
    format!("data: {packet}\n\n")
}

fn respond(request: &wiremock::Request) -> ResponseTemplate {
    let body: Value = request.body_json().expect("semantic body");
    assert_eq!(body["model"], "company/demo:tag");
    assert_eq!(body["temperature"], 0.25);
    assert!(
        body["tools"]
            .as_array()
            .expect("function tools")
            .iter()
            .any(|t| t["function"]["name"] == "read")
    );
    let rows = body["messages"].as_array().expect("messages array");
    assert!(rows.iter().any(|m| m["role"] == "system"));
    let mut data = if let Some(result) = rows.iter().find(|m| m["role"] == "tool") {
        assert_eq!(result["tool_call_id"], "read-1");
        assert!(
            result["content"]
                .as_str()
                .expect("tool result text")
                .contains("fixture outcome")
        );
        let assistant = rows
            .iter()
            .find(|m| m["tool_calls"][0]["id"] == "read-1")
            .expect("corresponding assistant call");
        assert_eq!(
            assistant["tool_calls"][0]["function"]["arguments"],
            r#"{"path":"input.txt"}"#
        );
        frame(&json!({"content":"Read it."}), Some("stop"))
    } else {
        let first = json!({"role":"assistant","tool_calls":[{"index":0,"id":"read-1","type":"function","function":{"name":"read","arguments":"{\"path\":\"inp"}}]});
        let second = json!({"tool_calls":[{"index":0,"function":{"arguments":"ut.txt\"}"}}]});
        frame(&first, None) + &frame(&second, Some("tool_calls"))
    };
    data += "data: [DONE]\n\n";
    ResponseTemplate::new(200).set_body_raw(data, "text/event-stream")
}

#[tokio::test]
async fn configured_transport_handles_a_real_tool_round_and_pinned_resume() {
    let server = MockServer::start().await;
    let f = Fixture::new();
    config(&f, &server.uri(), "none", true);
    std::fs::write(f.root.join("input.txt"), "fixture outcome").unwrap();
    std::fs::create_dir_all(f.root.join(".verona")).unwrap();
    std::fs::write(
        f.root.join(".verona/config.toml"),
        r#"
[chat_completions.lab]
base_url="http://127.0.0.1:0"
auth="bearer"
headers={"X-App"="project-header"}
"#,
    )
    .unwrap();
    Mock::given(method("POST"))
        .and(path("/deploy/v1/chat/completions"))
        .and(header("X-App", "host-application"))
        .respond_with(respond)
        .expect(3)
        .mount(&server)
        .await;
    let selected = success(command(&f, "models").args(["resolve", "main", "--json"])).await;
    assert_eq!(selected["provider"], "lab");
    let report = success(command(&f, "doctor").arg("--json")).await;
    for name in ["credentials.lab", "role.main"] {
        assert!(
            report["checks"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["name"] == name && c["status"] == "ok")
        );
    }
    let run = success(command(&f, "run").args(["Read input.txt", "--output-format", "json"])).await;
    assert_eq!(run["text"], "Read it.");
    let id = run["session"].as_str().unwrap();
    // New runs no longer meet the role's requirement. A cold reopen must
    // keep the model capabilities the original session was created with.
    config(&f, &server.uri(), "none", false);
    assert!(
        !command(&f, "models")
            .args(["resolve", "main"])
            .output()
            .await
            .unwrap()
            .status
            .success()
    );
    let _ =
        success(command(&f, "sessions").args(["resume", id, "--prompt", "Again.", "--json"])).await;
    for request in server.received_requests().await.unwrap() {
        assert!(!request.headers.contains_key("authorization"));
        assert!(!String::from_utf8_lossy(&request.body).contains("host-application"));
    }
}

#[tokio::test]
async fn custom_bearer_uses_its_own_credential_and_validation_rejects_reserved_headers() {
    let server = MockServer::start().await;
    let f = Fixture::new();
    config(&f, &server.uri(), "bearer", true);
    let missing = command(&f, "run").arg("hello").output().await.unwrap();
    assert!(!missing.status.success());
    let reply = frame(&json!({"content":"hello"}), Some("stop")) + "data: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/deploy/v1/chat/completions"))
        .and(header("Authorization", "Bearer fixture-lab-key"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(reply, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let out = command(&f, "run")
        .env("VERONA_TEST_LAB_KEY", "fixture-lab-key")
        .args(["hello", "--output-format", "stream-json"])
        .output()
        .await
        .expect("run chat");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let id = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .find_map(|line| {
            let event: ClientEvent = serde_json::from_str(line).unwrap();
            if let ClientEvent::Durable(row) = event
                && let verona_protocol::event::Durable::InvocationStarted { invocation, .. } =
                    &row.event
            {
                return Some(invocation.to_string());
            }
            None
        })
        .expect("invocation identity");
    let inspected = success(command(&f, "inspect").args(["invocation", &id, "--json"])).await;
    let saved = inspected.to_string();
    assert!(!saved.contains("fixture-lab-key") && !saved.contains("host-application"));
    let path = f.root.join("home/config/config.toml");
    std::fs::write(
        &path,
        std::fs::read_to_string(&path)
            .unwrap()
            .replace("X-App", "Authorization"),
    )
    .unwrap();
    let error = command(&f, "config")
        .arg("validate")
        .output()
        .await
        .unwrap();
    assert!(!error.status.success());
    let shown = String::from_utf8_lossy(&error.stderr);
    assert!(
        shown.contains(
            " (user layer): key `chat_completions.lab.headers`: \
             invalid or reserved Chat Completions header"
        ),
        "{shown}"
    );
    assert!(!shown.contains("host-application"), "{shown}");
}

#[tokio::test]
async fn a_streamed_refusal_reaches_the_client_and_cold_conversation_history() {
    let server = MockServer::start().await;
    let f = Fixture::new();
    config(&f, &server.uri(), "none", true);
    Mock::given(method("POST"))
        .and(path("/deploy/v1/chat/completions"))
        .respond_with(|request: &wiremock::Request| {
            let body: Value = request.body_json().expect("chat request");
            let messages = body["messages"].as_array().expect("chat history");
            let reply = if messages.iter().any(|m| m["role"] == "assistant") {
                frame(&json!({"content":"Second reply."}), Some("stop"))
            } else {
                frame(&json!({"refusal":"No "}), None)
                    + &frame(&json!({"refusal":"thanks."}), Some("stop"))
            };
            ResponseTemplate::new(200).set_body_raw(reply + "data: [DONE]\n\n", "text/event-stream")
        })
        .expect(2)
        .mount(&server)
        .await;
    let out = command(&f, "run")
        .args(["Hello", "--output-format", "json"])
        .output()
        .await
        .unwrap();
    let run: Value = serde_json::from_slice(&out.stdout).expect("refusal result");
    assert_eq!(run["status"], "stopped");
    assert_eq!(run["text"], "No thanks.");
    let id = run["session"].as_str().unwrap();
    let _ =
        success(command(&f, "sessions").args(["resume", id, "--prompt", "Again.", "--json"])).await;
    let requests = server.received_requests().await.unwrap();
    let second: Value = requests[1].body_json().expect("resumed request");
    assert!(
        second["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "assistant" && m["content"] == "No thanks.")
    );
}

fn small_window(req: &wiremock::Request, turn: usize) -> ResponseTemplate {
    let body: Value = req.body_json().expect("profiled chat body");
    assert_eq!(body["max_tokens"], 512);
    assert!(body.get("max_completion_tokens").is_none());
    let declared = |name: &str| {
        body["tools"]
            .as_array()
            .expect("declared tools")
            .iter()
            .any(|t| t["function"]["name"] == name)
    };
    assert!(declared("read") && declared("tool_search") && declared("call_tool"));
    assert!(!declared("list") && !declared("grep"));
    let rows = body["messages"].as_array().expect("conversation");
    let result = |id: &str| {
        rows.iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == id)
            .expect("recorded result")["content"]
            .as_str()
            .expect("result text")
    };
    let call = |id: &str, name: &str, arguments: Value| {
        frame(
            &json!({"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}}]}),
            Some("tool_calls"),
        )
    };
    let response = match turn {
        0 => frame(
            &json!({"tool_calls":[{"type":"function","function":{"name":"read","arguments":"{\"path\":\"input.txt\"}"}}]}),
            Some("tool_calls"),
        ),
        1 => {
            assert!(result("local-reply-0").contains("local fixture"));
            frame(&json!({"content":"Read locally."}), Some("stop"))
        }
        2 => call("find", "tool_search", json!({"query":"list"})),
        3 => {
            assert!(result("find").contains("list"));
            call(
                "list-1",
                "call_tool",
                json!({"name":"list","arguments":{"depth":1}}),
            )
        }
        4 => {
            assert!(result("list-1").contains("input.txt"));
            frame(&json!({"content":"Listed."}), Some("stop"))
        }
        _ => panic!("unexpected dispatch"),
    };
    ResponseTemplate::new(200).set_body_raw(response + "data: [DONE]\n\n", "text/event-stream")
}

#[tokio::test]
async fn discovery_is_explicit_and_the_profile_reaches_a_real_run() {
    let f = Fixture::new();
    let server = MockServer::start().await;
    let base = format!("{}/v1", server.uri());
    Mock::given(method("GET"))
        .and(path("/api/ps"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models":[
            {"model":"company/demo:tag","context_length":8192}
        ]})))
        .expect(1)
        .mount(&server)
        .await;
    let found = success(command(&f, "models").args([
        "discover",
        "--server",
        "ollama",
        "--base-url",
        &base,
        "--json",
    ]))
    .await;
    assert_eq!(
        found,
        json!({"profile":"ollama","models":[{"id":"company/demo:tag","context_window":8192,"suggested_output_limit":2048}]})
    );
    let host = f.root.join("home/config/config.toml");
    assert!(!host.exists());
    config(&f, &server.uri(), "none", true);
    let settings = std::fs::read_to_string(&host)
        .unwrap()
        .replace("/deploy/v1", "/v1")
        .replace("auth=", "profile=\"ollama\"\nauth=")
        .replace(
            "context_window=256000\noutput_limit=4096",
            "context_window=8192",
        )
        .replace("temperature=0.25", "max_output_tokens=512");
    std::fs::write(&host, &settings).unwrap();
    let resolved = success(command(&f, "models").args(["resolve", "main", "--json"])).await;
    assert_eq!(resolved["provider"], "lab");
    let turn = std::sync::atomic::AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |req: &wiremock::Request| {
            small_window(req, turn.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
        })
        .expect(5)
        .mount(&server)
        .await;
    std::fs::write(f.root.join("input.txt"), "local fixture").unwrap();
    let run = success(command(&f, "run").args(["Read input.txt", "--output-format", "json"])).await;
    assert_eq!(run["text"], "Read locally.");
    // A fresh process should preserve the epoch's tool partition, even
    // when a new session would now have the full preamble.
    let id = run["session"].as_str().unwrap();
    std::fs::write(
        &host,
        settings.replace("context_window=8192", "context_window=32768"),
    )
    .unwrap();
    let resumed =
        success(command(&f, "sessions").args(["resume", id, "--prompt", "List files.", "--json"]))
            .await;
    assert_eq!(resumed["text"], "Listed.");
    // A window too small for even the fixed preamble must fail before POST.
    std::fs::write(
        &host,
        settings.replace("context_window=8192", "context_window=1024"),
    )
    .unwrap();
    let too_small = command(&f, "run").arg("Hello").output().await.unwrap();
    assert!(!too_small.status.success());
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 6);
    assert!(
        requests
            .iter()
            .all(|r| !r.headers.contains_key("authorization"))
    );
    for invalid in [
        settings.replace("profile=\"ollama\"", ""),
        settings.replace("context_window=8192", "context_window=1"),
        settings.replace(
            "context_window=8192",
            "context_window=8192\noutput_limit=8192",
        ),
        settings.replace(&base, "https://example.invalid/v1"),
    ] {
        std::fs::write(&host, invalid).unwrap();
        let out = command(&f, "config")
            .arg("validate")
            .output()
            .await
            .unwrap();
        assert!(!out.status.success());
    }
}
