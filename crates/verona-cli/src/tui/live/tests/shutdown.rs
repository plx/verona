//! Interrupts, active quit and read-only reopen with the real driver (#1645).

use std::{future, io};

use futures::{StreamExt, stream};
use serde_json::json;
use verona_protocol::event::{ErrorInfo, InvocationOutcome};

use super::{
    decisions::{ask, ctrl},
    *,
};
use crate::runtime::Interrupt;

const DEADLINE: Duration = Duration::from_secs(90);

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn streaming() -> Script {
    Script::new().turn(
        Turn::new()
            .text("Earlier")
            .delay(Duration::from_secs(3600))
            .text(" too late"),
    )
}

fn approvals() -> Script {
    Script::new().turn(Turn::new().tool_call(
        "open",
        "scope_enter",
        json!({"goal": "Check report"}),
    ))
}

impl Host {
    // Feed a synthetic external receipt through the real projection. No
    // actual external process or side effect is needed for the test.
    fn tool_result(&mut self, operation: OperationId, status: ToolCallStatus) {
        let view = &mut self.client.app.live.as_mut().unwrap().view;
        let row = DurableEvent::new(
            view.cursor.session(),
            Seq::new(view.cursor.last().get() + 1),
            SystemIdGen.next_id(),
            Timestamp::from_millis(0),
            Durable::ToolCallFinished {
                operation,
                status,
                result: ToolOutput::default(),
            },
        );
        view.apply(Update::Committed(Box::new(row)));
        self.client.draw();
    }

    async fn closed(mut self, result: Result<Exit>) -> (Result<Exit>, Vec<DurableEvent>, usize) {
        let session = self.live().view.cursor.session();
        let result = tokio::time::timeout(DEADLINE, self.client.app.shutdown(result))
            .await
            .expect("shutdown completed");
        assert!(self.client.app.jobs.is_empty());
        assert!(self.client.app.live.is_none());
        assert!(self.client.app.published.is_none());
        drop(self.client);
        let rows = self.recording.reopen(session).await;
        assert!(
            !rows
                .iter()
                .any(|r| matches!(r.event, Durable::SessionEnded { .. }))
        );
        (result, rows, self.recording.requests())
    }

    async fn drive(&mut self, events: Vec<io::Result<Event>>, signal: bool) -> Result<Exit> {
        let input = stream::iter(events).chain(stream::pending());
        let stop = async move {
            if !signal {
                future::pending::<()>().await;
            }
        };
        tokio::time::timeout(
            DEADLINE,
            self.client.app.run_loop(
                &mut self.client.terminal,
                input,
                &mut Interrupt::never(),
                stop,
            ),
        )
        .await
        .expect("event loop returned")
    }
}

fn messages(rows: &[DurableEvent]) -> usize {
    rows.iter()
        .filter(|r| matches!(r.event, Durable::MessageReceived { .. }))
        .count()
}

#[tokio::test]
async fn stopping_during_acceptance_does_not_abandon_the_send_or_submit_the_draft() {
    for rejected in [false, true] {
        let mut host = Host::open(streaming()).await;
        if rejected {
            host.live().writer.as_ref().unwrap().stop_for_test().await;
        }
        host.prompt();
        // No yield to the worker yet. The pending send has no receipt.
        assert!(!host.live().view.accepted);
        host.client.event(&ctrl('c'));
        assert!(host.screen().contains("Stopping after acceptance"));
        host.client.event(&ctrl('c'));
        host.client.event(&send());
        tokio::time::timeout(DEADLINE, host.client.settle())
            .await
            .unwrap();
        assert!(host.screen().contains("Unsent draft"));
        if rejected {
            assert!(host.screen().contains("Rejected"));
            assert!(!host.live().view.accepted);
        } else {
            assert!(host.screen().contains("Interrupted"));
            assert!(host.live().view.accepted);
        }
        let (exit, rows, requests) = host.closed(Ok(Exit::Success)).await;
        assert_eq!(exit.unwrap(), Exit::Success);
        // The stop may reach the writer before the first model invocation.
        assert!(requests <= usize::from(!rejected));
        assert_eq!(messages(&rows), usize::from(!rejected));
    }
}

