//! Decision identity, input and expiry with a real foreground writer (#1644).

use serde_json::{Value, json};
use verona_protocol::{
    command::{ApprovalAnswer, Command, RememberScope},
    event::ApprovalId,
};

use super::*;

pub(super) fn ctrl(ch: char) -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL))
}

pub(super) fn ask(call: &str, free: bool) -> Turn {
    Turn::new().tool_call(
        call,
        "ask_user",
        json!({
            "question": "Which color?",
            "options": ["Ocean", "Forest"],
            "allow_free_text": free
        }),
    )
}

pub(super) fn supplied(rows: &[DurableEvent]) -> Vec<&Value> {
    rows.iter()
        .filter_map(|row| {
            if let Durable::ToolCallFinished { result, .. } = &row.event {
                result.structured.as_ref()
            } else {
                None
            }
        })
        .collect()
}

impl Host {
    pub(super) fn prompt(&mut self) {
        self.client.key(KeyCode::Char('l'));
        self.client.event(&Event::Paste("Please check.".into()));
        self.client.event(&send());
        self.client.event(&Event::Paste("Unsent draft".into()));
    }

    pub(super) async fn until(&mut self, condition: impl Fn(&Self) -> bool + Send + Sync) {
        tokio::time::timeout(Duration::from_secs(90), async {
            while !condition(self) {
                self.next().await;
            }
        })
        .await
        .expect("writer update");
    }

    pub(super) async fn decision(&mut self, previous: Option<&Target>) -> Target {
        self.until(|host| matches!(
            host.client.focus(), Id::Decision(target, Button::Details) if Some(target) != previous
        )).await;
        let Id::Decision(target, _) = self.client.focus() else {
            panic!("a decision should have focus");
        };
        let session = self.live().view.cursor.session();
        assert!(self.client.line(0).contains(&session.to_string()));
        assert!(
            self.client
                .tree()
                .node(&Id::Live(Control::Session))
                .unwrap()
                .name
                .contains(&format!("Active session {session}"))
        );
        assert_eq!(
            self.client.tree().node(&Id::Quit).unwrap().parent,
            Some(Id::Dialog)
        );
        assert!(self.client.tree().node(&draft()).is_none());
        assert!(self.live().writer.is_none());
        target.clone()
    }

    fn click(&mut self, target: &Target, button: Button) {
        let id = Id::Decision(target.clone(), button);
        let bounds = self.client.tree().node(&id).unwrap().bounds;
        self.client.click(bounds.x, bounds.y);
    }
}

