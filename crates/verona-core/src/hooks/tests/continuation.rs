//! Bounded stop checks in the real loop, including interruption and replay (#278).

use std::{num::NonZeroUsize, path::Path, time::Duration};

use crate::structured::OutputContract;
use verona_exec::process::CommandSpec;
use verona_hooks::{SetupError, VerifyUntilGreen, command::CommandHook};
use verona_model::refs::SourceRef;
use verona_provider::event::StopReason;
use verona_testkit::checkout;

use super::*;

const CHECK: &str = r"
from pathlib import Path
import sys
marker = Path('attempts')
attempt = int(marker.read_text()) + 1 if marker.exists() else 1
marker.write_text(str(attempt))
print('Please revise the fixture.')
sys.exit(int(attempt <= int(sys.argv[1])))
";

fn check(root: &Path, failures: usize, maximum: u32) -> Registry {
    let command = CommandSpec::program(checkout::python(), ["-c", CHECK, &failures.to_string()])
        .cwd(root)
        .timeout(Duration::from_secs(10));
    let mut hooks = Registry::default().with_max_continuations(maximum);
    hooks
        .register(
            Point::Stop,
            "verify",
            Arc::new(VerifyUntilGreen::new(command).unwrap()),
        )
        .unwrap();
    hooks
}

async fn configured(script: Script, registry: Registry, limit: usize) -> AgentLoop {
    let env = SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    );
    let mut setup = setup(&Arc::new(Trace::default()), script);
    setup.config = setup
        .config
        .with_output_contract(OutputContract::new(json!({"type":"integer"})))
        .with_max_iterations(NonZeroUsize::new(limit).unwrap());
    let mut agent = AgentLoop::start(Session::create(env).unwrap(), setup).unwrap();
    agent.install_hooks(registry).await.unwrap();
    agent
        .submit(&Item::text(Role::User, "Check the fixture."))
        .unwrap();
    agent
}

#[tokio::test]
async fn failing_local_check_revisits_the_model_until_green_or_either_limit() {
    for (failures, maximum, limit, turns) in [
        (1, 3, 5, 2),
        (9, 2, 5, 3),
        (9, 0, 5, 1),
        (9, u32::MAX, 2, 2),
        (0, 1, 5, 1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut script = Script::new().turn(Turn::new().text("1"));
        for i in 2..=turns {
            script = script.turn(
                Turn::new()
                    .expect(Matcher::contains_text("Please revise the fixture."))
                    .expect(Matcher::contains_text("[External hook context]"))
                    .text(i.to_string()),
            );
        }
        let mut agent = configured(script, check(dir.path(), failures, maximum), limit).await;
        let run = agent.run().await.unwrap();
        assert_eq!(run.stop, LoopStop::EndTurn);
        assert_eq!(run.structured_output, Some(json!(turns)));
        assert_eq!(run.invocations.len(), turns);
        let session = agent.session();
        let cold = Session::open(session.env().clone(), session.id()).unwrap();
        assert_eq!(cold.state(), session.state());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("attempts")).unwrap(),
            turns.to_string()
        );
        assert_eq!(cold.state().operations.records().count(), turns);
        for operation in cold.state().operations.records() {
            let request: Request = read_object(&cold, operation.request_ref).unwrap();
            let Event::Stop {
                reason: Stop::EndTurn,
                continuations,
                remaining,
            } = request.event
            else {
                panic!("expected a natural stop check");
            };
            assert!(request.source.is_some());
            let i = continuations as usize;
            assert_eq!(
                remaining as usize,
                (maximum as usize - i).min(limit - i - 1)
            );
            let reply: Outcome = read_object(&cold, operation.result_ref.unwrap()).unwrap();
            assert_eq!(
                matches!(reply, Outcome::RequireContinuation { .. }),
                i < failures
            );
            if let Some(next) = run.invocations.get(i + 1) {
                let input = &cold.state().invocations.get(*next).unwrap().input;
                assert!(input.included_source_refs.contains(&SourceRef::Operation {
                    operation_id: operation.id
                }));
            }
        }
        assert!(
            !cold
                .state()
                .inbox
                .pending()
                .any(|message| message.presented_in.is_empty())
        );
    }
}

