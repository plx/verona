//! An editor hears what is wrong with the host's setup without a path or a
//! value (#1476).
use super::*;
use crate::serve::setup_errors::{check_public, faults};

#[tokio::test]
async fn an_editor_hears_what_is_wrong_with_the_setup_without_a_path_or_a_value() {
    let fixture = Fixture::new();
    std::fs::create_dir(fixture.root.join(".git")).expect("Git directory");
    let mut editor = Editor::start(&fixture, "http://127.0.0.1:1");
    editor.init().await;
    let cwd = fixture.root.canonicalize().expect("workspace");
    let new = json!({"cwd":cwd,"mcpServers":[]});
    let mut id = 1;
    for fault in faults(&fixture) {
        fault.apply();
        id += 1;
        let frame = json!({"jsonrpc":"2.0","id":id,"method":"session/new","params":new});
        editor.send(frame).await;
        let reply = editor.until_or_error(|frame| frame["id"] == id).await;
        assert_eq!(reply["id"], id, "{reply}");
        check_public(&fixture, &reply.to_string());
        assert_eq!(reply["error"]["message"], fault.message, "{reply}");
        fault.repair();
    }
    let opened = editor.request(id + 1, "session/new", new).await;
    assert!(opened["sessionId"].is_string(), "{opened}");
    editor.close().await;
}
