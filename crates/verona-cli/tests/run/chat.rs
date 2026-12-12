//! Run with a provider, limits and model declared only in host settings (#157).

use super::*;

fn config(f: &Fixture, base: &str, auth: &str, tools: bool) {
    let path = f.0.join("home/config");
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

fn frame(delta: &Value, reason: Option<&str>) -> String {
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
    std::fs::write(f.0.join("input.txt"), "fixture outcome").unwrap();
    std::fs::create_dir_all(f.0.join(".verona")).unwrap();
    std::fs::write(
        f.0.join(".verona/config.toml"),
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
    let path = f.0.join("home/config/config.toml");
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
    assert!(!String::from_utf8_lossy(&error.stderr).contains("host-application"));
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
