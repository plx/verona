//! Deliberate continuation through the built terminal and a private store (#1647).

use std::{fs, process::Command};

use serde_json::{Value, json};
use verona_model::{
    id::{IdGen, SessionId, SystemIdGen},
    session::{ProjectBasis, SessionProjectAssigned},
};
use verona_protocol::{
    command::InputPart,
    event::{Durable, ToolCallStatus},
};
use verona_store::{journal::Journal, sessions::SessionStart};

use super::{
    Fixture, check, journey,
    live::{loopback, play, tool_outcomes, transcript},
    sessions::record,
};
use crate::{Mock, MockServer, ResponseTemplate, method, path, project_store, response};

async fn server(turns: u64) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(turns)
        .mount(&server)
        .await;
    server
}

async fn start(fixture: &Fixture, server: &MockServer) -> SessionId {
    let mut command = journey(
        fixture,
        &json!({
            "steps": [
                ["see", "yet"], ["key", "n"], ["see", "new session?"], ["key", "\r"],
                ["see", "Requested"], ["key", "l"], ["see", "Active"],
                ["key", "first turn\u{13}"], ["see", "Completed"], ["key", "\t"], ["key", "q"]
            ],
            "exit": 0
        }),
    );
    command.args(["--permission-mode", "plan"]);
    loopback(&mut command, server);
    play(command).await;
    let ids = project_store(fixture).session_ids().unwrap();
    assert_eq!(ids.len(), 1);
    ids[0]
}

fn selected(fixture: &Fixture, id: SessionId, steps: &Value) -> Command {
    let mut command = journey(
        fixture,
        &json!({
            "steps": steps, "exit": 0, "size": [60, 18],
            "absent": ["fixture-only-key", "verona tui:", "PRIVATE"]
        }),
    );
    command.args(["--session", &id.to_string()]);
    command
}

#[tokio::test]
async fn resume_keeps_the_pin_and_continues_the_same_recording_once() {
    let fixture = Fixture::new();
    let server = server(2).await;
    let id = start(&fixture, &server).await;
    let store = project_store(&fixture);
    let head = store.head(&id).unwrap();
    // Choosing a list row and dismissing Resume are both passive.
    check(&mut journey(
        &fixture,
        &json!({
            "steps": [
                ["see", "Resume"], ["key", "R"], ["see", "current head?"],
                ["key", "\u{1b}"], ["see", "Inspector"], ["key", "\r"],
                ["see", "invocations"], ["key", "e"], ["see", "llo."], ["key", "q"]
            ],
            "exit": 0
        }),
    ));
    assert_eq!(store.head(&id).unwrap(), head);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);

    fs::write(
        fixture.root.join("AGENTS.md"),
        "A new instruction after opening.",
    )
    .unwrap();
    let mut command = selected(
        &fixture,
        id,
        &json!([
            ["see", "invocations"],
            ["key", "j"],
            ["see", "Page"],
            ["key", ":"],
            ["see", "Moves"],
            ["key", "1\r"],
            ["see", "session.created"],
            ["key", "a"],
            ["key", "R"],
            ["see", "older"],
            ["key", "\r"],
            ["see", "plan"],
            ["see", "Requested"],
            ["see", "Cancelled"],
            ["key", "l"],
            ["see", "Active"],
            ["key", "second turn\u{13}"],
            ["see", "Completed"],
            ["key", "\t"],
            ["see", "Unread"],
            ["key", "q"]
        ]),
    );
    command.args(["--model", "never-use-this", "--permission-mode", "bypass"]);
    loopback(&mut command, &server);
    play(command).await;

    assert_eq!(store.session_ids().unwrap(), [id]);
    assert!(store.head(&id).unwrap() > head);
    drop(store.try_session_writer(id).unwrap());
    let requests = server.received_requests().await.unwrap();
    let first: Value = requests[0].body_json().unwrap();
    let last: Value = requests[1].body_json().unwrap();
    assert_eq!(first["model"], last["model"]);
    assert_eq!(first["system"], last["system"]);
    assert_eq!(
        last["messages"].to_string().matches("first turn").count(),
        1
    );
    drop(server);
    let rows = transcript(&fixture).await;
    assert_eq!(
        rows.iter()
            .filter(|row| matches!(row, Durable::SessionResumed {}))
            .count(),
        1
    );
    let messages: Vec<_> = rows
        .into_iter()
        .filter_map(|row| {
            if let Durable::MessageReceived { content, .. } = row {
                Some(content)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        messages,
        [
            vec![InputPart::text("first turn")],
            vec![InputPart::text("second turn")]
        ]
    );
}

#[tokio::test]
async fn missing_credentials_and_a_held_writer_keep_the_recording_readable() {
    let fixture = Fixture::new();
    let server = server(1).await;
    let id = start(&fixture, &server).await;
    let store = project_store(&fixture);
    let head = store.head(&id).unwrap();
    let refusal = |reason| {
        selected(
            &fixture,
            id,
            &json!([
                ["see", "invocations"],
                ["key", "R"],
                ["see", "current head?"],
                ["key", "\r"],
                ["see", "Unable"],
                ["see", reason],
                ["key", "\u{1b}"],
                ["see", "Inspector"],
                ["key", "e"],
                ["see", "llo."],
                ["key", "q"]
            ]),
        )
    };
    play(refusal("credentials")).await;
    let lease = store.try_session_writer(id).unwrap();
    let mut command = refusal("writer");
    loopback(&mut command, &server);
    play(command).await;
    assert_eq!(store.head(&id).unwrap(), head);
    drop(lease);
    drop(store.try_session_writer(id).unwrap());
}

#[test]
fn unusable_recordings_are_refused_before_resolving_a_provider() {
    let fixture = Fixture::new();
    let store = project_store(&fixture);
    let sealed = record(&store, "Earlier");
    store
        .archive_session(sealed, store.head(&sealed).unwrap())
        .unwrap();
    let foreign = SystemIdGen.next_id();
    store
        .create_session(
            foreign,
            SessionStart {
                project: SessionProjectAssigned {
                    project_id: "other-project".into(),
                    basis: ProjectBasis::Declared,
                    working_directory: None,
                    source: None,
                },
                config: vec![],
                title: None,
            },
        )
        .unwrap();
    let broken = SystemIdGen.next_id();
    fs::write(store.session_path(&broken), "PRIVATE malformed").unwrap();
    for (id, summary, refusal) in [
        (sealed, "invocations", "Sealed"),
        (foreign, "invocations", "Different"),
        (broken, "unreadable", "Damaged"),
        (SystemIdGen.next_id(), "unreadable", "found"),
    ] {
        check(&mut selected(
            &fixture,
            id,
            &json!([
                ["see", summary],
                ["key", "R"],
                ["see", "current head?"],
                ["key", "\r"],
                ["see", refusal],
                ["key", "\u{1b}"],
                ["see", "Inspector"],
                ["key", "q"]
            ]),
        ));
    }
}

#[tokio::test]
async fn revoking_trust_removes_the_checkouts_permission_grant() {
    use crate::commands::first_session::call;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fixture = Fixture::new();
    let config = fixture.root.join(".verona");
    fs::create_dir(&config).unwrap();
    fs::write(
        config.join("config.toml"),
        "[permissions]\nallow=['Bash(printf:*)']\n",
    )
    .unwrap();
    let server = MockServer::start().await;
    let step = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            let index = step.fetch_add(1, Ordering::SeqCst);
            let body = if index.is_multiple_of(2) {
                call(
                    &format!("fixture-{index}"),
                    "shell",
                    &json!({"command":"printf 'safe fixture'"}),
                )
            } else {
                response()
            };
            ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
        })
        .expect(4)
        .mount(&server)
        .await;
    let trust = |decision| {
        let mut cmd = fixture.subcommand("", "trust");
        cmd.arg(decision);
        cmd
    };
    assert!(trust("--yes").output().await.unwrap().status.success());
    let output = fixture
        .command(&server.uri())
        .env("SHELL", "/bin/sh")
        .arg("Call the fixture shell")
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    let id = project_store(&fixture).session_ids().unwrap()[0];
    assert!(trust("--revoke").output().await.unwrap().status.success());

    let mut command = selected(
        &fixture,
        id,
        &json!([
            ["see", "invocations"],
            ["key", "R"],
            ["see", "current head?"],
            ["key", "\r"],
            ["see", "untrusted"],
            ["key", "l"],
            ["see", "Active"],
            ["key", "call again\u{13}"],
            ["see", "Ctrl-Y"],
            ["key", "\t\u{e}"],
            ["see", "Completed"],
            ["key", "\u{12}\t"],
            ["key", "q"]
        ]),
    );
    loopback(&mut command, &server);
    command.env("SHELL", "/bin/sh");
    play(command).await;
    drop(server);
    let outcomes = tool_outcomes(&fixture).await;
    assert_eq!(
        outcomes,
        [ToolCallStatus::Succeeded, ToolCallStatus::Denied]
    );
}

