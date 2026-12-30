//! Exercise MCP forms through the real native protocol and restart (#247).

use super::{
    Client, DEADLINE, Fixture, Mock, MockServer, ResponseTemplate, method, response,
    retry_recorded_answer, start_client,
};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};
use tokio::{
    io::BufReader,
    process::{Child, ChildStdin, ChildStdout},
    time::timeout,
};
use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
use verona_model::{
    id::{OperationId, SessionId},
    operation::OperationState,
};
use verona_store::{catalog::ModelIndexer, layout::ProjectStore, objects::ObjectStore};

type Wire = Client<BufReader<ChildStdout>, ChildStdin>;

async fn fixture(denied: bool) -> (Fixture, MockServer) {
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = req.body_json().expect("provider payload");
            let sse = if body["messages"].to_string().contains("tool_result") {
                response()
            } else {
                super::super::response_with(
                    &json!({
                        "type":"tool_use","id":"ask-remote","name":"mcp__travel__confirm","input":{}
                    }),
                    &json!({"type":"input_json_delta","partial_json":"{}"}),
                    "tool_use",
                )
            };
            ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
        })
        .mount(&model)
        .await;
    let f = Fixture::new();
    let script = PathBuf::from(verona_testkit::package_path!(
        "../verona-mcp/tests/fixtures/elicitation.py"
    ));
    let dir = f.root.join(".verona");
    std::fs::create_dir_all(&dir).expect("create project configuration directory");
    let deny = if denied {
        "[[permissions.rules]]\neffect='deny'\ntool={name='ask_user'}"
    } else {
        ""
    };
    std::fs::write(
        dir.join("config.toml"),
        format!(
            r"
[mcp.servers.travel]
command={}
args=['{}','modern']
[[permissions.rules]]
effect='allow'
tool={{name='mcp__travel__confirm'}}
{deny}
",
            json!(verona_testkit::checkout::python()),
            script.display()
        ),
    )
    .expect("configure MCP test server");
    let trusted = f
        .subcommand(&model.uri(), "trust")
        .arg("--yes")
        .output()
        .await
        .expect("approve checkout");
    assert!(trusted.status.success());
    (f, model)
}

async fn start(f: &Fixture, url: &str, deadline: u64) -> (Child, Wire, Value) {
    let mut command = f.subcommand(url, "serve");
    command.args([
        "--stdio",
        "-c",
        "ask_user.default_option=3",
        "-c",
        &format!("ask_user.timeout_ms={deadline}"),
    ]);
    let (child, mut client) = start_client(&mut command);
    client
        .send(
            1,
            "initialize",
            json!({"version":1,"capabilities":["structured_questions"]}),
        )
        .await;
    client.until(|frame| frame["id"] == 1).await;
    client
        .send(2, "session/start_session", json!({"command_id":"start"}))
        .await;
    let session = client.until(|frame| frame["id"] == 2).await["result"]["session"].clone();
    client
        .send(3, "session/subscribe", json!({"session":session}))
        .await;
    client.until(|frame| frame["id"] == 3).await;
    client.send(4,"session/send_message",json!({"command_id":"ask","session":session,"content":[{"kind":"text","text":"Confirm my choice."}]})).await;
    (child, client, session)
}

async fn pending(client: &mut Wire) -> Value {
    let frame = client
        .until(|frame| {
            assert_ne!(
                frame["params"]["event"]["type"], "tool_call_finished",
                "{frame}"
            );
            frame["method"] == "session/questions" && frame["params"]["pending"][0].is_object()
        })
        .await;
    frame["params"]["pending"][0].clone()
}

fn calls(f: &Fixture) -> Vec<Value> {
    std::fs::read_to_string(f.root.join("elicitation.jsonl"))
        .expect("MCP wire trace")
        .lines()
        .map(|line| serde_json::from_str(line).expect("MCP request"))
        .collect()
}