#[tokio::test]
async fn an_interrupted_stream_settles_with_its_partial_output_and_no_retry() {
    let mut host = Host::open(streaming()).await;
    host.prompt();
    host.until(|h| h.live().view.answer.text() == "Earlier")
        .await;
    assert!(host.screen().contains("Provisional"));
    host.client.event(&ctrl('c'));
    host.client.event(&ctrl('c'));
    assert!(host.screen().contains("Interrupting"));
    host.client.event(&send());
    tokio::time::timeout(DEADLINE, host.client.settle())
        .await
        .unwrap();
    assert!(host.screen().contains("Interrupted"));
    assert!(host.screen().contains("Recorded"));
    assert_eq!(host.live().view.answer.text(), "Earlier");
    let (exit, rows, requests) = host.closed(Ok(Exit::Success)).await;
    assert_eq!(exit.unwrap(), Exit::Success);
    assert_eq!(requests, 1);
    assert_eq!(messages(&rows), 1);
    assert!(rows.iter().any(|r| matches!(&r.event,
        Durable::InvocationFinished { outcome: InvocationOutcome::Interrupted, output, .. }
            if matches!(output.as_slice(), [OutputPart::Text { text }] if text == "Earlier")
    )));
}

#[tokio::test]
async fn a_stop_and_stale_answer_cannot_reach_a_later_deliberate_send() {
    let script = Script::new()
        .turn(ask("old", false))
        .turn(ask("new", false))
        .turn(Turn::new().text("Answered."));
    let mut host = Host::open(script).await;
    host.prompt();
    let old = host.decision(None).await;
    let stale = host.client.tree().request(
        Id::Decision(old.clone(), Button::Option(1)),
        Action::Activate,
    );
    assert!(host.client.tree().accepts(&stale));
    host.client.event(&ctrl('c'));
    host.client.event(&ctrl('c'));
    tokio::time::timeout(DEADLINE, host.client.settle())
        .await
        .unwrap();
    assert!(host.screen().contains("Interrupted"));
    assert_eq!(host.recording.requests(), 1);
    assert_eq!(host.client.focus(), &Id::Live(Control::Return));
    assert!(host.screen().contains("Unsent draft"));

    host.client.event(&send());
    assert!(host.live().writer.is_some());
    assert!(host.screen().contains("Decision closed"));
    host.client.key(KeyCode::Tab);
    host.client.event(&send());
    assert!(host.live().writer.is_some());
    host.client.event(&ctrl('r'));
    assert_eq!(host.client.focus(), &draft());
    host.client.event(&send());
    let current = host.decision(Some(&old)).await;
    assert_eq!(host.client.app.act(&stale), None);
    assert_eq!(host.client.focus(), &Id::Decision(current, Button::Details));
    host.client.key(KeyCode::Tab);
    host.client.key(KeyCode::Char('2'));
    tokio::time::timeout(DEADLINE, host.client.settle())
        .await
        .unwrap();
    assert!(host.screen().contains("Answered."));
    let rows = host.finish(3).await;
    let answers = decisions::supplied(&rows);
    assert_eq!(answers.len(), 1);
    assert_eq!(answers[0]["text"], "Forest");
}

