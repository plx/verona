//! Persistent terminal journeys with the scripted writer and a cold store (#1643).

mod decisions;
mod shutdown;

use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use verona_core::api::SessionReader;
use verona_model::id::SequentialIdGen;
use verona_protocol::{
    command::InputPart,
    event::{DurableEvent, EphemeralEvent, ToolOutput},
};
use verona_provider::error::{ErrorDetail, ProviderError};
use verona_testkit::scripted::{Chunking, Matcher, Script, Turn};
use verona_types::time::Timestamp;

use super::*;
use crate::{run::foreground::tests::Recording, tui::tests::Client};

struct Host {
    client: Client,
    recording: Recording,
}

impl Host {
    async fn open(script: Script) -> Self {
        let (recording, writer) = Recording::open(script).await;
        let mut client = Client::new(80, 24);
        client
            .app
            .attach_live(recording.project_id(), writer)
            .await
            .unwrap();
        client.draw();
        Self { client, recording }
    }

    fn live(&self) -> &Live {
        self.client.app.live.as_ref().unwrap()
    }

    fn screen(&self) -> String {
        (0..self.client.buffer().area.height)
            .map(|y| self.client.line(y))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn check_resize_round_trip(&mut self) {
        let before = self.screen();
        let focus = self.client.focus().clone();
        self.client.resize(140, 42);
        self.client.resize(60, 18);
        assert_eq!(self.screen(), before);
        assert_eq!(self.client.focus(), &focus);
    }

    async fn job(&mut self) -> Completion {
        self.client
            .app
            .jobs
            .join_next()
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    async fn next(&mut self) {
        let job = self.job().await;
        self.client.app.complete(job);
        self.client.draw();
    }

    async fn finish(mut self, count: usize) -> Vec<DurableEvent> {
        assert!(self.client.app.jobs.is_empty());
        let writer = self.client.app.live.take().unwrap().writer.unwrap();
        drop(self.client);
        self.recording.finish(writer, count).await
    }
}

fn send() -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL))
}

fn draft() -> Id {
    Id::Live(Control::Draft)
}

#[tokio::test]
async fn editing_and_discard_are_local_even_for_control_characters_and_overlong_pastes() {
    let mut host = Host::open(Script::new()).await;
    let before = host.client.app.history.position().unwrap().clone();
    let open = host
        .client
        .tree()
        .node(&Id::Live(Control::Open))
        .unwrap()
        .bounds;
    host.client.click(open.x, open.y);
    assert_eq!(host.client.focus(), &draft());
    assert!(host.screen().contains("Editing"));
    assert_eq!(
        host.client.tree().node(&Id::Quit).unwrap().parent,
        Some(Id::Dialog)
    );
    host.client
        .event(&Event::Paste("q\n\u{1b}[2J\u{202e}🌏".into()));
    host.client.key(KeyCode::Left);
    host.client.key(KeyCode::Enter);
    host.client.key(KeyCode::Char('q'));
    host.client.key(KeyCode::Backspace);
    assert!(host.screen().contains(r"\u001B[2J\u202E"));
    assert!(!host.screen().contains('\u{1b}'));
    host.client.event(&Event::Paste("x".repeat(20_000)));
    host.client.event(&send());
    assert!(host.screen().contains("Edit ignored"));
    host.client.key(KeyCode::Esc);
    assert_eq!(host.client.app.history.position(), Some(&before));
    host.client.key(KeyCode::Char('l'));
    assert!(host.client.tree().node(&Id::Live(Control::Send)).is_none());
    assert!(!host.screen().contains("🌏"));
    let rows = host.finish(0).await;
    assert!(
        !rows
            .iter()
            .any(|row| matches!(row.event, Durable::MessageReceived { .. }))
    );
}

#[tokio::test(start_paused = true)]
async fn another_project_with_the_same_session_id_never_follows_this_writer() {
    let mut host = Host::open(Script::new().turn(Turn::new().text("Done."))).await;
    let reader = host.live().writer.as_ref().unwrap().reader();
    let head = host.live().head;
    // Simulate a bundle in a different project, with the same session ID.
    host.client.app.attach_history("other".into(), reader, head);
    host.client.app.history.toggle_follow();
    host.client.draw();
    let other = host.client.app.history.position().unwrap().clone();
    assert!(host.client.app.history.following());
    host.prompt();
    assert!(host.live().writer.is_none());
    host.client.settle().await;
    assert!(host.live().head > other.head);
    assert_eq!(host.client.app.history.position(), Some(&other));
    host.finish(1).await;
}

