//! An editor gets a live notice as it gets a recorded one (#1455).
use super::*;
use crate::login_environment::{ALLOW, ENABLED, command, execute, fixture, model, no_paths};

#[tokio::test]
async fn an_editor_learns_once_that_the_login_environment_was_not_captured() {
    let model = model().await;
    let url = &model.uri();
    let limits = "[budgets.session]\niterations=3\n";
    let f = fixture("exit 8", &format!("{ALLOW}{ENABLED}{limits}"));
    execute(command(&f, url, "trust").arg("--yes")).await;
    let cwd = f.root.canonicalize().expect("workspace");
    let mut editor = Editor::launch(command(&f, url, "serve").arg("--acp"));
    editor.init().await;
    let open = json!({"cwd":cwd,"mcpServers":[]});
    let opened = editor.request(2, "session/new", open).await;
    let prompt = json!([{"type":"text","text":"Try it."}]);
    let prompt = json!({"sessionId":opened["sessionId"],"prompt":prompt});
    editor.request(3, "session/prompt", prompt).await;
    let live = format!("{}\n", no_paths("the login shell exited with status 8")[0]);
    let recorded = "Budget session/iterations is at 2 of 3.\n";
    for text in [live.as_str(), recorded] {
        let content = json!({"type":"text","text":text});
        let update = json!({"sessionUpdate":"agent_message_chunk","content":content});
        let count = editor.updates.iter().filter(|u| **u == update).count();
        assert_eq!(count, 1, "{text}: {:?}", editor.updates);
    }
    editor.close().await;
}
