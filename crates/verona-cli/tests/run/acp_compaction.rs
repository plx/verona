//! Live and reopened editor conversations across pressure relief (#701).

use super::*;
use crate::compaction::{fixture, historical_response};
use std::sync::atomic::{AtomicUsize, Ordering};

const HISTORY: &str = "Review historical checks.";
const CONTINUE: &str = "Continue the checks.";
const HANDOFF: &str = "Internal notes for the next request.";

async fn provider(fail: bool) -> MockServer {
    let server = MockServer::start().await;
    let turn = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let body = match turn.fetch_add(1, Ordering::SeqCst) {
                0 => historical_response(4_000),
                1 => {
                    let mut summary = response_with(
                        &json!({"type":"text","text":""}),
                        &json!({"type":"text_delta","text":HANDOFF}),
                        "end_turn",
                    );
                    if fail {
                        summary.truncate(summary.find("event: message_delta").expect("SSE stop"));
                    }
                    summary
                }
                _ => response(),
            };
            ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
        })
        .expect(if fail { 2 } else { 3 })
        .mount(&server)
        .await;
    server
}

fn prompt(id: &Value, text: &str) -> Value {
    json!({"sessionId":id,"prompt":[{"type":"text","text":text}]})
}

async fn load(f: &Fixture, url: &str, id: &Value) -> Editor {
    let mut editor = Editor::start(f, url);
    editor.init().await;
    let cwd = f.root.canonicalize().expect("workspace");
    editor
        .request(
            2,
            "session/load",
            json!({"cwd":cwd,"sessionId":id,"mcpServers":[]}),
        )
        .await;
    editor
}

// Ensure the handoff really reached the durable client stream, including
// the partial text in the interrupted case. Only the editor omits it.
async fn check_recording(f: &Fixture, id: &Value, fail: bool) {
    use futures::StreamExt;
    use std::sync::Arc;
    use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
    use verona_core::{api::SessionReader, session::SessionEnv};
    use verona_model::id::Seq;
    use verona_protocol::event::{ClientEvent, Durable, InvocationOutcome, OutputPart};
    use verona_store::{catalog::ModelIndexer, layout::ProjectStore, objects::FsObjectStore};

    let home = StorageLayout::under_home(f.root.join("home"));
    let project = home
        .project_data(&ProjectIdentity::resolve(&f.root).expect("fixture project"))
        .expect("project data");
    let store = Arc::new(ProjectStore::open(project.dir(), Arc::new(ModelIndexer)).expect("store"));
    let env = SessionEnv::new(
        Arc::<ProjectStore>::clone(&store),
        Arc::<FsObjectStore>::clone(store.objects()),
    );
    let id = serde_json::from_value(id.clone()).expect("session id");
    let reader = SessionReader::open(&env, id).expect("recorded session");
    let mut stream = reader.subscribe(Seq::ZERO).await.expect("replay");
    let mut handoffs = 0;
    while let Some(event) = stream.next().await {
        if let ClientEvent::Durable(frame) = event.expect("recorded event")
            && let Durable::InvocationFinished {
                outcome, output, ..
            } = frame.event
            && matches!(output.as_slice(), [OutputPart::Text { text }] if text == HANDOFF)
        {
            assert_eq!(matches!(outcome, InvocationOutcome::Failed { .. }), fail);
            handoffs += 1;
        }
    }
    assert_eq!(handoffs, 1);
}

async fn check_turn(f: &Fixture, server: &MockServer, id: &Value, fail: bool) {
    let url = server.uri();
    let mut editor = load(f, &url, id).await;
    assert_eq!(editor.text().matches("Historical evidence:").count(), 1);
    editor.updates.clear();
    editor
        .send(
            json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":prompt(id,CONTINUE)}),
        )
        .await;
    let reply = editor.until_or_error(|v| v["id"] == 3).await;
    assert_eq!(reply["id"], 3, "{reply}");
    if fail {
        assert!(reply.get("error").is_some(), "{reply}");
    } else {
        assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
    }
    let live = editor.text();
    editor.close().await;

    let reopened = load(f, &url, id).await;
    let history = reopened.text();
    let prompts: Vec<_> = reopened
        .updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "user_message_chunk")
        .filter_map(|u| u["content"]["text"].as_str())
        .collect();
    assert_eq!(prompts, [HISTORY, CONTINUE]);
    reopened.close().await;
    check_recording(f, id, fail).await;
    let requests = server.received_requests().await.expect("provider requests");
    let bodies: Vec<Value> = requests
        .iter()
        .map(|r| r.body_json().expect("request JSON"))
        .collect();
    assert_eq!(bodies[1]["model"], "claude-sonnet-5-6");
    assert!(bodies[1]["messages"].to_string().contains(CONTINUE));
    if !fail {
        assert_eq!(bodies[0]["model"], bodies[2]["model"]);
        let continued = bodies[2]["messages"].to_string();
        assert!(continued.contains(HANDOFF) && continued.contains(CONTINUE));
        assert!(!continued.contains("observed test output"));
    }
    assert!(!live.contains("Historical evidence:"));
    assert_eq!(history.matches("Historical evidence:").count(), 1);
    for output in [live, history] {
        assert_eq!(output.matches("Hello.").count(), usize::from(!fail));
        assert!(!output.contains(HANDOFF));
    }
}

#[tokio::test]
async fn pressure_handoffs_stay_out_of_live_and_loaded_chat_even_if_interrupted() {
    for fail in [false, true] {
        let f = fixture(200_000);
        let server = provider(fail).await;
        let mut editor = Editor::start(&f, &server.uri());
        editor.init().await;
        let cwd = f.root.canonicalize().unwrap();
        let new = editor
            .request(2, "session/new", json!({"cwd":cwd,"mcpServers":[]}))
            .await;
        let id = &new["sessionId"];
        let reply = editor
            .request(3, "session/prompt", prompt(id, HISTORY))
            .await;
        assert_eq!(reply["stopReason"], "end_turn");
        assert_eq!(editor.text().matches("Historical evidence:").count(), 1);
        editor.close().await;
        check_turn(&f, &server, id, fail).await;
    }
}

#[tokio::test]
async fn a_compaction_named_role_can_answer_before_and_after_a_real_handoff() {
    // Use the same model and role for all three requests. Only the second
    // invocation cites the hard pressure that selected its excerpts.
    let f = fixture(16_000);
    let server = provider(false).await;
    let first = f
        .command(&server.uri())
        .args(["--role", "compaction", "-o", "json", HISTORY])
        .output()
        .await
        .unwrap();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let result: Value = serde_json::from_slice(&first.stdout).unwrap();
    check_turn(&f, &server, &result["session"], false).await;
    for request in server.received_requests().await.unwrap() {
        assert_eq!(
            request.body_json::<Value>().unwrap()["model"],
            "claude-sonnet-5-6"
        );
    }
}
