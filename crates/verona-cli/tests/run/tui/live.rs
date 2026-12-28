//! Start and send only on deliberate actions in the built terminal (#1646).

use std::{
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use serde_json::json;
use verona_core::{api::SessionReader, session::SessionEnv};
use verona_model::{event::EventKind, id::Seq, message::MessageReceived, refs::ActorRef};
use verona_protocol::event::{ClientEvent, Durable, ToolCallStatus};
use verona_store::journal::Journal;

use super::{Fixture, check, journey};
use crate::{
    Mock, MockServer, ResponseTemplate, ask_user,
    commands::first_session::call,
    header, method, path, project_store, response,
    serve::{SlowHelper, group_ends},
    session_events,
};

pub(super) fn loopback(command: &mut Command, server: &MockServer) {
    command
        .env("ANTHROPIC_BASE_URL", server.uri())
        .env("ANTHROPIC_API_KEY", "fixture-only-key")
        .env("NO_PROXY", "127.0.0.1,localhost");
}

// The PTY driver has its own deadline. Free this test's runtime to serve
// requests while the real terminal is waiting for a response.
pub(super) async fn play(mut command: Command) {
    tokio::task::spawn_blocking(move || check(&mut command))
        .await
        .unwrap();
}

#[test]
fn dismissing_start_leaves_even_a_configured_credential_helper_asleep() {
    let fixture = Fixture::new();
    SlowHelper::configure(&fixture);
    let log = fixture.root.join("passive.log");
    // A pointer press in the blank row under Start cannot confirm setup.
    check(
        journey(
            &fixture,
            &json!({
                "size": [60, 18],
                "steps": [
                    ["see", "yet"], ["key", "n"], ["see", "new session?"],
                    ["key", "\u{1b}[<0;5;18M"],
                    ["key", "\u{1b}"], ["see", "yet"], ["key", "q"]
                ],
                "exit": 0
            }),
        )
        .arg("--log-file")
        .arg(&log),
    );
    assert!(!log.try_exists().unwrap());
    assert!(!fixture.root.join("helper-started").exists());
    assert!(!fixture.root.join("home/data").exists());
}

#[test]
fn a_missing_key_leaves_the_inspector_available_for_an_explicit_retry() {
    let fixture = Fixture::new();
    check(&mut journey(
        &fixture,
        &json!({
            "steps": [
                ["see", "yet"], ["key", "n"], ["see", "new session?"],
                ["key", "\r"], ["see", "No usable"],
                ["key", "\u{1b}"], ["see", "yet"], ["key", "n"],
                ["see", "new session?"], ["key", "\r"], ["see", "No usable"],
                ["key", "\u{1b}"], ["see", "yet"], ["key", "g"], ["see", "recordings"], ["key", "q"]
            ],
            "exit": 0
        }),
    ));
    assert_eq!(project_store(&fixture).session_ids().unwrap(), []);
}

#[tokio::test]
async fn cancelling_during_credentials_cannot_start_again_and_quit_stops_the_helper() {
    let fixture = Fixture::new();
    let helper = SlowHelper::configure(&fixture);
    play(journey(
        &fixture,
        &json!({
            "steps": [
                ["see", "yet"], ["key", "n"], ["see", "new session?"],
                ["key", "\r"], ["file", "helper-started"], ["key", "\u{1b}"],
                ["see", "Cancelling"], ["key", "n\r"], ["signal", "SIGINT"]
            ],
            "absent": ["helper-key", "Requested"],
            "exit": 130
        }),
    ))
    .await;
    group_ends(&helper.group().await).await;
    assert_eq!(project_store(&fixture).session_ids().unwrap(), []);
}

#[tokio::test]
async fn two_sends_keep_the_historical_pin_and_cold_inspection_is_offline() {
    let fixture = Fixture::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "fixture-only-key"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(2)
        .mount(&server)
        .await;
    // Reopening redraws the first Completed status. Wait for the second
    // receipt and the configured two-invocation ceiling before quitting.
    let mut child = journey(
        &fixture,
        &json!({
            "steps": [
                ["see", "yet"], ["key", "n"], ["see", "new session?"], ["key", "\r"],
                ["see", "untrusted"], ["see", "plan"], ["see", "Requested"],
                ["see", "invocations"], ["key", "l"], ["see", "Active"],
                ["key", "first\u{13}"], ["see", "Completed"], ["key", "\t"],
                ["key", "j"], ["see", "Page"], ["key", ":"], ["see", "Moves"],
                ["key", "1\r"], ["see", "session.created"], ["key", "a"], ["see", "Pinned"],
                ["key", "l"], ["see", "Active"], ["key", "second\u{13}"],
                ["see", "Sending"], ["see", "limit"], ["key", "\t"], ["see", "Unread"],
                ["see", "Pinned"], ["key", "f"], ["see", "Following"], ["key", "q"]
            ],
            "absent": ["fixture-only-key", "verona tui:", "WARN ", "INFO "],
            "exit": 0
        }),
    );
    loopback(&mut child, &server);
    child.args([
        "--permission-mode",
        "plan",
        "-c",
        "budgets.session.iterations=2",
        "-v",
    ]);
    play(child).await;
    drop(server);
    let store = project_store(&fixture);
    let ids = store.session_ids().unwrap();
    let [id] = ids.as_slice() else {
        panic!("expected one writer")
    };
    let rows = session_events(&fixture, &id.to_string());
    let prompts = rows
        .iter()
        .filter(|r| r.kind == EventKind::MessageReceived)
        .map(|r| serde_json::from_value::<MessageReceived>(r.data.clone()).unwrap())
        .filter(|receipt| receipt.from == ActorRef::User)
        .count();
    assert_eq!(prompts, 2);
    for kind in [
        EventKind::InvocationPrepared,
        EventKind::InvocationCompleted,
    ] {
        assert_eq!(rows.iter().filter(|r| r.kind == kind).count(), 2);
    }
    let context = fixture.context("http://127.0.0.1:1").await;
    assert_eq!(context["entries"].to_string().matches("Hello.").count(), 2);
    let head = store.head(id).unwrap();
    // A frame diff can reuse the e already painted in Reading detail.
    check(
        journey(
            &fixture,
            &json!({
                "steps": [
                    ["see", "invocations"], ["key", "e"], ["see", "llo."], ["key", "q"]
                ],
                "exit": 0
            }),
        )
        .arg("--session")
        .arg(id.to_string()),
    );
    assert_eq!(store.head(id).unwrap(), head);
}

pub(super) async fn transcript(fixture: &Fixture) -> Vec<Durable> {
    let store = Arc::new(project_store(fixture));
    tokio::task::spawn_blocking(move || {
        let sessions = store.session_ids().unwrap();
        let [id] = sessions.as_slice() else {
            panic!("expected only one session");
        };
        let reader = SessionReader::open(&SessionEnv::for_project(&store), *id).unwrap();
        let head = reader.head().unwrap();
        reader
            .transcript(Seq::ZERO, head)
            .unwrap()
            .into_iter()
            .filter_map(|item| {
                if let ClientEvent::Durable(row) = item {
                    Some(row.event)
                } else {
                    None
                }
            })
            .collect()
    })
    .await
    .unwrap()
}

pub(super) async fn tool_outcomes(fixture: &Fixture) -> Vec<ToolCallStatus> {
    transcript(fixture)
        .await
        .into_iter()
        .filter_map(|event| {
            if let Durable::ToolCallFinished { status, .. } = event {
                Some(status)
            } else {
                None
            }
        })
        .collect()
}

#[tokio::test]
async fn an_allow_once_applies_to_one_write_and_denial_leaves_the_next_file_absent() {
    let fixture = Fixture::new();
    // The checkout cannot grant itself bypass or change the host's key.
    let project = fixture.root.join(".verona");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("config.toml"),
        "[permissions]\ndefault_mode='bypass'\n[credentials.anthropic]\nhelper=['private-helper']\n[private-section]\nkey='private-value'\n"
    ).unwrap();
    let log = fixture.root.join("live.log");
    let server = MockServer::start().await;
    let step = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(header("x-api-key", "fixture-only-key"))
        .respond_with(move |_: &wiremock::Request| {
            let body = match step.fetch_add(1, Ordering::SeqCst) {
                0 => call(
                    "one",
                    "write",
                    &json!({"path":"approved.txt","content":"saved"}),
                ),
                1 => call(
                    "two",
                    "write",
                    &json!({"path":"refused.txt","content":"not saved"}),
                ),
                _ => response(),
            };
            ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
        })
        .expect(3)
        .mount(&server)
        .await;
    let mut child = journey(
        &fixture,
        &json!({
            // Send and Allow once share a cell on the last row. The second
            // click can select, but only the row above can confirm it.
            "size": [96, 28],
            "steps": [
                ["see", "yet"], ["key", "n"], ["see", "new session?"], ["key", "\r"],
                ["see", "Requested"], ["key", "l"], ["see", "Active"],
                ["key", "write both"], ["see", "Ctrl-S Send"],
                ["key", "\u{1b}[<0;6;28M\u{1b}[<0;6;28m"],
                ["see", "approved.txt"], ["see", "Ctrl-Y"],
                ["key", "\u{1b}[<0;6;28M\u{1b}[<0;6;28m"], ["see", "Click to confirm"],
                ["key", "\u{1b}[<0;6;27M\u{1b}[<0;6;27m"], ["see", "refused.txt"],
                ["key", "\u{19}\t\u{e}"],
                ["see", "Completed"], ["key", "\u{12}\t"], ["see", "Resolved"],
                ["see", "llo."], ["key", "q"]
            ],
            "absent": ["fixture-only-key", "verona tui:", "private-value", "private-helper", "WARN "],
            "exit": 0
        }),
    );
    loopback(&mut child, &server);
    child.arg("--log-file").arg(&log);
    play(child).await;
    drop(server);
    let diagnostics = std::fs::read_to_string(log).unwrap();
    assert!(diagnostics.contains("WARN"));
    for private in [
        "private-helper",
        "private-value",
        "write both",
        "fixture-only-key",
    ] {
        assert!(!diagnostics.contains(private));
    }
    assert_eq!(
        std::fs::read(fixture.root.join("approved.txt")).unwrap(),
        b"saved"
    );
    assert!(!fixture.root.join("refused.txt").try_exists().unwrap());
    let results = tool_outcomes(&fixture).await;
    assert_eq!(results, [ToolCallStatus::Succeeded, ToolCallStatus::Denied]);
}

