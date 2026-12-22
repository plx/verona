//! Replayed thinking follows the edit tools it was produced under, also after a
//! switch to a model that would get other ones (#1217).
//!
//! The mock provider runs the prefix check, as in [`super::search_epoch`].

use super::search_epoch::{finished, later_epochs, provider, resume, set_control, thinking};
use super::{DEADLINE, Fixture, start_client, timeout};
use crate::edit_tools::{assert_edit_choice, assert_frozen_choice};
use crate::web_search::configure;
use serde_json::{Value, json};

const OPUS: &str = "claude-opus-5-5";
const SONNET: &str = "claude-sonnet-5-5";
const PATCH: &str = "patch";
const EXACT: &str = "exact-replace";

/// A call that changes `notes.txt` with the edit tools of `style`.
fn edit(style: &str) -> (&'static str, Value) {
    if style == PATCH {
        let patch =
            "*** Begin Patch\n*** Update File: notes.txt\n@@\n-before\n+after\n*** End Patch";
        ("apply_patch", json!({"patch":patch}))
    } else {
        (
            "edit",
            json!({"path":"notes.txt","old_string":"before","new_string":"after"}),
        )
    }
}

#[tokio::test]
async fn a_model_switch_keeps_the_edit_tools_ahead_of_replayed_thinking() {
    // Sonnet models get `apply_patch` here, and Opus models `edit`.
    for (first, second, thinks, before, after) in [
        (SONNET, OPUS, true, PATCH, PATCH),
        (OPUS, SONNET, true, EXACT, EXACT),
        // With no thinking to replay, the edit tools follow the model.
        (SONNET, OPUS, false, PATCH, EXACT),
        (OPUS, SONNET, false, EXACT, PATCH),
    ] {
        let case = format!("{first} then {second}, thinks: {thinks}");
        let fixture = Fixture::new();
        let notes = fixture.root.join("notes.txt");
        std::fs::write(&notes, "before\n").expect("write notes");
        configure(
            &fixture,
            &format!(
                "[providers.anthropic.roles.main]\nmodel='{first}'\n\
                 [editing.families]\nclaude-sonnet='patch'\n"
            ),
        );
        let steps = vec![
            Some(("read", json!({"path":"notes.txt"}))),
            None,
            Some(edit(after)),
        ];
        let model = provider(thinks, steps).await;

        let mut command = fixture.subcommand(&model.uri(), "serve");
        command.args(["--stdio", "-c", "permissions.default_mode=accept-edits"]);
        let (mut child, mut client) = start_client(&mut command);
        let session = client.prompt().await;
        finished(&mut client).await;
        let control = json!({"kind":"model_override","role":"main",
            "provider":"anthropic","model":second});
        set_control(&mut client, 5, &session, control).await;
        client
            .send(
                6,
                "session/send_message",
                json!({"command_id":"more","session":session,
                    "content":[{"kind":"text","text":"Change the notes."}]}),
            )
            .await;
        finished(&mut client).await;
        drop(client);
        let status = timeout(DEADLINE, child.wait()).await.expect("exit");
        assert!(status.expect("status").success());
        // The second model could use the tools it was offered.
        let changed = std::fs::read_to_string(&notes).expect("read notes");
        assert_eq!(changed, "after\n", "{case}");

        // A new process reads what each request offered from the store.
        let session = session.as_str().expect("session id");
        resume(&fixture, &model.uri(), session).await;

        let requests = model.received_requests().await.expect("requests");
        let bodies: Vec<Value> = requests
            .iter()
            .map(|request| request.body_json().expect("JSON request"))
            .collect();
        let models: Vec<_> = bodies.iter().map(|body| &body["model"]).collect();
        assert_eq!(models, [first, first, second, second, second], "{case}");
        let replayed: Vec<_> = bodies.iter().map(thinking).collect();
        let expected = if thinks { [0, 1, 2, 3, 4] } else { [0; 5] };
        assert_eq!(replayed, expected, "{case}");
        for (body, style) in bodies.iter().zip([before, before, after, after, after]) {
            assert_edit_choice(body, style);
            assert_eq!(
                body["tools"] == bodies[0]["tools"],
                style == before,
                "{case}"
            );
        }
        assert_frozen_choice(&fixture, &[before, before, after, after, after]);
        assert_eq!(later_epochs(&fixture, session), [], "{case}");
    }
}