fn operations(
    f: &Fixture,
    session: &Value,
    expected: OperationState,
    forms: &[(&Value, OperationState)],
) {
    let layout = StorageLayout::under_home(f.root.join("home"));
    let project = layout
        .project_data(&ProjectIdentity::resolve(&f.root).expect("fixture checkout"))
        .expect("project data");
    let store = ProjectStore::open(project.dir(), Arc::new(ModelIndexer)).expect("open project");
    let session: SessionId = session
        .as_str()
        .expect("session string")
        .parse()
        .expect("session ID");
    let state = store.load_session(session).expect("replay session");
    let parent = state
        .operations
        .records()
        .find(|op| op.origin_invocation_id.is_some())
        .expect("MCP parent");
    assert_eq!(parent.state, expected);
    assert_eq!(state.operations.records().count(), forms.len() + 1);
    for (operation, status) in forms {
        let id: OperationId = operation
            .as_str()
            .expect("form ID string")
            .parse()
            .expect("operation ID");
        let op = state.operations.get(id).expect("form operation");
        assert_eq!(op.state, *status);
        assert_eq!(op.anchor, parent.anchor);
        assert!(op.origin_invocation_id.is_none());
        let request = store
            .objects()
            .get(op.request_ref.as_digest())
            .expect("form record");
        assert_eq!(
            serde_json::from_slice::<Value>(&request.bytes).expect("recorded request payload"),
            json!({"kind":"mcp_input_required","operation":parent.id})
        );
    }
}

async fn stop(mut child: Child, client: Wire) {
    drop(client);
    assert!(
        timeout(DEADLINE, child.wait())
            .await
            .expect("native process exit deadline")
            .expect("native process status")
            .success()
    );
}

async fn finished(client: &mut Wire) {
    client
        .until(|frame| {
            frame["params"]["event"]["type"] == "invocation_finished"
                && frame["params"]["event"]["output"]
                    .to_string()
                    .contains("Hello.")
        })
        .await;
}

async fn rejected(client: &mut Wire, session: &Value, operation: &Value, id: u32, answer: Value) {
    client
        .send(
            id,
            "session/answer_question",
            json!({
                "command_id":format!("rejected-{id}"),"session":session,
                "operation":operation, "answer":answer
            }),
        )
        .await;
    timeout(DEADLINE, async {
        while let Some(line) = client.lines.next_line().await.expect("native reply") {
            let frame: Value = serde_json::from_str(&line).expect("JSON-RPC frame");
            if frame["id"] == id {
                assert!(frame["error"].is_object(), "{frame}");
                return;
            }
        }
        panic!("no answer rejection");
    })
    .await
    .expect("answer rejection deadline");
}