#[tokio::test]
async fn live_info_shows_the_committed_permission_mode_after_plan_review() {
    for approve in [true, false] {
        let fixture = Fixture::new();
        let server = MockServer::start().await;
        let step = AtomicUsize::new(0);
        Mock::given(method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                let body = match step.fetch_add(1, Ordering::SeqCst) {
                    0 => call(
                        "draft",
                        "update_plan",
                        &json!({"items":[{"text":"Write a note","status":"pending"}]}),
                    ),
                    1 => call("submit", "submit_plan", &json!({})),
                    2 => call(
                        "edit",
                        "write",
                        &json!({"path":"note.txt","content":"ready"}),
                    ),
                    _ => response(),
                };
                ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
            })
            .expect(4)
            .mount(&server)
            .await;
        let (answer, mode) = if approve {
            ("\u{19}", "accept-edits")
        } else {
            ("\u{e}", "plan")
        };
        let mut child = journey(
            &fixture,
            &json!({
                "size": [60, 18],
                "steps": [
                    ["see", "yet"], ["key", "n"], ["see", "new session?"], ["key", "\r"],
                    ["see", "plan"], ["see", "Requested"], ["key", "l"], ["see", "Active"],
                    ["key", "plan a note\u{13}"], ["see", "Ctrl-Y"], ["key", "\t"], ["key", answer],
                    ["see", "Completed"], ["key", "\u{12}\t"], ["see", "Live info"], ["key", "u"],
                    ["see", "Permissions"], ["see", mode], ["see", "Requested"], ["key", "q"]
                ],
                "absent": ["fixture-only-key", "verona tui:"],
                "exit": 0
            }),
        );
        loopback(&mut child, &server);
        child.args(["--permission-mode", "plan"]);
        play(child).await;
        assert_eq!(fixture.root.join("note.txt").try_exists().unwrap(), approve);
    }
}

