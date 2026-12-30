//! The warning about a failed hook: what it says and what it leaves out (#1343).

use std::{io, net::TcpListener, time::Duration};

use verona_exec::process::CommandSpec;
use verona_hooks::{
    FailurePolicy, HandlerKind, OutcomeError, VerifyUntilGreen, command::CommandHook,
    http::HttpHook,
};
use verona_log::{Context, render};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

use super::{super::failure::FailureKind, *};
use crate::diagnostics::tests::observe;

/// Part of every command line, URL, output, environment value and error below.
const PRIVATE: &str = "synthetic-private";

/// Each event that this crate and the ones that run the hook log at the
/// default level.
const DEFAULT_LEVEL: &str = "warn";

fn warnings() -> impl FnOnce(&[Value], &[&str]) {
    observe(DEFAULT_LEVEL, "verona_core::hooks::failure", "WARN")
}

fn warning(hook: &str, point: &str, failure: &str, failed_runs: u64) -> Value {
    json!({
        "message": "a hook failed",
        "hook": hook,
        "point": point,
        "failure": failure,
        "failed_runs": failed_runs,
    })
}

async fn agent_with(hooks: &[(Point, &str, Arc<dyn Handler>)]) -> AgentLoop {
    let mut registry = Registry::default();
    for (point, name, handler) in hooks {
        registry
            .register(*point, *name, Arc::clone(handler))
            .unwrap();
    }
    agent_with_hooks(&Arc::new(Trace::default()), Script::new(), registry).await
}

fn stop() -> Event {
    Event::Stop {
        reason: Stop::EndTurn,
        continuations: 0,
        remaining: 1,
    }
}

/// The result that the journal has for each failed run.
fn recorded(agent: &AgentLoop) -> Vec<Value> {
    let session = agent.session();
    session
        .state()
        .operations
        .records()
        .filter(|op| op.state == OperationState::Failed)
        .map(|op| read_object(session, op.result_ref.unwrap()).unwrap())
        .collect()
}

/// Runs `handler` at the end of a turn, and checks the one warning and the
/// journal's record.
async fn assert_warns(handler: Arc<dyn Handler>, failure: &str, record: &str) {
    let mut agent = agent_with(&[(Point::Stop, "report", handler)]).await;
    let check = warnings();
    agent.notify(None, &mut stop()).await.unwrap();
    check(&[warning("report", "stop", failure, 1)], &[PRIVATE]);
    assert_eq!(recorded(&agent), [json!({"error": record})]);
}

fn command(spec: CommandSpec) -> Arc<dyn Handler> {
    let limit = spec.timeout.unwrap_or(Duration::from_secs(20));
    let spec = spec.env("TOKEN", PRIVATE).timeout(limit);
    Arc::new(CommandHook::new(spec).unwrap())
}

fn http(url: &str, timeout: Duration) -> Arc<dyn Handler> {
    let url = format!("{url}/{PRIVATE}?token={PRIVATE}");
    Arc::new(HttpHook::new(&url, timeout, FailurePolicy::Block).unwrap())
}

#[tokio::test]
async fn a_program_that_cannot_run_is_named_by_its_hook_and_not_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join(PRIVATE);
    let not_found = CommandSpec::program(&missing, [PRIVATE]);
    let record = "could not run command hook";
    assert_warns(command(not_found.clone()), "program not found", record).await;
    let check = VerifyUntilGreen::new(not_found.timeout(Duration::from_secs(20))).unwrap();
    let record = "could not run verification";
    assert_warns(Arc::new(check), "program not found", record).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_program_without_the_right_to_run_differs_from_a_path_that_cannot_exist() {
    let dir = tempfile::tempdir().unwrap();
    // A new file has no right to run.
    let file = dir.path().join(PRIVATE);
    std::fs::write(&file, PRIVATE).unwrap();
    for (program, failure) in [
        (file.join("below"), "could not start (OS error 20)"),
        (file, "not allowed to run the program"),
    ] {
        let hook = command(CommandSpec::program(program, [PRIVATE]));
        assert_warns(hook, failure, "could not run command hook").await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_command_that_times_out_or_ends_early_does_not_show_its_output() {
    let slow = CommandSpec::shell(format!("echo {PRIVATE}; echo {PRIVATE} >&2; sleep 30"))
        .timeout(Duration::from_millis(300));
    assert_warns(command(slow), "timed out", "command hook timed out").await;

    let killed = CommandSpec::shell(format!("echo {PRIVATE}; kill -9 $$"));
    let record = "command hook terminated without an exit code";
    assert_warns(command(killed), "ended by a signal", record).await;

    let garbled = CommandSpec::shell(format!("echo '{{{PRIVATE}}}'"));
    let record = "invalid command hook JSON";
    assert_warns(command(garbled), "invalid reply", record).await;
}

#[tokio::test]
async fn a_missing_stop_script_warns_in_its_own_words_without_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join(PRIVATE);
    let python = verona_testkit::checkout::python();
    let hook = command(CommandSpec::program(python, [&missing]));
    let failure = "exited with status 2, probably because its script is missing";
    let record = "command hook script seems to be missing";
    assert_warns(hook, failure, record).await;
}

/// The shell writes the path to its error output (#1417).
#[cfg(unix)]
#[tokio::test]
async fn a_check_that_the_shell_cannot_run_warns_with_its_status_and_not_its_path() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join(PRIVATE);
    // A new file has no right to run.
    let file = dir.path().join(format!("{PRIVATE}-file"));
    std::fs::write(&file, PRIVATE).unwrap();
    for (path, failure) in [
        (missing, "exited with status 127"),
        (file, "exited with status 126"),
    ] {
        let line = CommandSpec::shell(format!("'{}'", path.display()));
        let check = VerifyUntilGreen::new(line.timeout(Duration::from_secs(20))).unwrap();
        assert_warns(Arc::new(check), failure, "could not run verification").await;
    }
}