#[tokio::test]
async fn a_late_answer_cannot_authorize_the_next_step_of_the_same_operation() {
    let script = Script::new()
        .turn(Turn::new().tool_call("open", "scope_enter", json!({"goal":"Check report"})))
        .turn(Turn::new().text("Done."));
    let mut host = Host::open(script).await;
    host.client.resize(60, 18);
    host.client.key(KeyCode::Char('l'));
    host.client.event(&Event::Paste("Please check.".into()));
    host.client.click(5, 17);
    host.client.event(&Event::Paste("Unsent draft".into()));
    let first = host.decision(None).await;
    let Target::Approval(session, permission) = first.clone() else {
        panic!("expected tool permission");
    };
    assert!(host.screen().contains("scope_enter"));
    host.client.key(KeyCode::Enter);
    host.client.event(&Event::Paste("yes\n".into()));
    let allow = Id::Decision(first.clone(), Button::AllowOnce);
    let stale = host.client.tree().request(allow.clone(), Action::Activate);
    assert!(host.client.tree().accepts(&stale));
    // The second click of a double-click on Send now falls on Allow once.
    host.client.click(5, 17);
    assert_eq!(host.client.focus(), &allow);
    assert_eq!(
        host.client.tree().node(&allow).unwrap().selected,
        Some(true)
    );
    assert!(host.client.line(16).contains("Click to confirm"));
    let confirm = Id::Decision(first.clone(), Button::Confirm);
    let stale_confirm = host.client.tree().request(confirm, Action::Activate);
    assert!(host.client.tree().accepts(&stale_confirm));
    host.client.click(5, 16);
    assert!(host.client.tree().node(&allow).is_none());

    // Coalesce the withdrawal and replacement before the very next draw.
    let Completion::Live(Some(mut delivery)) = host.job().await else {
        panic!("expected an update from the active turn");
    };
    tokio::time::timeout(Duration::from_secs(30), async {
        drop(
            delivery
                .updates
                .wait_for(|view| view.approvals.iter().any(|a| a.id != permission))
                .await
                .unwrap(),
        );
    })
    .await
    .unwrap();
    host.client.app.complete(Completion::Live(Some(delivery)));
    host.client.draw();
    let second = host.decision(Some(&first)).await;
    let Target::Approval(same, change) = &second else {
        panic!("expected approval for the change");
    };
    assert_eq!(*same, session);
    assert_ne!(permission, *change);
    assert_eq!(
        OperationId::of_approval(&permission).unwrap(),
        OperationId::of_approval(change).unwrap()
    );
    assert!(!host.client.tree().accepts(&stale));
    assert_eq!(host.client.app.act(&stale), None);
    assert!(!host.client.tree().accepts(&stale_confirm));
    // Repeating the previous confirmation cannot approve its replacement.
    host.client.click(5, 16);
    host.client.event(&ctrl('y'));
    assert!(host.screen().contains("Tab enables shortcuts"));
    assert!(
        host.client
            .tree()
            .node(&Id::Decision(second.clone(), Button::AllowOnce))
            .is_some()
    );
    let replayed = host.client.tree().request(allow, Action::Activate);
    assert!(!host.client.tree().accepts(&replayed));

    let late = late_answer(
        host.live().controls.as_ref().unwrap(),
        session,
        permission,
        change,
    );
    host.until(|host| {
        host.live()
            .view
            .response
            .as_ref()
            .is_some_and(|(id, outcome)| *id == late && *outcome == Err(ErrorKind::UnknownApproval))
    })
    .await;
    assert_eq!(host.client.focus(), &Id::Decision(second, Button::Details));
    host.client.key(KeyCode::Tab);
    host.client.event(&ctrl('n'));
    host.client.settle().await;
    assert_eq!(host.client.focus(), &Id::Live(Control::Return));
    host.client
        .action(Id::Live(Control::Return), Action::Activate);
    assert_eq!(host.client.focus(), &draft());
    assert!(host.screen().contains("Unsent draft"));
    assert!(host.screen().contains("Done."));
    let rows = host.finish(2).await;
    assert!(
        !rows
            .iter()
            .any(|row| matches!(row.event, Durable::ScopeEntered { .. }))
    );
}

fn late_answer(
    controls: &Controls,
    session: SessionId,
    permission: ApprovalId,
    change: &ApprovalId,
) -> ClientCommandId {
    let approval = |session, id, answer| Command::AnswerApproval {
        session,
        approval: id,
        answer,
    };
    let foreign = SequentialIdGen::new().next_id();
    assert!(
        controls
            .answer(approval(foreign, change.clone(), ApprovalAnswer::AllowOnce))
            .is_err()
    );
    assert!(
        controls
            .answer(approval(
                session,
                change.clone(),
                ApprovalAnswer::AllowAndRemember {
                    scope: RememberScope::Session
                }
            ))
            .is_err()
    );
    controls
        .answer(approval(session, permission, ApprovalAnswer::AllowOnce))
        .unwrap()
}