#[tokio::test]
async fn a_structured_question_records_the_selection_as_the_user() {
    let fixture = Fixture::new();
    let server = ask_user::provider().await;
    let mut child = journey(
        &fixture,
        &json!({
            "size": [60, 18],
            "steps": [
                ["see", "yet"], ["key", "n"], ["see", "new session?"], ["key", "\r"],
                ["see", "Requested"], ["key", "l"], ["see", "Active"],
                ["key", "choose a color\u{13}"], ["see", "Question"], ["see", "Forest"],
                ["key", "1\t2"], ["see", "Completed"],
                ["key", "\t2VT_LATE\u{13}"], ["key", "\u{12}"], ["see", "Tab Browse"],
                ["key", "unsent\u{11}"]
            ],
            "absent": ["fixture-only-key", "verona tui:", "VT_LATE"],
            "exit": 0
        }),
    );
    loopback(&mut child, &server);
    play(child).await;
    drop(server);
    ask_user::assert_recorded(&fixture, &ActorRef::User, "Forest");
}

#[tokio::test]
async fn interrupt_and_active_quit_retire_the_request_before_releasing_the_writer() {
    let server = MockServer::start().await;
    let write = call(
        "pending",
        "write",
        &json!({"path":"never.txt","content":"never"}),
    );
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(write, "text/event-stream"))
        .expect(3)
        .mount(&server)
        .await;
    for (stop, exit) in [
        // Ctrl-C during a turn interrupts it. Only the next idle Ctrl-C exits.
        (
            json!([["key", "\u{3}"], ["see", "Interrupted"], ["key", "\u{3}"]]),
            130,
        ),
        // Default to staying. Return to the same permission request, then
        // deliberately interrupt and wait before quitting.
        (
            json!([
                ["key", "\u{11}"],
                ["see", "quitting?"],
                ["key", "\r"],
                ["see", "Ctrl-Y"],
                ["key", "\u{11}"],
                ["see", "quitting?"],
                ["key", "i"]
            ]),
            0,
        ),
        (json!([["signal", "SIGTERM"]]), 0),
    ] {
        let fixture = Fixture::new();
        let mut steps = json!([
            ["see", "yet"],
            ["key", "n"],
            ["see", "new session?"],
            ["key", "\r"],
            ["see", "Requested"],
            ["key", "l"],
            ["see", "Active"],
            ["key", "request a write\u{13}"],
            ["see", "never.txt"],
            ["see", "Ctrl-Y"]
        ]);
        steps
            .as_array_mut()
            .unwrap()
            .extend_from_slice(stop.as_array().unwrap());
        let mut child = journey(
            &fixture,
            &json!({
                "steps": steps, "exit": exit, "absent": ["fixture-only-key", "verona tui:"]
            }),
        );
        loopback(&mut child, &server);
        play(child).await;
        assert!(!fixture.root.join("never.txt").try_exists().unwrap());
        let rows = transcript(&fixture).await;
        assert_eq!(
            rows.iter()
                .filter(|event| matches!(event, Durable::MessageReceived { .. }))
                .count(),
            1
        );
        assert!(!rows.iter().any(|event| matches!(
            event,
            Durable::ToolCallFinished {
                status: ToolCallStatus::Succeeded,
                ..
            }
        )));
        let store = project_store(&fixture);
        let id = store.session_ids().unwrap()[0];
        drop(store.try_session_writer(id).unwrap());
        check(
            journey(
                &fixture,
                &json!({
                    "steps": [["see", "invocations"], ["key", "q"]], "exit": 0,
                    "absent": ["Sealed", "Ctrl-Y"]
                }),
            )
            .args(["--session", &id.to_string()]),
        );
    }
}