#[tokio::test]
async fn stop_command_sees_that_its_previous_request_already_continued_the_run() {
    let program = r#"
import json, sys
event = json.load(sys.stdin)
assert event["hook_event_name"] == "Stop"
if not event["stop_hook_active"]:
    print(json.dumps({"decision":"block","reason":"Include remaining steps."}))
"#;
    let mut hooks = Registry::default().with_max_continuations(3);
    let command =
        CommandSpec::program(checkout::python(), ["-c", program]).timeout(Duration::from_secs(10));
    hooks
        .register(
            Point::Stop,
            "review",
            Arc::new(CommandHook::new(command).unwrap()),
        )
        .unwrap();
    let script = Script::new().turn(Turn::new().text("1")).turn(
        Turn::new()
            .expect(Matcher::contains_text("Include remaining steps."))
            .text("2"),
    );
    let mut agent = configured(script, hooks, 5).await;
    assert_eq!(agent.run().await.unwrap().structured_output, Some(json!(2)));
    assert_eq!(agent.session().state().operations.records().count(), 2);
}

/// Runs a turn with a stop handler for `command`, and checks that the model
/// gets another turn exactly when there is a `reason` for it.
async fn assert_turns<H: Handler + 'static>(
    handler: impl FnOnce(CommandSpec) -> Result<H, SetupError>,
    command: CommandSpec,
    reason: Option<&str>,
) {
    let case = format!("{command:?}");
    let mut hooks = Registry::default();
    let handler = handler(command.timeout(Duration::from_secs(20))).unwrap();
    hooks
        .register(Point::Stop, "review", Arc::new(handler))
        .unwrap();
    let mut script = Script::new().turn(Turn::new().text("1"));
    if let Some(reason) = reason {
        script = script.turn(Turn::new().expect(Matcher::contains_text(reason)).text("2"));
    }
    let mut agent = configured(script, hooks, 5).await;
    let run = agent.run().await.unwrap();
    assert_eq!(run.stop, LoopStop::EndTurn);
    let turns = 1 + usize::from(reason.is_some());
    assert_eq!(run.invocations.len(), turns, "{case}");
    let states: Vec<_> = agent
        .session()
        .state()
        .operations
        .records()
        .map(|operation| operation.state)
        .collect();
    let state = if reason.is_some() {
        OperationState::Completed
    } else {
        OperationState::Failed
    };
    assert_eq!(states, vec![state; turns], "{case}");
}

/// `python3` exits with 2 both when a script asks for another turn and when
/// the script does not exist (#1382).
#[tokio::test]
async fn a_missing_stop_script_ends_the_turn_and_a_refusal_with_exit_2_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.py");
    let python = |arguments: &[&str]| CommandSpec::program(checkout::python(), arguments);
    let missing = python(&[missing.to_str().unwrap()]);
    assert_turns(CommandHook::new, missing, None).await;

    let refusal = "import sys; print('Add the notes.', file=sys.stderr); sys.exit(2)";
    let refusal = python(&["-c", refusal]);
    assert_turns(CommandHook::new, refusal, Some("Add the notes.")).await;

    let both = r#"
import json, sys
print(json.dumps({"decision":"block","reason":"Add the missing notes."}))
print("cat: notes: No such file or directory", file=sys.stderr)
sys.exit(2)
"#;
    let both = python(&["-c", both]);
    assert_turns(CommandHook::new, both, Some("Add the missing notes.")).await;
}