#[tokio::test]
async fn approval_requires_a_full_reviewable_summary_and_a_deliberate_press() {
    let script = Script::new()
        .turn(Turn::new().tool_call("open", "scope_enter", json!({"goal":"Check report"})))
        .turn(Turn::new().text("Done."));
    let mut host = Host::open(script).await;
    host.prompt();
    let first = host.decision(None).await;
    let allow = Id::Decision(first, Button::AllowOnce);
    host.client.key(KeyCode::Tab);
    host.client.event(&Event::Key(KeyEvent::new_with_kind(
        KeyCode::Char('y'),
        KeyModifiers::CONTROL,
        KeyEventKind::Repeat,
    )));
    let stale = host.client.tree().request(allow.clone(), Action::Activate);
    assert!(host.client.tree().accepts(&stale));
    let live = host.client.app.live.as_mut().unwrap();
    let mut request = live.view.approvals[0].clone();
    request.summary = "x".repeat(16 * 1024 + 1);
    Dialog::sync(
        &mut live.dialog,
        live.view.cursor.session(),
        &[request],
        &[],
        None,
    );
    host.client.draw();
    assert!(host.screen().contains("Request too long"));
    assert!(host.client.tree().node(&allow).is_none());
    assert!(!host.client.tree().accepts(&stale));
    host.client.key(KeyCode::Tab);
    host.client.event(&ctrl('y'));
    host.client.event(&ctrl('n'));
    host.client.settle().await;
    let rows = host.finish(2).await;
    assert!(
        !rows
            .iter()
            .any(|row| matches!(row.event, Durable::ScopeEntered { .. }))
    );
}

#[tokio::test]
async fn choices_and_written_answers_are_explicit_and_have_distinct_receipts() {
    let script = Script::new()
        .turn(ask("pick", false))
        .turn(ask("alternative", true))
        .turn(Turn::new().text("Chosen."));
    let mut host = Host::open(script).await;
    host.prompt();
    let first = host.decision(None).await;
    assert!(host.screen().contains("1. Ocean"));
    assert!(host.screen().contains("2. Forest"));
    // This could have been typed into a filter while the question arrived.
    host.client.key(KeyCode::Char('1'));
    assert!(host.screen().contains("Tab enables shortcuts"));
    host.client.key(KeyCode::Tab);
    host.client.key(KeyCode::Char('t'));
    host.client.key(KeyCode::Char('3'));
    host.client.event(&Event::Paste("1".into()));
    assert!(
        host.client
            .tree()
            .node(&Id::Decision(first.clone(), Button::Write))
            .is_none()
    );
    host.client.action(
        Id::Decision(first.clone(), Button::Option(2)),
        Action::Activate,
    );
    let second = host.decision(Some(&first)).await;
    assert_ne!(first, second);
    host.until(|h| h.live().view.response.is_some()).await;
    let (first_id, result) = host.live().view.response.clone().unwrap();
    result.unwrap();

    host.client.key(KeyCode::Tab);
    host.client.key(KeyCode::Char('t'));
    assert_eq!(
        host.client.focus(),
        &Id::Decision(second.clone(), Button::Field)
    );
    host.client.event(&Event::Paste("Viol".into()));
    host.click(&second, Button::Send);
    let confirm = Id::Decision(second.clone(), Button::Confirm);
    assert!(host.client.tree().node(&confirm).is_some());
    host.client.event(&Event::Paste("et".into()));
    assert!(host.client.tree().node(&confirm).is_none());
    host.click(&second, Button::Send);
    host.click(&second, Button::Confirm);
    host.client.settle().await;
    let (second_id, result) = host.live().view.response.clone().unwrap();
    result.unwrap();
    assert_ne!(first_id, second_id);
    assert_eq!(host.client.focus(), &Id::Live(Control::Return));
    assert!(host.screen().contains("Unsent draft"));
    assert!(host.client.tree().node(&Id::Live(Control::Send)).is_none());
    let field = host.client.tree().node(&draft()).unwrap().bounds;
    host.client.click(field.x, field.y);
    assert_eq!(host.client.focus(), &Id::Live(Control::Return));
    let back = host.client.tree().node(host.client.focus()).unwrap().bounds;
    host.client.click(back.x, back.y);
    assert_eq!(host.client.focus(), &draft());
    assert!(host.client.tree().node(&Id::Live(Control::Send)).is_some());
    let rows = host.finish(3).await;
    let answers = supplied(&rows);
    assert_eq!(answers.len(), 2);
    assert_eq!(answers[0]["text"], "Forest");
    assert_eq!(answers[1]["text"], "Violet");
    assert!(answers.iter().all(|a| a["source"] == "client"));
}