/// Nothing else tells the person that the program of a hook without `args`
/// does not exist (#1366).
#[cfg(unix)]
#[tokio::test]
async fn an_exit_status_after_the_fact_warns_once_and_does_not_show_the_output() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join(PRIVATE);
    // A new file has no right to run.
    let file = dir.path().join(format!("{PRIVATE}-file"));
    std::fs::write(&file, PRIVATE).unwrap();
    let shell = |line: String| command(CommandSpec::shell(line));
    let mut agent = agent_with(&[
        (
            Point::Stop,
            "missing",
            shell(format!("'{}'", missing.display())),
        ),
        (Point::Stop, "file", shell(format!("'{}'", file.display()))),
        (
            Point::Stop,
            "script",
            shell(format!("echo {PRIVATE}; echo {PRIVATE} >&2; exit 1")),
        ),
        (Point::Stop, "reply", shell("echo '{}'; exit 1".into())),
    ])
    .await;
    let check = warnings();
    for _ in 0..3 {
        agent.notify(None, &mut stop()).await.unwrap();
    }
    check(
        &[
            warning("missing", "stop", "exited with status 127", 1),
            warning("file", "stop", "exited with status 126", 1),
            warning("script", "stop", "exited with status 1", 1),
        ],
        &[PRIVATE],
    );
    let record = json!({"error": "command hook exited unsuccessfully"});
    assert_eq!(recorded(&agent), vec![record; 9]);
}

#[tokio::test]
async fn an_endpoint_that_refuses_or_does_not_answer_is_not_shown() {
    let limit = Duration::from_secs(20);
    let down = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let record = "HTTP hook request failed";
    assert_warns(http(&down, limit), "connection refused", record).await;

    let refusing = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(403).set_body_string(PRIVATE))
        .expect(1)
        .mount(&refusing)
        .await;
    let not_tls = refusing.uri().replace("http://", "https://");
    assert_warns(http(&not_tls, limit), "could not connect", record).await;
    let record = "HTTP hook returned status 403";
    assert_warns(http(&refusing.uri(), limit), "HTTP status 403", record).await;

    let silent = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(limit))
        .mount(&silent)
        .await;
    let hook = http(&silent.uri(), Duration::from_millis(300));
    assert_warns(hook, "timed out", "HTTP hook timed out").await;
}