#[tokio::test(start_paused = true)]
async fn one_send_streams_while_browsing_and_an_old_read_cannot_move_the_pin() {
    let prompt = "local\npaste\n🌏";
    let turn = Turn::new()
        .expect(Matcher::contains_text(prompt))
        .chunking(Chunking::chars(1))
        .reasoning("private reasoning")
        .text("West")
        .delay(Duration::from_secs(10))
        .text(" gate.");
    let mut host = Host::open(Script::new().turn(turn)).await;
    host.client.key(KeyCode::Char('j'));
    host.client.settle().await;
    host.client.key(KeyCode::Home);
    host.client.key(KeyCode::Char('a'));
    let pinned = host.client.app.history.position().unwrap().clone();
    assert_eq!(pinned.applied, Seq::new(1));

    // Hold a genuine head read until a committed event has invalidated it.
    host.client.key(KeyCode::Char('r'));
    let stale = host.job().await;
    host.client.key(KeyCode::Char('l'));
    host.client.event(&Event::Paste("local\npaste".into()));
    host.client.key(KeyCode::Enter);
    host.client.key(KeyCode::Char('🌏'));
    assert_eq!(host.recording.requests(), 0);
    let action = host
        .client
        .tree()
        .request(Id::Live(Control::Send), Action::Activate);
    host.client.event(&send());
    assert!(host.screen().contains("Sending"));
    assert_eq!(host.client.app.act(&action), None);
    host.client.event(&Event::Paste("next draft".into()));
    host.client.event(&send());
    assert!(host.client.tree().node(&Id::Live(Control::Send)).is_none());

    while host.live().view.answer.text() != "West" {
        host.next().await;
    }
    assert!(host.screen().contains("Accepted · Running"));
    assert!(host.screen().contains("Provisional"));
    assert!(!host.screen().contains("private reasoning"));
    assert!(host.live().writer.is_none());
    let request = host.live().view.request.clone().unwrap();
    host.client.key(KeyCode::Tab);
    let advanced = host.client.app.history.position().unwrap().clone();
    assert!(advanced.head > pinned.head);
    assert_eq!(advanced.applied, pinned.applied);
    assert!(host.screen().contains("Unread"));
    host.client.app.complete(stale);
    assert_eq!(host.client.app.history.position(), Some(&advanced));
    host.client.draw();

    host.client.key(KeyCode::Char('l'));
    host.client.event(&Event::FocusLost);
    host.client.resize(50, 14);
    assert_eq!(host.client.focus(), &Id::Window);
    host.client.key(KeyCode::Char('q'));
    host.client.resize(60, 18);
    host.client.event(&Event::FocusGained);
    assert_eq!(host.client.focus(), &draft());
    assert!(host.screen().contains("next draft"));
    host.client.settle().await;
    assert!(host.screen().contains("Completed"));
    assert!(host.screen().contains("Recorded"));
    assert!(!host.screen().contains("Provisional"));
    assert_eq!(host.screen().matches("West gate.").count(), 1);
    assert_eq!(host.live().view.answer.text(), "West gate.");
    assert!(!host.screen().contains("private reasoning"));
    assert!(host.live().view.approvals.is_empty() && host.live().view.questions.is_empty());
    // A draft exists and a new send would now be possible, but the first
    // frame's button must never submit the new text.
    assert_eq!(host.client.app.act(&action), None);
    assert!(host.live().writer.is_some());

    let final_pin = host.client.app.history.position().unwrap().clone();
    assert_eq!(final_pin.applied, pinned.applied);
    assert!(final_pin.head > host.live().view.cursor.last());
    let reader = host.live().writer.as_ref().unwrap().reader();
    assert_eq!(
        reader.offload(SessionReader::head).await.unwrap(),
        final_pin.head
    );

    host.client.key(KeyCode::Tab);
    assert!(host.screen().contains("Unread"));
    host.client.key(KeyCode::Char('f'));
    host.client.settle().await;
    assert!(host.client.app.history.following());
    assert_eq!(
        host.client.app.history.position().unwrap().applied,
        final_pin.head
    );
    assert!(!host.screen().contains("Unread"));

    let rows = host.finish(1).await;
    check_recording(&rows, &request, prompt, &final_pin);
}