#[tokio::test]
async fn active_quit_can_stay_or_interrupt_and_wait_behind_a_modal() {
    for script in [approvals(), Script::new().turn(ask("write", true))] {
        let mut host = Host::open(script).await;
        host.prompt();
        let target = host.decision(None).await;
        host.client.resize(60, 18);
        let session = host.live().view.cursor.session();
        let heading = host.client.line(0);
        assert!(heading.contains(&format!("Active {session}")));
        assert!(heading.contains("Ctrl-Q Quit"));
        let label = host
            .client
            .tree()
            .node(&Id::Live(Control::Session))
            .unwrap();
        assert!(label.name.contains(&format!("Active session {session}")));
        let button = if matches!(target, Target::Approval(..)) {
            Button::AllowOnce
        } else {
            host.client.key(KeyCode::Tab);
            host.client.key(KeyCode::Char('t'));
            host.client.event(&Event::Paste("Do not send".into()));
            Button::Send
        };
        let stale = host
            .client
            .tree()
            .request(Id::Decision(target.clone(), button), Action::Activate);
        assert!(host.client.tree().accepts(&stale));
        let focus = host.client.focus().clone();
        host.client.event(&ctrl('q'));
        assert_eq!(host.client.focus(), &Id::Live(Control::Stay));
        assert!(host.screen().contains("Interrupt and wait"));
        assert!(host.screen().contains("external systems"));
        assert_eq!(host.client.app.act(&stale), None);
        host.client.key(KeyCode::Enter);
        assert_eq!(host.client.focus(), &focus);
        if button == Button::Send {
            assert!(host.screen().contains("Do not send"));
        }
        host.client.action(Id::Quit, Action::Activate);
        let stop = host
            .client
            .tree()
            .node(&Id::Live(Control::StopAndQuit))
            .unwrap()
            .bounds;
        host.client.click(stop.x, stop.y);
        assert!(host.screen().contains("Waiting for the active turn"));
        assert!(host.live().dialog.is_none());
        assert!(host.live().controls.is_none());
        assert!(!host.client.tree().accepts(&stale));
        for event in [ctrl('q'), ctrl('y'), send(), key(KeyCode::Char('i'))] {
            host.client.event(&event);
        }
        let result = host.drive(vec![], false).await;
        let (exit, rows, requests) = host.closed(result).await;
        assert_eq!(exit.unwrap(), Exit::Success);
        assert_eq!(requests, 1);
        assert_eq!(messages(&rows), 1);
        assert!(
            !rows
                .iter()
                .any(|r| matches!(r.event, Durable::ScopeEntered { .. }))
        );
    }
}

#[tokio::test]
async fn quit_while_browsing_and_terminal_failures_all_drain_the_writer() {
    for route in ["browse", "signal", "input"] {
        let mut host = Host::open(Script::new().turn(ask("pending", true))).await;
        host.prompt();
        host.client.key(KeyCode::Tab);
        let result = if route == "browse" {
            host.client.key(KeyCode::Char('q'));
            assert_eq!(host.client.focus(), &Id::Live(Control::Stay));
            let input = ['i', 'i', 'q'].map(|ch| Ok(key(KeyCode::Char(ch))));
            host.drive(input.into(), false).await
        } else {
            host.decision(None).await;
            let input = if route == "input" {
                vec![Err(io::Error::other("input lost"))]
            } else {
                vec![]
            };
            host.drive(input, route == "signal").await
        };
        let (exit, rows, requests) = host.closed(result).await;
        if route == "input" {
            assert!(format!("{:#}", exit.unwrap_err()).contains("input lost"));
        } else {
            assert_eq!(exit.unwrap(), Exit::Success);
        }
        assert_eq!(messages(&rows), 1);
        assert!(requests <= 1);
    }
}

#[tokio::test]
async fn a_second_open_is_closed_without_replacing_the_foreground_writer() {
    let mut host = Host::open(Script::new().turn(Turn::new().text("Original"))).await;
    let original = host.live().view.cursor.session();
    let (extra, writer) = Recording::open(Script::new()).await;
    let second = writer.cursor().session();
    let result = host
        .client
        .app
        .attach_live(extra.project_id(), writer)
        .await;
    assert!(result.unwrap_err().to_string().contains("already attached"));
    assert_eq!(host.live().view.cursor.session(), original);
    assert_eq!(messages(&extra.reopen(second).await), 0);
    host.prompt();
    host.client.settle().await;
    assert!(host.screen().contains("Original"));
    host.finish(1).await;
}

#[tokio::test]
async fn an_unresolved_external_result_is_reported_if_quit_hides_the_last_frame() {
    let mut host = Host::open(Script::new()).await;
    host.tool_result(SystemIdGen.next_id(), ToolCallStatus::Unknown);
    let (exit, rows, requests) = host.closed(Ok(Exit::Success)).await;
    assert!(
        exit.unwrap_err()
            .to_string()
            .contains("external tool outcome unknown")
    );
    assert_eq!(messages(&rows), 0);
    assert_eq!(requests, 0);
}

