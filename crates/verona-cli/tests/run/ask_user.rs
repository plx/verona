//! Exercise configured and interactive ask-user receipts through real processes (#229).
use super::{Fixture, Mock, MockServer, ResponseTemplate, method, response, response_with};
use serde_json::{Value, json};
use std::sync::Arc;
use verona_model::refs::ActorRef;

pub(super) async fn provider() -> MockServer {
    let provider = MockServer::start().await;
    Mock::given(method("POST")).respond_with(|req:&wiremock::Request|{
        let body:Value=req.body_json().expect("provider JSON");
        let sse=if body["messages"].to_string().contains("tool_result") {response()} else {
            let args=json!({"question":"Which color?","options":["Ocean","Forest"],"allow_free_text":true});
            response_with(&json!({"type":"tool_use","id":"choose","name":"ask_user","input":{}}),
                &json!({"type":"input_json_delta","partial_json":args.to_string()}),"tool_use")
        };
        ResponseTemplate::new(200).set_body_raw(sse,"text/event-stream")
    }).expect(2).mount(&provider).await;
    provider
}

pub(super) fn assert_recorded(fixture: &Fixture, actor: &ActorRef, expected: &str) {
    use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
    use verona_model::{id::Seq, message::MessageReceived};
    use verona_store::{
        catalog::ModelIndexer,
        journal::Journal,
        layout::ProjectStore,
        objects::{Digest, ObjectStore},
    };
    let layout = StorageLayout::under_home(fixture.root.join("home"));
    let project = layout
        .project_data(&ProjectIdentity::resolve(&fixture.root).expect("fixture identity"))
        .expect("project data");
    let store = ProjectStore::open(project.dir(), Arc::new(ModelIndexer)).expect("project store");
    let sessions = store.session_ids().expect("open session IDs");
    let mut receipts = vec![];
    for session in sessions {
        for row in store
            .read_events(&session, Seq::ZERO)
            .expect("read journal")
        {
            if row.kind.as_str() == "message.received" {
                let receipt: MessageReceived =
                    serde_json::from_value(row.data).expect("typed message receipt");
                let object = store
                    .objects()
                    .get(&Digest::from_bytes(*receipt.content_ref.digest()))
                    .expect("read message object");
                let value = String::from_utf8(object.bytes).expect("UTF-8 content object");
                if value.contains("answer to ask_user") {
                    receipts.push((receipt.from, value));
                }
            }
        }
    }
    assert_eq!(receipts.len(), 1, "{receipts:?}");
    assert_eq!(&receipts[0].0, actor);
    assert!(receipts[0].1.contains(expected), "{receipts:?}");
}

#[tokio::test]
async fn headless_default_reaches_the_model_and_is_recorded_as_a_harness_message() {
    let provider = provider().await;
    let fixture = Fixture::new();
    let result = fixture
        .command(&provider.uri())
        .args([
            "-c",
            "ask_user.default_option=2",
            "--output-format",
            "stream-json",
            "Ask about the color.",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stream = String::from_utf8(result.stdout).unwrap();
    assert!(stream.contains("headless_default"), "{stream}");
    let calls = provider.received_requests().await.unwrap();
    assert!(
        calls.last().unwrap().body_json::<Value>().unwrap()["messages"]
            .to_string()
            .contains("Forest")
    );
    assert_recorded(&fixture, &ActorRef::Harness, "Forest");
}