#[tokio::test]
async fn a_question_keeps_its_reading_position_as_the_window_and_answer_field_resize() {
    let question = (1..=60)
        .map(|n| format!("clause-{n:02}-choose-a-color-for-this-section"))
        .collect::<Vec<_>>()
        .join(" ");
    let script = Script::new()
        .turn(Turn::new().tool_call(
            "pick",
            "ask_user",
            json!({
                "question": question,
                "options": ["Ocean", "Forest"],
                "allow_free_text": true
            }),
        ))
        .turn(Turn::new().text("Chosen."));
    let mut host = Host::open(script).await;
    host.prompt();
    let target = host.decision(None).await;
    host.client.resize(60, 18);
    assert!(host.screen().contains("clause-01-"));
    host.check_resize_round_trip();

    host.client.key(KeyCode::PageDown);
    host.client.key(KeyCode::PageDown);
    assert!(!host.screen().contains("clause-01-"));
    assert!(!host.screen().contains("clause-60-"));
    host.check_resize_round_trip();

    host.client
        .action(Id::Decision(target, Button::Details), Action::End);
    assert!(host.screen().contains("2. Forest"));
    host.check_resize_round_trip();
    host.client.key(KeyCode::Tab);
    host.client.key(KeyCode::Char('t'));
    assert!(host.screen().contains("2. Forest"));
    host.client.key(KeyCode::Esc);
    host.client.key(KeyCode::Char('2'));
    host.client.settle().await;
    assert!(host.screen().contains("Unsent draft"));
    let rows = host.finish(2).await;
    assert_eq!(supplied(&rows)[0]["text"], "Forest");
}

fn pending_question(script: Script, interrupt: bool) -> Script {
    let script = script.turn(ask("expires", true));
    // Only a timeout supplies a default answer and continues the turn.
    if interrupt {
        script
    } else {
        script.turn(Turn::new().text("Done."))
    }
}

#[tokio::test(start_paused = true)]
async fn a_late_submit_after_timeout_cannot_send_the_covered_draft() {
    let mut host = Host::open(pending_question(Script::new(), false)).await;
    host.prompt();
    let target = host.decision(None).await;
    host.click(&target, Button::Write);
    host.client.event(&Event::Paste("stale answer".into()));
    tokio::time::advance(Duration::from_secs(31)).await;
    host.client.settle().await;
    assert_eq!(host.client.focus(), &Id::Live(Control::Return));
    assert!(host.screen().contains("Decision closed"));
    host.client.key(KeyCode::Tab);
    host.client.key(KeyCode::Char('2'));
    host.client.event(&Event::Paste("after expiry".into()));
    host.client.event(&send());
    assert!(host.live().writer.is_some());
    assert!(host.screen().contains("Unsent draft"));
    assert!(!host.screen().contains("after expiry"));
    assert!(host.client.tree().node(&Id::Live(Control::Send)).is_none());
    host.client.event(&ctrl('r'));
    assert_eq!(host.client.focus(), &draft());
    assert!(host.client.tree().node(&Id::Live(Control::Send)).is_some());
    assert_eq!(host.live().composer.text(), "Unsent draft");
    let rows = host.finish(2).await;
    assert_eq!(supplied(&rows)[0]["source"], "timeout_default");
}

