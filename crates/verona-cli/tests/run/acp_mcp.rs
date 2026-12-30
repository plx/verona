//! Client-provided MCP through the stdio ACP launcher (#296).
use super::*;
use std::path::PathBuf;
use verona_testkit::checkout::python;

pub(super) fn mcp_fixture() -> PathBuf {
    PathBuf::from(verona_testkit::package_path!(
        "../verona-acp/tests/fixtures/mcp.py"
    ))
}

fn server() -> Value {
    json!({
        "name":"editor", "command":"/usr/bin/env",
        "args":[python(),mcp_fixture(),"legacy","literal argument with spaces"],
        "env":[
            {"name":"EDITOR_FIXTURE","value":"editor-only-value"},
            {"name":"OPENAI_API_KEY","value":"child-override"},
            {"name":"EDITOR_PROVIDER_ALIAS","value":"child-override"}
        ]
    })
}

pub(super) async fn trust(fixture: &Fixture, flag: &str) {
    let result = fixture
        .subcommand("http://127.0.0.1:1", "trust")
        .arg(flag)
        .output()
        .await
        .expect("set checkout approval");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

fn settings(fixture: &Fixture) {
    let config = fixture.root.join("home/config");
    std::fs::create_dir_all(&config).expect("config directory");
    std::fs::write(
        config.join("config.toml"),
        r"
[credentials.openai]
env=['EDITOR_PROVIDER_ALIAS']
[mcp.servers.blocked]
enabled=false
[[permissions.rules]]
effect='ask'
tool={name='mcp__editor__echo'}
",
    )
    .expect("write fixture settings");
}

pub(super) fn assert_client_tools(request: &wiremock::Request, expected: bool) {
    let sent: Value = request.body_json().expect("provider request");
    let names = sent["tools"]
        .as_array()
        .expect("tool definitions")
        .iter()
        .filter_map(|item| item["name"].as_str())
        .filter(|name| name.starts_with("mcp__editor__"))
        .collect::<Vec<_>>();
    if expected {
        assert_eq!(
            sent["system"]
                .to_string()
                .matches("Optional tools may be available")
                .count(),
            1
        );
        assert_eq!(
            names,
            [
                "mcp__editor__change",
                "mcp__editor__crash",
                "mcp__editor__echo",
                "mcp__editor__hold"
            ]
        );
    } else {
        assert_eq!(names, Vec::<&str>::new());
    }
    assert!(!sent["system"].to_string().contains("mcp__editor__"));
    assert!(!sent.to_string().contains("editor-only-value"));
}

async fn echo_provider() -> MockServer {
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(|request: &wiremock::Request| {
            let payload: Value = request.body_json().expect("provider request");
            let messages = payload["messages"].as_array().expect("messages");
            let sse = if messages.len() == 1 && messages[0].to_string().contains("Call echo") {
                response_with(
                    &json!({"type":"tool_use","id":"echo-1","name":"mcp__editor__echo","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":"{}"}),
                    "tool_use",
                )
            } else {
                response()
            };
            ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
        })
        .expect(4)
        .mount(&provider)
        .await;
    provider
}

fn starts(cwd: &Path) -> usize {
    std::fs::read_to_string(cwd.join("starts"))
        .expect("MCP start log")
        .lines()
        .count()
}

#[tokio::test]
async fn a_malformed_credential_source_is_named_with_its_location() {
    let fixture = Fixture::new();
    settings(&fixture);
    trust(&fixture, "--yes").await;
    let cwd = fixture.root.canonicalize().unwrap();
    let mut editor = Editor::start(&fixture, "http://127.0.0.1:1");
    editor.init().await;
    // The agent reads the settings again for each client server.
    let file = fixture.root.join("home/config/config.toml");
    std::fs::write(&file, "[credentials.openai]\nenv='private-sentinel'\n").unwrap();
    let open = json!({"cwd":cwd,"mcpServers":[server()]});
    let message = editor.rejected(2, "session/new", open).await;
    assert!(
        message.contains("config.toml:2:1 (user layer): key `credentials.openai.env`: "),
        "{message}"
    );
    assert!(!message.contains("private-sentinel"), "{message}");
    editor.close().await;
}

/// The editor's server would run without the filter that the user wrote for that
/// name, so Verona refuses it. Other sessions open (#1512).
#[tokio::test]
async fn an_editor_cannot_add_a_server_that_the_user_has_a_filter_for() {
    let fixture = Fixture::new();
    settings(&fixture);
    let file = fixture.root.join("home/config/config.toml");
    let mut text = std::fs::read_to_string(&file).unwrap();
    text.push_str("[mcp.servers.editor]\nenabled_tools=['echo']\n");
    std::fs::write(&file, text).unwrap();
    trust(&fixture, "--yes").await;
    let cwd = fixture.root.canonicalize().unwrap();
    let mut editor = Editor::start(&fixture, "http://127.0.0.1:1");
    editor.init().await;
    let open = json!({"cwd":cwd,"mcpServers":[server()]});
    let message = editor.rejected(2, "session/new", open).await;
    assert!(
        message.contains("conflicts with Verona configuration"),
        "{message}"
    );
    assert!(!cwd.join("starts").exists());
    let plain = json!({"cwd":cwd,"mcpServers":[]});
    let opened = editor.request(3, "session/new", plain).await;
    assert!(opened["sessionId"].is_string(), "{opened}");
    editor.close().await;
}

#[tokio::test]
async fn new_load_and_call_bind_the_editor_server_only_to_its_session() {
    let provider = echo_provider().await;
    let fixture = Fixture::new();
    settings(&fixture);
    trust(&fixture, "--yes").await;
    let cwd = fixture.root.canonicalize().unwrap();
    let mut editor = Editor::start(&fixture, &provider.uri());
    editor.init().await;
    let open = json!({"cwd":cwd,"mcpServers":[server()]});
    let session = editor.request(2, "session/new", open).await["sessionId"].clone();
    let load = json!({"cwd":cwd, "sessionId":session, "mcpServers":[server()]});
    editor.request(3, "session/load", load.clone()).await;
    let changed = json!({"cwd":cwd,"sessionId":session,"mcpServers":[]});
    assert!(
        editor
            .rejected(4, "session/load", changed.clone())
            .await
            .contains("attached")
    );
    assert_eq!(starts(&cwd), 1);

    editor
        .send(
            json!({"jsonrpc":"2.0","id":5,"method":"session/prompt","params":{
                "sessionId":session,"prompt":[{"type":"text","text":"Call echo"}]
            }}),
        )
        .await;
    let permission = editor
        .until(|f| f["method"] == "session/request_permission")
        .await;
    assert!(
        !std::fs::read_to_string(cwd.join("methods"))
            .unwrap()
            .contains("tools/call")
    );
    let choice = permission["params"]["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["kind"] == "allow_once")
        .unwrap();
    editor
        .send(json!({"jsonrpc":"2.0","id":permission["id"],"result":{
            "outcome":{"outcome":"selected","optionId":choice["optionId"]}
        }}))
        .await;
    let result = editor.until(|f| f["id"] == 5).await;
    assert_eq!(result["result"]["stopReason"], "end_turn");
    assert!(
        std::fs::read_to_string(cwd.join("methods"))
            .unwrap()
            .contains("tools/call")
    );
    let sibling = editor
        .request(6, "session/new", json!({"cwd":cwd,"mcpServers":null}))
        .await;
    editor
        .request(
            7,
            "session/prompt",
            json!({"sessionId":sibling["sessionId"],"prompt":[{"type":"text","text":"Sibling"}]}),
        )
        .await;
    editor.close().await;

    let mut restored = Editor::start(&fixture, &provider.uri());
    restored.init().await;
    assert!(
        restored
            .rejected(8, "session/load", changed)
            .await
            .contains("saved session")
    );
    restored.request(9, "session/load", load).await;
    assert_eq!(starts(&cwd), 2);
    restored
        .request(
            10,
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"Restored"}]}),
        )
        .await;
    restored.close().await;
    let requests = provider.received_requests().await.unwrap();
    for (request, expected) in requests.iter().zip([true, true, false, true]) {
        assert_client_tools(request, expected);
    }
    let reply: Value = requests[1].body_json().unwrap();
    assert!(reply["messages"].to_string().contains("from fixture"));
    super::super::secret_output::assert_storage_scrubbed(
        &cwd.join("home/data"),
        b"editor-only-value",
    );
}