/// The statuses of a shell that cannot find or cannot run a command (#1417).
#[cfg(unix)]
#[tokio::test]
async fn a_check_that_could_not_run_ends_the_turn_and_a_failed_check_does_not() {
    let dir = tempfile::tempdir().unwrap();
    // A new file has no right to run.
    std::fs::write(dir.path().join("not-executable"), "").unwrap();
    let shell = |line: &str| CommandSpec::shell(line).cwd(dir.path());
    for command in [
        shell("./missing --quick"),
        shell("./not-executable"),
        // The status counts in the same way without Verona's own shell.
        CommandSpec::program("/bin/sh", ["-c", "exit 127"]),
        CommandSpec::program("/bin/sh", ["-c", "exit 126"]),
    ] {
        assert_turns(VerifyUntilGreen::new, command, None).await;
    }
    for (command, reason) in [
        (shell("echo Fix it.; exit 1"), "Fix it."),
        (shell("exit 125"), "exit code 125"),
        (shell("exit 128"), "exit code 128"),
        // The output does not decide: a real check can print this too.
        (
            shell("echo 'notes.md: No such file or directory'; exit 2"),
            "notes.md: No such file or directory",
        ),
    ] {
        assert_turns(VerifyUntilGreen::new, command, Some(reason)).await;
    }
}

/// A request for another turn ends the chain of stop handlers. So a broken
/// check that asked for one used to hide the checks after it (#1417).
#[cfg(unix)]
#[tokio::test]
async fn a_check_that_could_not_run_does_not_hide_a_later_check() {
    let dir = tempfile::tempdir().unwrap();
    let mut hooks = Registry::default();
    for (name, line) in [("broken", "./missing"), ("later", "echo Fix it.; exit 1")] {
        let command = CommandSpec::shell(line)
            .cwd(dir.path())
            .timeout(Duration::from_secs(20));
        let check = VerifyUntilGreen::new(command).unwrap();
        hooks.register(Point::Stop, name, Arc::new(check)).unwrap();
    }
    let script = Script::new().turn(Turn::new().text("1")).turn(
        Turn::new()
            .expect(Matcher::contains_text("Fix it."))
            .text("2"),
    );
    let mut agent = configured(script, hooks, 5).await;
    assert_eq!(agent.run().await.unwrap().invocations.len(), 2);
    // Both checks ran after each of the two answers.
    assert_eq!(stop_checks(&agent), [Stop::EndTurn; 4]);
}

#[tokio::test]
async fn a_timeout_fails_the_check_without_consuming_another_turn() {
    let mut hooks = Registry::default();
    let command = CommandSpec::program(checkout::python(), ["-c", "import time; time.sleep(15)"]);
    assert!(VerifyUntilGreen::new(command.clone()).is_err());
    let verifier = VerifyUntilGreen::new(command.timeout(Duration::from_millis(100))).unwrap();
    hooks
        .register(Point::Stop, "verify", Arc::new(verifier))
        .unwrap();
    let mut agent = configured(Script::new().turn(Turn::new().text("1")), hooks, 3).await;
    let run = agent.run().await.unwrap();
    assert_eq!(run.stop, LoopStop::EndTurn);
    assert_eq!(run.invocations.len(), 1);
    let operation = agent.session().state().operations.records().next().unwrap();
    assert_eq!(operation.state, OperationState::Failed);
    let result: Value = read_object(agent.session(), operation.result_ref.unwrap()).unwrap();
    assert_eq!(result["error"], "verification timed out");
}

#[tokio::test]
async fn provider_stop_cannot_rerun_verification_or_return_superseded_output() {
    let dir = tempfile::tempdir().unwrap();
    let script = Script::new().turn(Turn::new().text("1")).turn(
        Turn::new()
            .text("cut off")
            .stop(StopReason::MaxOutputTokens),
    );
    let mut agent = configured(script, check(dir.path(), 9, 3), 5).await;
    let run = agent.run().await.unwrap();
    assert_eq!(run.stop, LoopStop::Stopped(StopReason::MaxOutputTokens));
    assert_eq!(run.structured_output, None);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("attempts")).unwrap(),
        "1"
    );
    // The handler still observes the output limit, as a provider stop.
    assert_eq!(stop_checks(&agent), [Stop::EndTurn, Stop::Provider]);
}

