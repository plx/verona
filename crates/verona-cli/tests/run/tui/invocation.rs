//! A stopped loopback provider, a changed file and the original request (#1641).

use std::fs;

use serde_json::json;

use super::{check, terminal};
use crate::commands::first_session::{cli, exercise, json};

#[tokio::test]
async fn a_folded_request_still_shows_the_observation_before_the_edit() {
    let (tmp, ids) = exercise(true).await;
    let root = tmp.path();
    let session = ids["session"].as_str().unwrap();
    let invocation = ids["invocation"].as_str().unwrap();
    let revision = ids["revision"].as_str().unwrap();
    let project = root.join("project");
    let note = project.join("meeting.txt");
    let after = "Meet at the west gate.\n";
    assert_eq!(fs::read_to_string(&note).unwrap(), after);
    let before = json(cli(root).args(["sessions", "show", session, "--json"])).await;
    let plan = json!({
        "steps": [
            ["see", "invocations"], ["key", "e"], ["see", "checked."],
            ["key", "i"], ["see", "Private input"],
            ["key", "/"], ["see", "Apply"],
            ["key", format!("\u{1b}[200~{invocation}\u{1b}[201~\r")],
            ["see", "Private input"], ["key", "v"], ["see", "Stored input"],
            ["key", "\u{1b}[F"], ["see", "north"],
            ["key", "o"], ["see", "Page"], ["key", "\u{1b}"],
            ["see", revision], ["see", invocation], ["key", "q"]
        ],
        "absent": ["example-only", "VERONA_KEEP_EXAMPLE"],
        "exit": 0
    });
    check(
        terminal(&project, &root.join("verona"), &plan)
            .env("HOME", root.join("home"))
            .args(["--session", session]),
    );
    assert_eq!(
        json(cli(root).args(["sessions", "show", session, "--json"])).await,
        before
    );
    assert_eq!(fs::read_to_string(note).unwrap(), after);
}