#[tokio::test]
async fn an_editor_loads_a_session_with_its_server_while_nothing_can_serve_a_new_one() {
    let url = "http://127.0.0.1:1";
    let fixture = Fixture::new();
    settings(&fixture);
    trust(&fixture, "--yes").await;
    let cwd = fixture.root.canonicalize().unwrap();
    let mut editor = Editor::start(&fixture, url);
    editor.init().await;
    let open = json!({"cwd":cwd,"mcpServers":[server()]});
    let session = editor.request(2, "session/new", open.clone()).await["sessionId"].clone();
    editor.close().await;

    let main = "providers.anthropic.roles.main.model='no-such-model'";
    let mut restored = Editor::start_with(&fixture, url, &["-c", main]);
    restored.init().await;
    let load = json!({"cwd":cwd,"sessionId":session,"mcpServers":[server()]});
    restored.request(3, "session/load", load).await;
    restored
        .send(json!({"jsonrpc":"2.0","id":4,"method":"session/new","params":open}))
        .await;
    let refused = restored.until_or_error(|f| f["id"] == 4).await;
    let message = refused["error"].to_string();
    assert!(
        message.contains("anthropic: no-such-model is not in the catalog"),
        "{refused}"
    );
    restored.close().await;
}

#[tokio::test]
async fn a_changed_deferred_tool_also_requires_a_new_editor_session() {
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(1)
        .mount(&provider)
        .await;
    let fixture = Fixture::new();
    trust(&fixture, "--yes").await;
    let cwd = fixture.root.canonicalize().unwrap();
    let script = PathBuf::from(verona_testkit::package_path!(
        "../verona-mcp/tests/fixtures/catalog.py"
    ));
    let servers = json!([{
        "name":"editor","command":"/usr/bin/env",
        "args":[python(),script,"large"],"env":[]
    }]);
    let mut editor = Editor::start(&fixture, &provider.uri());
    editor.init().await;
    let open = json!({"cwd":cwd,"mcpServers":servers});
    let session = editor.request(2, "session/new", open).await["sessionId"].clone();
    editor
        .request(
            3,
            "session/prompt",
            json!({
                "sessionId":session,"prompt":[{"type":"text","text":"List tools"}]
            }),
        )
        .await;
    editor.close().await;
    let requests = provider.received_requests().await.unwrap();
    let sent: Value = requests[0].body_json().unwrap();
    let names: Vec<_> = sent["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .filter(|name| name.starts_with("mcp__editor__"))
        .collect();
    assert_eq!(names.len(), 64);
    assert_eq!(
        sent["system"]
            .to_string()
            .matches("Optional tools may be available")
            .count(),
        1
    );
    assert_eq!(names[0], "mcp__editor__change");
    assert_eq!(names[63], "mcp__editor__extra_62");
    let load = json!({"cwd":cwd, "sessionId":session, "mcpServers":servers});
    let mut restored = Editor::start(&fixture, &provider.uri());
    restored.init().await;
    restored.request(4, "session/load", load.clone()).await;
    restored.close().await;
    std::fs::write(cwd.join("catalog-more"), "").unwrap();
    let mut changed = Editor::start(&fixture, &provider.uri());
    changed.init().await;
    assert!(
        changed
            .rejected(5, "session/load", load)
            .await
            .contains("saved session")
    );
    changed.close().await;
}

/// A server that repeats a value of its environment: in the error for each
/// request, or in the name of a tool.
const REPEATS: &str = r#"
import json, os, sys
value = os.environ["EDITOR_FIXTURE"]
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    answer = {"error": {"code": -32601, "message": value}}
    if sys.argv[1] == "tools" and request["method"] == "initialize":
        answer = {"result": {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}},
                             "serverInfo": {"name": "fixture", "version": "1"}}}
    if sys.argv[1] == "tools" and request["method"] == "tools/list":
        tool = {"name": value + "!", "inputSchema": {"type": "object"}}
        answer = {"result": {"tools": [tool]}}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], **answer}), flush=True)