/// The model learns only that the hook failed, as before.
#[tokio::test]
async fn a_failed_pre_tool_hook_warns_with_its_exit_status_and_the_model_does_not_see_it() {
    let dir = tempfile::tempdir().unwrap();
    let settings = json!({"hooks": {"PreToolUse": [{"hooks": [{
        "type": "command",
        "command": format!("echo {PRIVATE}; exit 127"),
        "onFailure": "block",
    }]}]}});
    std::fs::write(dir.path().join("settings.json"), settings.to_string()).unwrap();
    let config =
        verona_config::load::Config::from_layers(verona_config::schema::Schema::builtin(), vec![])
            .unwrap();
    let root = dir.path();
    let checkout = verona_testkit::checkout::config_root(root);
    let hooks = verona_hooks::config::load(&config, root, &checkout, true, Some(root)).unwrap();
    let name = "claude.user.PreToolUse.0.0";
    let refusal = format!("probe was not run: Hook {name} failed before dispatch.");
    let script = Script::new().turn(call()).turn(
        Turn::new()
            .expect(Matcher::tool_result("one"))
            .expect(Matcher::contains_text(&refusal))
            .text("done"),
    );
    let trace = Arc::new(Trace::default());
    let mut agent = agent_with_hooks(&trace, script, hooks).await;
    let check = warnings();
    assert_eq!(agent.run().await.unwrap().stop, LoopStop::EndTurn);
    check(
        &[warning(name, "before_tool", "exited with status 127", 1)],
        &[PRIVATE],
    );
    assert!(trace.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_library_handler_fails_without_showing_its_own_error() {
    let trace = Arc::new(Trace::default());
    for (name, failure, record) in [
        (
            "failure",
            "handler returned an error",
            "local handler unavailable",
        ),
        ("panic", "handler panicked", "handler panicked"),
        ("bad_error", "handler panicked", "handler panicked"),
        (
            "bad_reply",
            "reply does not apply to this event",
            "empty hook block reason",
        ),
    ] {
        let mut agent = agent_with(&[(Point::Stop, name, Arc::<Trace>::clone(&trace))]).await;
        let check = warnings();
        agent.notify(None, &mut stop()).await.unwrap();
        check(
            &[warning(name, "stop", failure, 1)],
            &["local handler unavailable", "connection refused", "fixture"],
        );
        assert_eq!(recorded(&agent), [json!({"error": record})]);
    }
}

#[tokio::test]
async fn the_engine_s_own_limit_has_its_own_words_and_an_interrupt_gives_no_warning() {
    let trace = Arc::new(Trace::default());
    let mut agent = agent_with(&[(Point::Stop, "timeout", Arc::<Trace>::clone(&trace))]).await;
    agent.scheduler.timeout = Duration::from_millis(50);
    let check = warnings();
    agent.notify(None, &mut stop()).await.unwrap();
    let failure = "stopped at the engine's time limit";
    check(&[warning("timeout", "stop", failure, 1)], &[]);
    assert_eq!(recorded(&agent), [json!({"error": "handler timed out"})]);

    let mut agent = agent_with(&[(Point::Stop, "timeout", Arc::<Trace>::clone(&trace))]).await;
    let steering = agent.steering();
    let mut event = stop();
    let check = warnings();
    let (notified, _) = tokio::join!(agent.notify(None, &mut event), async {
        trace.waiting.notified().await;
        steering.interrupt(None).await.unwrap()
    });
    notified.unwrap();
    check(&[], &[]);
    let state = agent.session().state();
    assert!(
        state
            .operations
            .records()
            .any(|op| op.state == OperationState::Cancelled)
    );
}

#[tokio::test(start_paused = true)]
async fn a_hook_that_always_fails_warns_once_every_ten_minutes_at_each_point() {
    let trace: Arc<dyn Handler> = Arc::new(Trace::default());
    let mut agent = agent_with(&[
        (Point::Stop, "failure", Arc::clone(&trace)),
        (Point::Stop, "panic", Arc::clone(&trace)),
        (Point::ScopeEnter, "failure", trace),
    ])
    .await;
    let mut enter = Event::ScopeEnter {
        scope_id: agent.session.next_id(),
        attempt_id: agent.session.next_id(),
    };
    let check = warnings();
    for _ in 0..20 {
        agent.notify(None, &mut stop()).await.unwrap();
    }
    agent.notify(None, &mut enter).await.unwrap();
    tokio::time::advance(Duration::from_secs(599)).await;
    agent.notify(None, &mut stop()).await.unwrap();
    tokio::time::advance(Duration::from_secs(1)).await;
    agent.notify(None, &mut stop()).await.unwrap();
    let error = "handler returned an error";
    let panicked = "handler panicked";
    check(
        &[
            warning("failure", "stop", error, 1),
            warning("panic", "stop", panicked, 1),
            warning("failure", "scope_enter", error, 1),
            warning("failure", "stop", error, 22),
            warning("panic", "stop", panicked, 22),
        ],
        &[],
    );
    // Each run still has its own record.
    assert_eq!(recorded(&agent).len(), 45);
}

#[test]
fn the_other_kinds_of_failure_have_fixed_words() {
    let private = || io::Error::other(PRIVATE);
    let text = String::from_utf8(vec![0xff]).unwrap_err().utf8_error();
    for (error, failure) in [
        (
            HandlerError::Start {
                handler: HandlerKind::Command,
                source: private(),
            },
            "could not start",
        ),
        (HandlerError::Cancelled(HandlerKind::Command), "cancelled"),
        (HandlerError::NoOutput, "could not read the reply"),
        (HandlerError::CombinedOutput, "could not read the reply"),
        (HandlerError::OutputTooLarge, "reply too long"),
        (HandlerError::ReplyTooLarge, "reply too long"),
        (HandlerError::Stdout(text), "invalid reply"),
        (
            HandlerError::WrongEvent,
            "reply does not apply to this event",
        ),
        (HandlerError::Observed, "reply does not apply to this event"),
        (
            HandlerError::Outcome(OutcomeError::NoStop),
            "reply does not apply to this event",
        ),
        (HandlerError::ScopeEvent, "cannot run at this point"),
        (HandlerError::NotAStop, "cannot run at this point"),
        (HandlerError::NoDirectory, "could not write the input"),
        (
            HandlerError::Input(serde_json::Error::io(private())),
            "could not write the input",
        ),
    ] {
        let words = render(&Context::strict(), &FailureKind::of(&error));
        assert_eq!(words, failure, "{error:?}");
    }
}