#[tokio::test]
async fn interrupting_an_in_flight_model_request_records_the_stop_once() {
    use verona_protocol::event::InvocationOutcome;

    let fixture = Fixture::new();
    let server = MockServer::start().await;
    let marker = fixture.root.join("dispatched");
    Mock::given(method("POST"))
        .respond_with(move |_: &wiremock::Request| {
            std::fs::write(&marker, []).unwrap();
            ResponseTemplate::new(200)
                .set_body_raw(response(), "text/event-stream")
                .set_delay(std::time::Duration::from_secs(10))
        })
        .expect(1)
        .mount(&server)
        .await;
    let mut child = journey(
        &fixture,
        &json!({
            "steps": [
                ["see", "yet"], ["key", "n"], ["see", "new session?"], ["key", "\r"],
                ["see", "Requested"], ["key", "l"], ["see", "Active"],
                ["key", "send once\u{13}"], ["file", "dispatched"], ["signal", "SIGINT"],
                ["see", "Interrupted"], ["key", "\t"], ["key", "q"]
            ],
            "exit": 0, "absent": ["fixture-only-key", "verona tui:", "Hello."]
        }),
    );
    loopback(&mut child, &server);
    play(child).await;
    drop(server);
    let outcomes: Vec<_> = transcript(&fixture)
        .await
        .into_iter()
        .filter_map(|event| {
            if let Durable::InvocationFinished { outcome, .. } = event {
                Some(outcome)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(outcomes, [InvocationOutcome::Interrupted]);
}
