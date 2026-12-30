//! Startup warnings for instruction files that a session goes without (#1180).

use super::{super::project_store, *};
use std::sync::Arc;
use verona_core::session::{Session, SessionEnv};
use verona_instructions::DEFAULT_CAP_BYTES;
use verona_types::secret::REDACTED;

fn skipped(scope: &str) -> Value {
    json!({
        "message": "skipped an instruction file or import; run `verona doctor` for details",
        "scope": scope,
        "path": REDACTED,
        "reason": REDACTED,
    })
}

fn cut(size: u64, included_bytes: u64) -> Value {
    json!({
        "message": "cut an instruction file at the size cap; run `verona doctor` for details",
        "scope": "project",
        "path": REDACTED,
        "size": size,
        "included_bytes": included_bytes,
    })
}

/// Puts a directory where an instruction file belongs. Unlike a file without
/// read permission, no user can read it.
fn block(file: &std::path::Path) {
    if file.is_file() {
        std::fs::remove_file(file).unwrap();
    }
    std::fs::create_dir_all(file).unwrap();
}

async fn model(calls: u64) -> MockServer {
    let model = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .expect(calls)
        .mount(&model)
        .await;
    model
}

/// Runs a command that answers one prompt and returns its log.
async fn answered(command: &mut tokio::process::Command) -> String {
    let output = command.output().await.unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"Hello.\n");
    String::from_utf8(output.stderr).unwrap()
}

#[tokio::test]
async fn a_run_logs_each_skipped_or_cut_file_once_and_a_clean_start_logs_nothing() {
    let fixture = Fixture::new();
    let model = model(3).await;
    let run = |flag: &str| {
        let mut command = fixture.command(&model.uri());
        command.args(["Hello", "--log-format=json", flag]);
        command
    };
    std::fs::write(fixture.root.join("CLAUDE.md"), "Read @AGENTS.md.").unwrap();
    assert_eq!(answered(&mut run("--log-level=warn")).await, "");

    // `CLAUDE.md` imports the unusable file again, which skips it twice.
    block(&fixture.root.join("AGENTS.md"));
    let imports = "Read @AGENTS.md and @private-missing.md.";
    std::fs::write(fixture.root.join("CLAUDE.md"), imports).unwrap();
    std::fs::create_dir(fixture.root.join(".claude")).unwrap();
    let text = "private-text ".repeat(4_000);
    std::fs::write(fixture.root.join(".claude/CLAUDE.md"), &text).unwrap();
    std::fs::write(fixture.root.join("CLAUDE.local.md"), "private-text").unwrap();
    let log = answered(&mut run("--log-level=warn")).await;
    assert_eq!(
        setup_warnings(&log),
        [
            skipped("project"),
            skipped("project"),
            cut(text.len() as u64, DEFAULT_CAP_BYTES - imports.len() as u64),
            cut("private-text".len() as u64, 0),
        ],
        "{log}"
    );
    assert!(!log.contains("private"), "{log}");
    assert_eq!(answered(&mut run("--quiet")).await, "");
}

#[tokio::test]
async fn a_run_logs_an_unusable_override_and_does_not_send_the_agents_md_it_replaces() {
    let fixture = Fixture::new();
    let model = model(2).await;
    let agents = std::fs::read_to_string(fixture.root.join("AGENTS.md")).unwrap();
    for expected in [vec![], vec![skipped("project")]] {
        let mut run = fixture.command(&model.uri());
        let log = answered(run.args(["Hello", "--log-format=json"])).await;
        assert_eq!(setup_warnings(&log), expected, "{log}");
        block(&fixture.root.join("AGENTS.override.md"));
    }
    let sent = model.received_requests().await.unwrap();
    let sent = sent.iter().map(|r| String::from_utf8_lossy(&r.body));
    assert_eq!(
        sent.map(|body| body.contains(&agents)).collect::<Vec<_>>(),
        [true, false]
    );
}

#[tokio::test]
async fn serve_logs_a_skipped_file_outside_the_stdio_protocol() {
    let fixture = Fixture::new();
    block(&fixture.root.join("AGENTS.md"));
    let mut serve = fixture.subcommand("http://127.0.0.1:1", "serve");
    let output = open_stdio_session(serve.args(["--stdio", "--log-format=json"])).await;
    let log = String::from_utf8(output.stderr).unwrap();
    assert_eq!(setup_warnings(&log), [skipped("project")], "{log}");
}