fn stop_checks(agent: &AgentLoop) -> Vec<Stop> {
    let session = agent.session();
    session
        .state()
        .operations
        .records()
        .map(|operation| {
            let request: Request = read_object(session, operation.request_ref).unwrap();
            let Event::Stop { reason, .. } = request.event else {
                panic!("expected a stop check");
            };
            reason
        })
        .collect()
}

#[tokio::test]
async fn a_stop_sequence_is_a_natural_end_that_a_check_can_continue() {
    let dir = tempfile::tempdir().unwrap();
    let stop = StopReason::StopSequence {
        sequence: Some("</answer>".into()),
    };
    let script = Script::new()
        .turn(Turn::new().text("1").stop(stop.clone()))
        .turn(
            Turn::new()
                .expect(Matcher::contains_text("Please revise the fixture."))
                .text("2")
                .stop(stop),
        );
    let mut agent = configured(script, check(dir.path(), 1, 3), 5).await;
    let run = agent.run().await.unwrap();
    assert_eq!(run.stop, LoopStop::EndTurn);
    assert_eq!(run.invocations.len(), 2);
    assert_eq!(run.structured_output, Some(json!(2)));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("attempts")).unwrap(),
        "2"
    );
    assert_eq!(stop_checks(&agent), [Stop::EndTurn, Stop::EndTurn]);
    let replies: Vec<Outcome> = agent
        .session()
        .state()
        .operations
        .records()
        .map(|operation| read_object(agent.session(), operation.result_ref.unwrap()).unwrap())
        .collect();
    assert!(matches!(
        replies[..],
        [Outcome::RequireContinuation { .. }, Outcome::Continue {}]
    ));
}

#[tokio::test]
async fn interruption_during_a_stop_check_never_restarts_the_check() {
    let trace = Arc::new(Trace::default());
    let mut agent = configured(
        Script::new().turn(Turn::new().text("1")),
        trace.hooks(&[(Point::Stop, "timeout")]),
        3,
    )
    .await;
    let steering = agent.steering();
    let (run, _) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(agent.run(), async {
            trace.waiting.notified().await;
            steering.interrupt(None).await.unwrap()
        })
    })
    .await
    .unwrap();
    let run = run.unwrap();
    assert_eq!(run.stop, LoopStop::Interrupted);
    assert_eq!(run.structured_output, None);
    assert_eq!(trace.points(), [Point::Stop]);
    assert_eq!(
        agent
            .session()
            .state()
            .operations
            .records()
            .next()
            .unwrap()
            .state,
        OperationState::Cancelled
    );
}

#[derive(Default)]
struct Pause {
    started: tokio::sync::Notify,
    done: tokio::sync::Notify,
    first: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl Handler for Pause {
    async fn run(&self, _: &Request) -> Result<Outcome, HandlerError> {
        if !self.first.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.started.notify_one();
            self.done.notified().await;
        }
        Ok(Outcome::Continue {})
    }
}

#[tokio::test]
async fn a_user_message_received_during_verification_can_continue_even_with_zero_allowance() {
    let pause = Arc::new(Pause::default());
    let mut hooks = Registry::default().with_max_continuations(0);
    hooks
        .register(Point::Stop, "pause", Arc::<Pause>::clone(&pause))
        .unwrap();
    let script = Script::new().turn(Turn::new().text("1")).turn(
        Turn::new()
            .expect(Matcher::contains_text("Please include the index."))
            .text("2"),
    );
    let mut agent = configured(script, hooks, 3).await;
    let steering = agent.steering();
    let (run, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(agent.run(), async {
            pause.started.notified().await;
            steering
                .send(Item::text(Role::User, "Please include the index."), None)
                .await
                .unwrap();
            pause.done.notify_one();
        })
    })
    .await
    .unwrap();
    assert_eq!(run.unwrap().structured_output, Some(json!(2)));
}