fn check_recording(
    rows: &[DurableEvent],
    request: &ClientCommandId,
    prompt: &str,
    final_pin: &Position,
) {
    let messages: Vec<_> = rows
        .iter()
        .filter_map(|row| {
            if let Durable::MessageReceived { content, .. } = &row.event {
                Some((row.command.as_ref(), content.as_slice()))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        messages,
        [(Some(request), [InputPart::text(prompt)].as_slice())]
    );

    // A replay with every preview lost still replaces the answer exactly once.
    let mut replay = TurnView::new(Cursor::new(final_pin.session), None, RoleId::new("main"));
    for _ in 0..2 {
        for row in rows {
            replay.apply(Update::Committed(Box::new(row.clone())));
        }
    }
    let Durable::InvocationFinished { invocation, .. } = &rows.last().unwrap().event else {
        panic!("the last committed reply is missing");
    };
    replay.apply(Update::Preview(EphemeralEvent::new(
        final_pin.session,
        Ephemeral::TextDelta {
            invocation: *invocation,
            index: BlockIndex::FIRST,
            text: "late text".into(),
        },
    )));
    assert_eq!(replay.answer.text(), "West gate.");
}

#[tokio::test]
async fn a_long_reply_scrolls_without_editing_the_draft_or_rendering_controls() {
    let text = format!("First\n{}Last\u{1b}[2J", "interior\n".repeat(20));
    let mut host = Host::open(Script::new().turn(Turn::new().text(text))).await;
    host.client.key(KeyCode::Char('l'));
    host.client.event(&Event::Paste("show rows".into()));
    host.client.event(&send());
    host.client.settle().await;
    host.client.event(&Event::Paste("unchanged".into()));
    assert!(host.screen().contains(r"Last\u001B[2J"));
    assert!(!host.screen().contains("First"));
    host.client.key(KeyCode::PageUp);
    assert!(host.screen().contains("First"));
    let answer = host
        .client
        .tree()
        .node(&Id::Live(Control::Output))
        .unwrap()
        .bounds;
    host.client.click(answer.x, answer.y);
    assert!(host.screen().contains(r"Last\u001B[2J"));
    assert!(host.screen().contains("unchanged"));
    assert_eq!(host.client.focus(), &draft());
    host.finish(1).await;
}

#[tokio::test(start_paused = true)]
async fn resizing_preserves_a_response_bookmark_and_following_resets_on_a_new_turn() {
    let reply = (1..=60)
        .map(|n| format!("Reply line {n:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    let script = Script::new()
        .turn(
            Turn::new()
                .text(reply.clone())
                .delay(Duration::from_secs(10))
                .text("\nMore text"),
        )
        .turn(Turn::new().text(reply));
    let mut host = Host::open(script).await;
    host.client.resize(60, 18);
    host.client.key(KeyCode::Char('l'));
    host.client.event(&Event::Paste("read".into()));
    host.client.event(&send());
    while !host.screen().contains("Reply line 60") {
        host.next().await;
    }
    host.check_resize_round_trip();
    assert_eq!(host.live().anchor, Anchor::End);
    host.client.key(KeyCode::PageUp);
    host.client.key(KeyCode::PageUp);
    assert!(!host.screen().contains("Reply line 60"));
    assert!(!host.screen().contains("Reply line 01"));
    host.check_resize_round_trip();
    host.client.settle().await;
    assert!(!host.screen().contains("More text"));
    assert_eq!(host.client.focus(), &draft());

    host.client.event(&Event::Paste("read again".into()));
    host.client.event(&send());
    host.client.settle().await;
    assert!(host.screen().contains("Reply line 60"));
    host.finish(2).await;
}

#[tokio::test]
async fn rejection_and_failed_stream_are_distinct_and_do_not_submit_again() {
    for rejected in [true, false] {
        let mut script = Script::new();
        if !rejected {
            script = script.turn(
                Turn::new()
                    .text("Partial")
                    .fail(ProviderError::InvalidRequest(ErrorDetail::new(
                        "untrusted diagnostic\u{1b}",
                    ))),
            );
        }
        let mut host = Host::open(script).await;
        if rejected {
            host.live().writer.as_ref().unwrap().stop_for_test().await;
        }
        host.client
            .action(Id::Live(Control::Open), Action::Activate);
        host.client.event(&Event::Paste("send once".into()));
        let button = host
            .client
            .tree()
            .node(&Id::Live(Control::Send))
            .unwrap()
            .bounds;
        host.client.click(button.x, button.y);
        host.client.click(button.x, button.y);
        host.client.settle().await;
        assert!(!host.screen().contains("untrusted diagnostic"));
        assert_eq!(host.client.focus(), &draft());
        if rejected {
            assert!(host.screen().contains("Rejected"));
            assert!(!host.live().view.accepted);
            assert!(matches!(
                host.live().outcome,
                Some(Ok(Outcome::Rejected(ErrorKind::InvalidCommand)))
            ));
        } else {
            assert!(host.screen().contains("Failed"));
            assert_eq!(host.screen().matches("Partial").count(), 1);
            assert!(host.live().view.accepted);
            assert!(matches!(
                host.live().outcome,
                Some(Ok(Outcome::Failed(ErrorKind::InvalidRequest)))
            ));
        }
        host.finish(usize::from(!rejected)).await;
    }
}

#[tokio::test]
async fn deliberate_sends_get_distinct_ids_and_key_repeat_cannot_activate() {
    let script = Script::new()
        .turn(Turn::new().text("First"))
        .turn(Turn::new().text("Second"));
    let mut host = Host::open(script).await;
    host.client.key(KeyCode::Char('l'));
    for text in ["First", "Second"] {
        host.client.event(&Event::Paste("same text".into()));
        let repeat = KeyEvent::new_with_kind(
            KeyCode::Char('s'),
            KeyModifiers::CONTROL,
            KeyEventKind::Repeat,
        );
        host.client.event(&Event::Key(repeat));
        assert!(host.live().writer.is_some());
        host.client
            .action(Id::Live(Control::Send), Action::Activate);
        host.client.settle().await;
        assert!(host.screen().contains(text));
    }
    assert!(!host.screen().contains("First"));
    let rows = host.finish(2).await;
    let ids: Vec<_> = rows
        .iter()
        .filter(|row| matches!(row.event, Durable::MessageReceived { .. }))
        .map(|row| row.command.as_ref().unwrap())
        .collect();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
}

#[test]
fn concurrent_operations_and_late_previews_keep_their_own_identity() {
    let ids = SequentialIdGen::starting_at(1);
    let session = ids.next_id();
    let invocation = ids.next_id();
    let [first, second] = [ids.next_id(), ids.next_id()];
    let mut view = TurnView::new(Cursor::new(session), None, RoleId::new("main"));
    let row = |seq, event| {
        Update::Committed(Box::new(DurableEvent::new(
            session,
            Seq::new(seq),
            ids.next_id(),
            Timestamp::from_millis(0),
            event,
        )))
    };
    let progress = |operation, progress| {
        Update::Preview(EphemeralEvent::new(
            session,
            Ephemeral::ToolCallProgress {
                operation,
                progress,
                total: None,
                message: None,
            },
        ))
    };
    for (seq, operation) in [(1, first), (2, second)] {
        view.apply(row(
            seq,
            Durable::ToolCallStarted {
                operation,
                invocation,
                call: "call".into(),
                tool: "demo".into(),
                arguments: serde_json::Value::Null,
            },
        ));
    }
    view.apply(progress(first, 2.0));
    view.apply(progress(second, 1.0));
    view.apply(progress(first, 3.0));
    assert_eq!(view.progress[&first], Some(3.0));
    assert_eq!(view.progress[&second], Some(1.0));
    view.apply(row(
        3,
        Durable::ToolCallFinished {
            operation: first,
            status: ToolCallStatus::Succeeded,
            result: ToolOutput::default(),
        },
    ));
    view.apply(progress(first, 4.0));
    assert!(!view.progress.contains_key(&first));
    assert_eq!(view.last_tool, Some(ToolCallStatus::Succeeded));
    assert_eq!(view.progress[&second], Some(1.0));
}