#[tokio::test(start_paused = true)]
async fn a_late_answer_cannot_change_or_discard_a_package_draft() {
    use crate::tui::preview::{Control as Draft, tests::open_editor};

    for (writing, interrupt) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut host = Host::open(pending_question(Script::new(), interrupt)).await;
        host.client.resize(60, 18);
        host.prompt();
        host.client.key(KeyCode::Tab);
        open_editor(
            &mut host.client,
            &json!({"properties":{"path":{"type":"string"}}}),
        );
        host.client.event(&Event::Paste("src/retry.rs".into()));
        let discard = host
            .client
            .tree()
            .request(Id::Draft(Draft::Back), Action::Activate);
        assert!(host.client.tree().accepts(&discard));
        host.decision(None).await;
        if writing {
            host.client.key(KeyCode::Tab);
            host.client.key(KeyCode::Char('t'));
            host.client.event(&Event::Paste("stale answer".into()));
        }
        if interrupt {
            host.client.event(&ctrl('c'));
            host.client.event(&ctrl('n'));
            host.client.key(KeyCode::Esc);
            assert_eq!(host.client.focus(), &Id::Live(Control::Return));
        } else {
            tokio::time::advance(Duration::from_secs(31)).await;
        }
        host.client.settle().await;
        assert_eq!(host.client.focus(), &Id::Live(Control::Return));
        assert!(!host.client.tree().accepts(&discard));
        // The shortcut can arrive just after the decision expires.
        host.client.key(KeyCode::Tab);
        host.client.key(KeyCode::Char('2'));
        host.client.event(&Event::Paste("after expiry".into()));
        host.client.event(&ctrl('n'));
        host.client.key(KeyCode::Esc);
        host.client.key(KeyCode::Enter);
        host.client.click(46, 16);
        assert_eq!(host.client.focus(), &Id::Live(Control::Return));
        assert!(host.client.app.jobs.is_empty());
        host.client.event(&ctrl('r'));
        assert_eq!(host.client.focus(), &Id::Draft(Draft::Input));
        assert!(host.screen().contains("src/retry.rs▏"));
        assert!(!host.screen().contains("after expiry"));
        if interrupt {
            assert_eq!(supplied(&host.finish(1).await), Vec::<&Value>::new());
        } else {
            let rows = host.finish(2).await;
            assert_eq!(supplied(&rows)[0]["source"], "timeout_default");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn expiry_during_text_entry_withdraws_the_form_and_preserves_the_old_pin() {
    let mut host = Host::open(pending_question(Script::new(), false)).await;
    host.client.key(KeyCode::Char('j'));
    host.client.settle().await;
    host.client.key(KeyCode::Home);
    host.client.key(KeyCode::Char('a'));
    let pinned = host.client.app.history.position().unwrap().applied;
    host.prompt();
    host.client.key(KeyCode::Tab);
    let target = host.decision(None).await;
    host.click(&target, Button::Write);
    host.client.event(&Event::Paste("stale answer".into()));
    let old = host
        .client
        .tree()
        .request(Id::Decision(target, Button::Send), Action::Activate);
    assert!(host.client.tree().accepts(&old));
    tokio::time::advance(Duration::from_secs(31)).await;
    host.client.settle().await;
    assert!(!host.client.tree().accepts(&old));
    assert_eq!(host.client.app.act(&old), None);
    assert_eq!(host.client.app.history.position().unwrap().applied, pinned);
    let back = host
        .client
        .tree()
        .node(&Id::Live(Control::Return))
        .unwrap()
        .bounds;
    host.client.click(back.x, back.y);
    assert!(host.screen().contains("Pinned"));
    assert!(host.screen().contains("Unread"));
    assert!(!matches!(host.client.focus(), Id::Decision(..)));
    host.client.key(KeyCode::Char('l'));
    assert!(host.screen().contains("Unsent draft"));
    assert!(!host.screen().contains("stale answer"));
    let rows = host.finish(2).await;
    let answers = supplied(&rows);
    assert_eq!(answers[0]["source"], "timeout_default");
    assert_eq!(answers[0]["text"], "Ocean");
}

#[tokio::test(start_paused = true)]
async fn a_late_answer_after_timeout_or_interrupt_cannot_reveal_the_request_underneath() {
    use crate::tui::invocation::Control as Invocation;

    for (writing, interrupt) in [(false, false), (true, false), (false, true), (true, true)] {
        let script = Script::new().turn(Turn::new().text("First answer."));
        let mut host = Host::open(pending_question(script, interrupt)).await;
        host.client.resize(60, 18);
        host.client.key(KeyCode::Char('l'));
        host.client.event(&Event::Paste("First prompt.".into()));
        host.client.event(&send());
        host.client.settle().await;
        host.client.key(KeyCode::Tab);
        host.client.key(KeyCode::Char('j'));
        host.client.settle().await;
        // Follow to the last event and pin that request during the next turn.
        host.client.key(KeyCode::Char('f'));
        host.client.settle().await;
        host.client.key(KeyCode::Char('f'));
        host.client.key(KeyCode::Char('e'));
        host.client.settle().await;
        host.client.key(KeyCode::Char('i'));
        host.client.settle().await;
        let reveal = Id::Invocation(Invocation::Reveal);
        let button = host.client.tree().node(&reveal).unwrap().bounds;
        let old = host.client.tree().request(reveal, Action::Activate);
        host.prompt();
        host.client.key(KeyCode::Tab);
        let target = host.decision(None).await;
        let option = Id::Decision(target.clone(), Button::Option(1));
        let first = host.client.tree().node(&option).unwrap().bounds;
        assert_eq!(button.y, first.y);
        if writing {
            host.click(&target, Button::Write);
            host.client.event(&Event::Paste("a late answer".into()));
        }
        if interrupt {
            host.client.event(&ctrl('c'));
            host.client.key(KeyCode::Char('v'));
            assert_eq!(host.client.focus(), &Id::Live(Control::Return));
        } else {
            tokio::time::advance(Duration::from_secs(31)).await;
        }
        host.client.settle().await;
        // An option click arriving after expiry would hit Private input.
        host.client.click(first.x, first.y);
        host.client.key(KeyCode::Tab);
        host.client.key(KeyCode::Char('2'));
        host.client.key(KeyCode::Char('v'));
        host.client.click(button.x, button.y);
        assert!(!host.client.tree().accepts(&old));
        assert_eq!(host.client.focus(), &Id::Live(Control::Return));
        assert!(host.client.app.jobs.is_empty());
        host.client.event(&ctrl('r'));
        assert!(host.screen().contains("Recorded requests"));
        host.client.key(KeyCode::Char('v'));
        host.client.settle().await;
        assert!(host.screen().contains("Private input · page"));
        if interrupt {
            assert_eq!(supplied(&host.finish(2).await), Vec::<&Value>::new());
        } else {
            let rows = host.finish(3).await;
            assert_eq!(supplied(&rows)[0]["source"], "timeout_default");
        }
    }
}

#[tokio::test]
async fn a_rejected_answer_can_be_corrected_and_cannot_leak_to_another_question() {
    let script = Script::new()
        .turn(ask("first", true))
        .turn(ask("next", true))
        .turn(Turn::new().text("Done."));
    let mut host = Host::open(script).await;
    host.prompt();
    let first = host.decision(None).await;
    host.client.key(KeyCode::Tab);
    host.client.key(KeyCode::Char('t'));
    // The writer validates a maximum of 4096 characters for a text answer.
    host.client.event(&Event::Paste("x".repeat(4097)));
    let old = host
        .client
        .tree()
        .request(Id::Decision(first.clone(), Button::Send), Action::Activate);
    host.client.event(&send());
    host.until(|h| h.screen().contains("Answer rejected")).await;
    let (rejected, result) = host.live().view.response.clone().unwrap();
    assert_eq!(result, Err(ErrorKind::InvalidCommand));
    assert_eq!(
        host.client.focus(),
        &Id::Decision(first.clone(), Button::Field)
    );
    host.client.key(KeyCode::Esc);
    host.client.key(KeyCode::Char('1'));
    let second = host.decision(Some(&first)).await;
    assert_eq!(host.client.app.act(&old), None);
    host.click(&second, Button::Write);
    assert!(
        host.client
            .tree()
            .node(&Id::Decision(second.clone(), Button::Send))
            .is_none()
    );
    assert!(!host.screen().contains("Answer rejected"));
    host.client.key(KeyCode::Esc);
    host.click(&second, Button::Option(2));
    host.click(&second, Button::Confirm);
    host.client.settle().await;
    let rows = host.finish(3).await;
    assert!(!rows.iter().any(|r| r.command.as_ref() == Some(&rejected)));
    let answers = supplied(&rows);
    assert_eq!(answers.len(), 2);
    assert_eq!(answers[0]["text"], "Ocean");
    assert_eq!(answers[1]["text"], "Forest");
}
