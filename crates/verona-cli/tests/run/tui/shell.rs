//! Terminal lifetime and shared PTY journeys (#1633, #1645).

use std::{path::Path, process::Command};

use serde_json::{Value, json};

use super::{Fixture, hostile};

#[path = "checkout.rs"]
mod checkout;
#[path = "invocation.rs"]
mod invocation;
#[path = "journal.rs"]
mod journal;
#[path = "live.rs"]
mod live;
#[path = "preview.rs"]
mod preview;
#[path = "recorded.rs"]
mod recorded;
#[path = "resolved.rs"]
mod resolved;
#[path = "resume.rs"]
mod resume;
#[path = "sessions.rs"]
mod sessions;

/// A private PTY. Set any loopback server and fixture credentials explicitly.
/// Each "see" waits for new bytes, never an earlier occurrence. The Python
/// driver checks the direct child's exit status and terminal modes.
fn terminal(project: &Path, home: &Path, plan: &Value) -> Command {
    let mut command = Command::new(verona_testkit::checkout::python());
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "xterm-256color")
        .env("HOME", project.join("user"))
        .env("VERONA_HOME", home)
        .current_dir(project)
        .args([
            "-B",
            "-c",
            include_str!("pty.py"),
            &plan.to_string(),
            &verona_testkit::binary_path!("verona"),
            "tui",
        ]);
    command
}

fn check(command: &mut Command) {
    let output = command.output().expect("start PTY driver");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn journey(fixture: &Fixture, plan: &Value) -> Command {
    terminal(&fixture.root, &fixture.root.join("home"), plan)
}

#[test]
fn resizing_help_pointer_and_paste_stay_offline() {
    let fixture = Fixture::new();
    let name = hostile::NAME;
    // A diff may skip the space that the previous frame already painted.
    let (escaped, suffix) = hostile::SHOWN.split_once(' ').unwrap();
    let checkout = fixture.root.join(name);
    std::fs::create_dir(&checkout).unwrap();
    let mut command = journey(
        &fixture,
        &json!({
            "steps": [
                ["see", escaped],
                ["see", suffix],
                ["key", "\u{1b}[200~q\nprivate-paste\n\u{1b}[201~"],
                ["see", "ignored"],
                ["resize", [43, 12]],
                ["see", "Resize"],
                ["resize", [60, 18]],
                ["see", "Inspector"],
                ["key", "g"],
                ["key", "\u{1b}[<0;45;1M"],
                ["see", "Toggle"],
                ["key", "\u{1b}"],
                ["see", "recordings"],
                ["key", "q"]
            ],
            "absent": ["private-paste", name, "verona tui:"],
            "exit": 0
        }),
    );
    check(command.arg("-C").arg(checkout));
    assert!(!fixture.root.join("home").exists());
}

#[test]
fn ctrl_c_and_signals_restore_the_terminal() {
    let fixture = Fixture::new();
    for (stop, code) in [
        (json!(["key", "\u{3}"]), 130),
        (json!(["signal", "SIGINT"]), 130),
        (json!(["signal", "SIGTERM"]), 0),
        (json!(["signal", "SIGHUP"]), 0),
    ] {
        check(&mut journey(
            &fixture,
            &json!({
                "steps": [["see", "Inspector"], stop],
                "exit": code
            }),
        ));
    }
}

#[test]
fn a_stop_signal_while_a_dialog_is_hidden_by_resize_restores_the_terminal() {
    let fixture = Fixture::new();
    check(&mut journey(
        &fixture,
        &json!({
            "steps": [
                ["see", "Inspector"],
                ["key", "?"],
                ["see", "Toggle"],
                ["resize", [40, 12]],
                ["see", "Resize"],
                ["signal", "SIGTERM"]
            ],
            "exit": 0
        }),
    ));
}

#[test]
fn a_failed_project_read_reports_after_restoration() {
    let fixture = Fixture::new();
    check(journey(&fixture, &json!({"steps": [], "exit": 1})).args(["-C", "missing"]));
}

#[test]
fn redirected_input_or_output_is_refused_before_setup() {
    let fixture = Fixture::new();
    for stream in ["stdin", "stdout"] {
        check(&mut journey(
            &fixture,
            &json!({"pipe": stream, "steps": [], "exit": 1}),
        ));
    }
}

#[test]
fn the_first_key_after_a_resize_needs_no_second_key_to_wake_the_reader() {
    // Do not send another byte until Help has appeared. A resize can be
    // delivered in the same poll as stdin, including while a frame is
    // being written. Repeat with a fresh PTY to exercise that race.
    let fixture = Fixture::new();
    for _ in 0..4 {
        check(&mut journey(
            &fixture,
            &json!({
                "steps": [
                    ["see", "Inspector"],
                    ["key", "\u{1b}[200~local\u{1b}[201~"],
                    ["see", "ignored"],
                    ["resize", [43, 12]],
                    ["see", "Resize"],
                    ["resize", [60, 18]],
                    ["see", "Inspector"],
                    ["key", "?"],
                    ["see", "Toggle"],
                    ["key", "\u{3}"]
                ],
                "exit": 130
            }),
        ));
    }
}