#[tokio::test]
async fn pending_operation_and_answer_receipts_survive_two_rounds_and_restart() {
    use OperationState::{Completed, Requested, Running};
    let (f, model) = fixture(false).await;
    let (child, mut client, session) = start(&f, &model.uri(), 15_000).await;
    let first = pending(&mut client).await;
    let text = first["question"].as_str().expect("form text");
    assert!(text.contains("travel") && text.contains("Fixture asks for city"));
    assert_eq!(first["options"], json!(["Decline", "Cancel"]));
    let city = &first["operation"];
    rejected(
        &mut client,
        &session,
        city,
        40,
        json!({"kind":"text","text":"Z"}),
    )
    .await;
    rejected(
        &mut client,
        &session,
        city,
        41,
        json!({"kind":"text","text":"fixture-only-key"}),
    )
    .await;
    operations(&f, &session, Running, &[(city, Requested)]);
    assert_eq!(calls(&f).len(), 1);
    client
        .send(
            5,
            "session/answer_question",
            json!({"command_id":"choice","session":session,
        "operation":city,"answer":{"kind":"text","text":"Veronetta"}}),
        )
        .await;
    let second = pending(&mut client).await;
    let confirm = &second["operation"];
    assert_ne!(confirm, city);
    assert_eq!(second["options"][2], r#"Send {"send":true}"#);
    operations(
        &f,
        &session,
        Running,
        &[(city, Completed), (confirm, Requested)],
    );
    assert_eq!(calls(&f).len(), 2);
    rejected(
        &mut client,
        &session,
        city,
        6,
        json!({"kind":"option","number":3}),
    )
    .await;
    assert_eq!(calls(&f).len(), 2);
    client
        .send(
            7,
            "session/answer_question",
            json!({"command_id":"confirm","session":session,
        "operation":confirm,"answer":{"kind":"option","number":3}}),
        )
        .await;
    finished(&mut client).await;
    stop(child, client).await;
    let trace = calls(&f);
    assert_continuations(&trace);
    let sent = model.received_requests().await.expect("provider requests");
    assert_eq!(sent.len(), 2);
    let messages =
        sent[1].body_json::<Value>().expect("last provider call")["messages"].to_string();
    assert!(messages.contains("form finished"));
    for private in ["Fixture asks for", "Veronetta", "opaque", "ask_user"] {
        assert!(!messages.contains(private), "{messages}");
    }
    retry_recorded_answer(&f, &model.uri(), &session, city, "Veronetta").await;
    assert_eq!(calls(&f), trace);
    operations(
        &f,
        &session,
        Completed,
        &[(city, Completed), (confirm, Completed)],
    );
}

fn assert_continuations(trace: &[Value]) {
    assert_eq!(trace.len(), 4);
    for (i, call) in trace.iter().enumerate() {
        assert!(trace[..i].iter().all(|earlier| earlier["id"] != call["id"]));
        let request = &call["params"];
        assert_eq!(request["name"], "confirm");
        assert_eq!(request["arguments"], json!({}));
        assert_eq!(
            request["_meta"]["io.modelcontextprotocol/clientCapabilities"]["elicitation"],
            json!({"form":{}})
        );
    }
    assert_eq!(
        trace[1]["params"]["inputResponses"],
        json!({"place":{"action":"accept","content":{"city":"Veronetta"}}})
    );
    assert_eq!(
        trace[2]["params"]["inputResponses"],
        json!({"choice":{"action":"accept","content":{"send":true}}})
    );
    assert!(trace[3]["params"].get("inputResponses").is_none());
}

#[tokio::test]
async fn timeout_and_interruption_withdraw_the_form_without_a_default_answer() {
    use OperationState::{Cancelled, Failed};
    for interrupt in [false, true] {
        let (f, model) = fixture(false).await;
        let (child, mut client, session) =
            start(&f, &model.uri(), if interrupt { 15_000 } else { 500 }).await;
        let first = pending(&mut client).await;
        if interrupt {
            client
                .send(
                    5,
                    "session/interrupt",
                    json!({"session":session,"command_id":"stop"}),
                )
                .await;
            client
                .until(|frame| frame["params"]["event"]["type"] == "tool_call_finished")
                .await;
        } else {
            finished(&mut client).await;
        }
        stop(child, client).await;
        operations(
            &f,
            &session,
            if interrupt { Cancelled } else { Failed },
            &[(&first["operation"], Cancelled)],
        );
        assert_eq!(calls(&f).len(), 1);
    }
}

#[tokio::test]
async fn an_ask_user_denial_prevents_external_questions() {
    let (f, model) = fixture(true).await;
    let (child, mut client, session) = start(&f, &model.uri(), 500).await;
    finished(&mut client).await;
    stop(child, client).await;
    operations(&f, &session, OperationState::Failed, &[]);
    assert_eq!(calls(&f).len(), 1);
    let sent = model
        .received_requests()
        .await
        .expect("recorded HTTP requests");
    assert!(
        sent[1].body_json::<Value>().expect("provider payload")["messages"]
            .to_string()
            .contains("ask_user is not allowed")
    );
}

#[tokio::test]
async fn reopening_an_interrupted_form_marks_the_call_unknown_and_never_resends() {
    use OperationState::{Cancelled, Unknown};
    let (f, model) = fixture(false).await;
    let (mut child, mut client, session) = start(&f, &model.uri(), 15_000).await;
    let first = pending(&mut client).await;
    child.kill().await.expect("simulate dropped writer");
    drop(client);
    let (child, mut client) = super::stdio(&f, &model.uri(), true);
    client
        .send(
            1,
            "initialize",
            json!({"version":1,"capabilities":["structured_questions"]}),
        )
        .await;
    client.until(|frame| frame["id"] == 1).await;
    client
        .send(
            2,
            "session/resume_session",
            json!({"session":session,"command_id":"reopen"}),
        )
        .await;
    client.until(|frame| frame["id"] == 2).await;
    rejected(
        &mut client,
        &session,
        &first["operation"],
        3,
        json!({"kind":"text","text":"invalid late response"}),
    )
    .await;
    stop(child, client).await;
    operations(&f, &session, Unknown, &[(&first["operation"], Cancelled)]);
    assert_eq!(calls(&f).len(), 1);
}

#[tokio::test]
async fn headless_calls_do_not_offer_forms_or_apply_defaults() {
    let (f, model) = fixture(false).await;
    let output = f.run(&model.uri(), "json").await;
    assert!(output.status.success());
    let trace = calls(&f);
    assert_eq!(trace.len(), 1);
    assert!(
        trace[0]["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"]
            .get("elicitation")
            .is_none()
    );
}
