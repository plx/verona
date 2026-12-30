//! An editor gets both questions of a call that needs two approvals (#1460).
use super::*;

// Asks to open a scope, then greets once the request carries the tool's result.
fn scope_turn(request: &wiremock::Request) -> ResponseTemplate {
    let payload: Value = request.body_json().expect("provider request");
    let sse = if payload["messages"].as_array().expect("messages").len() == 1 {
        response_with(
            &json!({"type":"tool_use","id":"open-1","name":"scope_enter","input":{}}),
            &json!({"type":"input_json_delta","partial_json":json!({"goal":"Inspect the fixture."}).to_string()}),
            "tool_use",
        )
    } else {
        response()
    };
    ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
}

fn choose(permission: &Value, option: &str) -> Value {
    json!({"jsonrpc":"2.0","id":permission["id"],"result":{
        "outcome":{"outcome":"selected","optionId":option}
    }})
}

/// Runs one turn with the default settings, in which the model opens a scope.
/// The person allows the first question, and the editor sends that answer
/// again once the second question is open. Returns how the call ended, after
/// the person chose `second` for the second question.
async fn open_scope(second: &str) -> Value {
    let provider = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(scope_turn)
        .expect(2)
        .mount(&provider)
        .await;
    let fixture = Fixture::new();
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
                "sessionId":session,"prompt":[{"type":"text","text":"Open a scope."}]
            }}),
        )
        .await;
    let run = editor
        .until(|f| f["method"] == "session/request_permission")
        .await;
    editor.send(choose(&run, "allow")).await;
    let change = editor
        .until(|f| f["method"] == "session/request_permission")
        .await;
    assert_ne!(change["id"], run["id"]);
    let [first, last] = [&run, &change].map(|question| &question["params"]["toolCall"]);
    assert_ne!(first["content"], last["content"]);
    // Both questions are about one call, so the editor shows one tool call.
    assert_eq!(first["toolCallId"], last["toolCallId"]);

    // Verona reads frames in order, so it has the repeated answer first.
    editor.send(choose(&run, "allow")).await;
    editor.send(choose(&change, second)).await;
    let reply = editor
        .until(|f| f["id"] == 3 && f.get("method").is_none())
        .await;
    assert_eq!(reply["result"]["stopReason"], "end_turn");
    assert_eq!(editor.withdrawals, Vec::<Value>::new());

    let calls: Vec<_> = editor
        .updates
        .iter()
        .filter(|update| update["sessionUpdate"] == "tool_call")
        .collect();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["toolCallId"], first["toolCallId"]);
    let ended: Vec<_> = editor
        .updates
        .iter()
        .filter(|update| {
            update["sessionUpdate"] == "tool_call_update"
                && update["toolCallId"] == first["toolCallId"]
                && (update["status"] == "completed" || update["status"] == "failed")
        })
        .cloned()
        .collect();
    let [ended] = <[Value; 1]>::try_from(ended).expect("the call ends once");
    let entered = editor.text().contains("Entered scope");
    assert_eq!(entered, ended["status"] == "completed");
    editor.close().await;
    ended
}

#[tokio::test]
async fn an_editor_can_allow_both_questions_of_a_call_that_opens_a_scope() {
    assert_eq!(open_scope("allow").await["status"], "completed");
}

#[tokio::test]
async fn an_answer_to_the_first_question_does_not_settle_the_second() {
    let ended = open_scope("deny").await;
    assert_eq!(ended["status"], "failed");
    assert!(
        ended["content"]
            .to_string()
            .contains("Scope proposal denied."),
        "{ended}"
    );
}
