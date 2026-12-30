//! Cold, offline inspection after the disposable meeting provider stops (#1638).

use std::fs;

use serde_json::json;
use verona_model::id::Seq;

use super::{check, terminal};
use crate::commands::first_session::{cli, exercise, json};

async fn inspect_recording(granted: bool) {
    let (tmp, ids) = exercise(granted).await;
    let root = tmp.path();
    let session = ids["session"].as_str().unwrap();
    let transitions =
        json(cli(root).args(["inspect", "transitions", "--session", session, "--json"])).await;
    let earlier = transitions["transitions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["revision"]["id"] == ids["revision"])
        .unwrap();
    let position: Seq = serde_json::from_value(earlier["seq"].clone()).unwrap();
    let before = json(cli(root).args(["sessions", "show", session, "--json"])).await;
    let note = root.join("project/meeting.txt");
    let expected = if granted { "west" } else { "north" };

    let plan = json!({
        "steps": [
            ["see", "invocations"], ["key", "e"], ["see", "checked."],
            ["key", "\u{1b}[H"], ["see", "Completed"], ["key", "v"],
            ["see", if granted { "true" } else { "false" }],
            ["key", "j"], ["see", "Page"],
            ["key", ":"], ["see", "Moves"], ["key", format!("{position}\r")],
            ["key", "a"], ["key", "e"], ["see", "Active attempt"], ["see", "Tool result"],
            ["key", "\u{1b}[F"], ["key", "v"], ["see", "north"],
            ["key", "o"], ["see", "Page"], ["key", "\u{1b}"], ["see", "north"],
            ["key", "q"]
        ],
        "absent": ["example-only", "OUTER_INSTRUCTION", "VERONA_KEEP_EXAMPLE"],
        "exit": 0
    });
    check(
        terminal(&root.join("project"), &root.join("verona"), &plan)
            .env("HOME", root.join("home"))
            .args(["--session", session]),
    );
    assert_eq!(
        json(cli(root).args(["sessions", "show", session, "--json"])).await,
        before
    );
    assert_eq!(
        fs::read_to_string(note).unwrap(),
        format!("Meet at the {expected} gate.\n")
    );
}

#[tokio::test]
async fn a_finished_edit_keeps_the_fold_and_the_earlier_tool_observation() {
    inspect_recording(true).await;
}

#[tokio::test]
async fn no_edit_and_no_repeated_action_without_the_grant() {
    inspect_recording(false).await;
}