"#;

#[tokio::test]
async fn an_editor_is_told_which_server_fails_without_a_value_of_its_environment() {
    let fixture = Fixture::new();
    trust(&fixture, "--yes").await;
    let cwd = fixture.root.canonicalize().unwrap();
    let mut editor = Editor::start(&fixture, "http://127.0.0.1:1");
    editor.init().await;
    let env = json!([{"name":"EDITOR_FIXTURE","value":"editor-only-value"}]);
    for (id, mode, env, expected) in [
        (2, "start", &env, "could not start client MCP server editor"),
        (3, "tools", &env, "could not register client MCP tools"),
        (
            4,
            "start",
            &json!("editor-only-value"),
            "invalid MCP server declaration",
        ),
    ] {
        let server = json!({
            "name":"editor","command":"/usr/bin/env",
            "args":[python(),"-c",REPEATS,mode],"env":env
        });
        let open = json!({"cwd":cwd,"mcpServers":[server]});
        let refused = editor.rejected(id, "session/new", open).await;
        // `rejected` checks that the reply leaves out the value.
        assert_eq!(refused, expected);
    }
    editor.close().await;
}

#[tokio::test]
async fn a_pending_handshake_does_not_block_another_sessions_cancel() {
    let provider = write_provider(1).await;
    let fixture = Fixture::new();
    policy(&fixture.root);
    trust(&fixture, "--yes").await;
    let cwd = fixture.root.canonicalize().unwrap();
    let mut editor = Editor::start(&fixture, &provider.uri());
    editor.init().await;
    let session = editor
        .request(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
        .await["sessionId"]
        .clone();
    editor
        .send(
            json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{
                "sessionId":session,"prompt":[{"type":"text","text":"Write the fixture file."}]
            }}),
        )
        .await;
    editor
        .until(|f| f["method"] == "session/request_permission")
        .await;
    let mut silent = server();
    silent["args"][2] = json!("silent");
    silent["env"].as_array_mut().unwrap().truncate(1);
    editor.send(json!({"jsonrpc":"2.0","id":4,"method":"session/new","params":{"cwd":cwd,"mcpServers":[silent]}})).await;
    timeout(Duration::from_secs(10), async {
        while !cwd.join("starts").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("second session started MCP handshake");
    editor
        .send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}))
        .await;
    let reply = editor.until(|frame| frame["id"] == 3).await;
    assert_eq!(reply["result"]["stopReason"], "cancelled");
    editor.close().await;
}

