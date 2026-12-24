//! An editor gets the error of a failed turn once, as the reply to its prompt
//! (#1440).
use super::*;
use crate::failed_turns::{PROMPT, REFUSAL, REPORT, provider, recorded};

#[tokio::test]
async fn an_editor_gets_the_error_of_a_failed_turn_only_as_the_reply() {
    let fixture = Fixture::new();
    let server = provider().await;
    let session = recorded(&fixture, &server.uri()).await;
    let mut editor = Editor::start(&fixture, &server.uri());
    editor.init().await;
    let cwd = fixture.root.canonicalize().expect("workspace");
    let load = json!({"cwd":cwd,"sessionId":session,"mcpServers":[]});
    editor.request(2, "session/load", load).await;
    editor.updates.clear();

    let mut errors = Vec::new();
    for (id, text) in [(3, PROMPT), (4, "Fail.")] {
        let prompt = json!({"sessionId":session,"prompt":[{"type":"text","text":text}]});
        let frame = json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":prompt});
        editor.send(frame).await;
        let mut reply = editor.until_or_error(|frame| frame["id"] == id).await;
        assert_eq!(reply["id"], id, "{reply}");
        errors.push(reply["error"].take());
    }
    assert_eq!(errors[0], json!({"code":-32603,"message":REPORT}));
    let refusal = errors[1]["message"].as_str().expect("a message");
    assert_eq!(refusal.matches(REFUSAL).count(), 1, "{refusal}");

    // A turn that succeeds follows, so every update of the others is here.
    let prompt = json!({"sessionId":session,"prompt":[{"type":"text","text":"Count."}]});
    let reply = editor.request(5, "session/prompt", prompt).await;
    assert_eq!(reply["stopReason"], "end_turn");
    let updates = Value::from(editor.updates.clone()).to_string();
    for text in [REPORT, REFUSAL] {
        assert!(!updates.contains(text), "{updates}");
    }
    editor.close().await;
}