#[tokio::test]
async fn an_unknown_external_result_persists_until_that_same_operation_is_reconciled() {
    let mut host = Host::open(Script::new()).await;
    host.client.key(KeyCode::Char('l'));
    let ids = SequentialIdGen::starting_at(1);
    let [first, other] = [ids.next_id(), ids.next_id()];
    host.tool_result(first, ToolCallStatus::Unknown);
    assert!(host.screen().contains("Tool outcome unknown"));
    host.tool_result(other, ToolCallStatus::Succeeded);
    assert!(host.screen().contains("Tool outcome unknown"));
    host.tool_result(first, ToolCallStatus::Succeeded);
    assert!(host.screen().contains("Tool succeeded"));
    assert_eq!(messages(&host.finish(0).await), 0);
}

#[tokio::test]
async fn a_later_successful_turn_cannot_clear_an_earlier_unknown_effect() {
    for reconciled in [false, true] {
        let script = Script::new()
            .turn(Turn::new().text("First"))
            .turn(Turn::new().text("Second"));
        let mut host = Host::open(script).await;
        host.client.resize(60, 18);
        host.prompt();
        host.client.settle().await;
        let operation = SystemIdGen.next_id();
        host.tool_result(operation, ToolCallStatus::Unknown);
        assert!(host.screen().contains("Tool outcome unknown"));
        host.client.event(&send());
        assert!(host.screen().contains("Earlier tool outcome unknown"));
        host.client.settle().await;
        assert!(host.screen().contains("Second"));
        assert!(
            host.screen()
                .contains("Completed · Earlier tool outcome unknown")
        );
        host.tool_result(SystemIdGen.next_id(), ToolCallStatus::Succeeded);
        assert!(host.screen().contains("Earlier tool outcome unknown"));
        if reconciled {
            host.tool_result(operation, ToolCallStatus::Succeeded);
            assert!(host.screen().contains("Tool succeeded"));
        }
        let (exit, rows, requests) = host.closed(Ok(Exit::Success)).await;
        if reconciled {
            assert_eq!(exit.unwrap(), Exit::Success);
        } else {
            assert!(
                exit.unwrap_err()
                    .to_string()
                    .contains("external tool outcome unknown")
            );
        }
        assert_eq!(messages(&rows), 2);
        assert_eq!(requests, 2);
    }
}

#[tokio::test]
async fn idle_exit_joins_private_jobs_and_does_not_stop_an_independent_writer() {
    let mut idle = Host::open(Script::new()).await;
    let mut other = Host::open(Script::new().turn(Turn::new().text("Still here"))).await;
    idle.client.key(KeyCode::Char('l'));
    idle.client.event(&Event::Paste("draft".into()));
    idle.client.key(KeyCode::Esc);
    let result = idle.drive(vec![Ok(ctrl('c'))], false).await;
    assert_eq!(result.as_ref().unwrap(), &Exit::Interrupted);
    idle.client
        .app
        .jobs
        .spawn(async { Err(anyhow!("setup failed")) });
    let (exit, rows, requests) = idle.closed(result).await;
    assert_eq!(exit.unwrap_err().to_string(), "setup failed");
    assert_eq!(messages(&rows), 0);
    assert_eq!(requests, 0);
    other.prompt();
    other.client.settle().await;
    assert!(other.screen().contains("Still here"));
    other.finish(1).await;
}

#[test]
fn a_suspend_failure_keeps_the_primary_error_and_excludes_private_details() {
    let failed = Err(ErrorInfo::new(ErrorKind::Storage, "private path"));
    let result = after_close::<Exit>(Err(anyhow!("drawing failed")), failed);
    let report = format!("{:#}", result.unwrap_err());
    assert!(report.contains("drawing failed"));
    assert!(report.contains("suspend foreground sessions"));
    assert!(report.contains("Storage"));
    assert!(!report.contains("private path"));
}