#[tokio::test]
async fn a_killed_writer_leaves_an_unknown_effect_and_a_cancelled_call() {
    use crate::{activate_skill::calls, serve::group_ends};
    use std::time::Duration;

    let fixture = Fixture::new();
    // The tool itself exits within two seconds, even if the parent dies.
    // Publish its group only once the append has completed.
    let shell = "printf once >> effect; echo $$ > pid.tmp; mv pid.tmp inside-tool; exec sleep 2";
    let stream = calls(&[
        ("running", "shell", json!({"command": shell})),
        (
            "later",
            "write",
            json!({"path":"later.txt", "content":"never"}),
        ),
    ]);
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(stream, "text/event-stream"))
        .expect(1)
        .mount(&server)
        .await;
    let mut child = fixture
        .command(&server.uri())
        .env("SHELL", "/bin/sh")
        .args(["--permission-mode", "bypass", "Run the fixture tools"])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let marker = fixture.root.join("inside-tool");
    tokio::time::timeout(Duration::from_secs(20), async {
        while !marker.try_exists().unwrap() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "writer exited before the fixture effect"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    child.kill().await.unwrap();
    let group = fs::read_to_string(marker).unwrap();
    group_ends(group.trim()).await;

    let store = project_store(&fixture);
    let id = store.session_ids().unwrap()[0];
    let before = store.head(&id).unwrap();
    check(&mut selected(
        &fixture,
        id,
        &json!([["see", "invocations"], ["key", "q"]]),
    ));
    assert_eq!(store.head(&id).unwrap(), before);
    let mut command = selected(
        &fixture,
        id,
        &json!([
            ["see", "invocations"],
            ["key", "R"],
            ["see", "current head?"],
            ["key", "\r"],
            ["see", "Cancelled"],
            ["see", "Unknown"],
            ["key", "q"]
        ]),
    );
    loopback(&mut command, &server);
    command.env("SHELL", "/bin/sh");
    play(command).await;
    drop(server);
    assert_eq!(fs::read(fixture.root.join("effect")).unwrap(), b"once");
    assert!(!fixture.root.join("later.txt").try_exists().unwrap());
    let outcomes = tool_outcomes(&fixture).await;
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes.contains(&ToolCallStatus::Cancelled));
    assert!(outcomes.contains(&ToolCallStatus::Unknown));
    drop(store.try_session_writer(id).unwrap());
}