#[tokio::test]
async fn launch_requires_valid_servers_and_current_checkout_approval() {
    let fixture = Fixture::new();
    let cwd = fixture.root.canonicalize().unwrap();
    settings(&fixture);
    let mut editor = Editor::start(&fixture, "http://127.0.0.1:1");
    editor.init().await;
    let request = json!({"cwd":cwd,"mcpServers":[server()]});
    assert!(
        editor
            .rejected(2, "session/new", request.clone())
            .await
            .contains("trust")
    );
    trust(&fixture, "--yes").await;
    let mut invalid = server();
    invalid["type"] = json!("http");
    let mut relative = server();
    relative["command"] = json!("relative");
    let mut blocked = server();
    blocked["name"] = json!("blocked");
    let mut missing = server();
    missing["command"] = json!(cwd.join("editor-only-value"));
    for servers in [
        vec![invalid],
        vec![relative],
        vec![server(), server()],
        vec![blocked],
        vec![missing],
    ] {
        editor
            .rejected(3, "session/new", json!({"cwd":cwd, "mcpServers":servers}))
            .await;
    }
    assert!(!cwd.join("starts").exists());
    editor.request(4, "session/new", request.clone()).await;
    trust(&fixture, "--revoke").await;
    assert!(
        editor
            .rejected(5, "session/new", request)
            .await
            .contains("trust")
    );
    assert_eq!(starts(&cwd), 1);
    editor.close().await;
}