#[tokio::test]
async fn a_resume_logs_a_skipped_file_even_when_the_session_recorded_its_instructions() {
    let fixture = Fixture::new();
    block(&fixture.root.join("AGENTS.md"));
    let store = Arc::new(project_store(&fixture));
    let session = Session::create(SessionEnv::for_project(&store))
        .unwrap()
        .id();
    drop(store);
    let model = model(2).await;
    // The first resume records the instructions it assembles. The second loads
    // the files again for the children that the session may start (#1282).
    for _ in 0..2 {
        let mut resume = fixture.subcommand(&model.uri(), "sessions");
        resume.args(["resume", &session.to_string(), "--prompt", "Hello"]);
        let log = answered(resume.arg("--log-format=json")).await;
        assert_eq!(setup_warnings(&log), [skipped("project")], "{log}");
    }
}

#[tokio::test]
async fn a_server_logs_a_skipped_file_even_when_it_resumes_a_recorded_session() {
    let fixture = Fixture::new();
    let model = model(1).await;
    let mut run = fixture.command(&model.uri());
    let run = run.args(["Hello", "-o", "json"]).output().await.unwrap();
    assert!(run.status.success(), "{run:?}");
    let answer: Value = serde_json::from_slice(&run.stdout).unwrap();
    block(&fixture.root.join("AGENTS.md"));
    // The server loads the files for the sessions it may start later.
    let mut serve = fixture.subcommand("http://127.0.0.1:1", "serve");
    let resume = json!({"command_id": "resume", "session": answer["session"]});
    let serve = serve.args(["--stdio", "--log-format=json"]);
    let output = open_stdio(serve, "session/resume_session", resume).await;
    let log = String::from_utf8(output.stderr).unwrap();
    assert_eq!(setup_warnings(&log), [skipped("project")], "{log}");
}

#[tokio::test]
async fn a_retried_build_logs_only_the_instruction_files_the_process_has_not_shown() {
    let fixture = Fixture::new();
    block(&fixture.root.join("AGENTS.md"));
    let text = "text ".repeat(8_000);
    std::fs::write(fixture.root.join("CLAUDE.md"), &text).unwrap();
    let config = fixture.root.join(".verona/config.toml");
    std::fs::create_dir_all(fixture.root.join(".verona")).unwrap();
    // The build reads `editing` after it loads the instructions.
    std::fs::write(&config, "[editing]\ndefault = 1\n").unwrap();
    let log = retried_build(&fixture, || {
        std::fs::remove_file(&config).unwrap();
        block(&fixture.root.join("home/config/AGENTS.md"));
    })
    .await;
    // One build reports the user's file first, so it comes last only if the
    // failed build logged the others.
    assert_eq!(
        setup_warnings(&log),
        [
            skipped("project"),
            cut(text.len() as u64, DEFAULT_CAP_BYTES),
            // Why the first build failed.
            setup_errors::could_not_open("project"),
            skipped("user"),
        ],
        "{log}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn only_a_development_terminal_shows_the_path_and_reason_and_never_the_text() {
    let fixture = Fixture::new();
    block(&fixture.root.join("AGENTS.md"));
    let text = "private-text ".repeat(4_000);
    std::fs::write(fixture.root.join("CLAUDE.md"), text).unwrap();
    let model = model(2).await;
    let enabled = cfg!(all(debug_assertions, feature = "dev-disclosure"));
    for format in ["text", "json"] {
        let mut command = super::super::telemetry::terminal(&fixture, &model.uri());
        let log = answered(command.args(["run", "Hello", "--log-format", format])).await;
        // The disclosure warning takes the other line.
        assert_eq!(log.lines().count(), 2 + usize::from(enabled), "{log}");
        assert!(log.contains("skipped an instruction file"), "{log}");
        assert!(log.contains("cut an instruction file"), "{log}");
        for hidden in ["AGENTS.md", "CLAUDE.md", "not a regular file"] {
            assert_eq!(log.contains(hidden), enabled, "{log}");
        }
        assert!(!log.contains("private-text"), "{log}");
    }
}
