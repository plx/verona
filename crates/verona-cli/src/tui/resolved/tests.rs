//! Historical selection, origin links and offloaded detail reads (#1638).

use std::sync::Arc;

use verona_content::block::ToolCallBlock;
use verona_core::{
    prepare::RequestPreamble,
    session::{EventDraft, Session, SessionEnv},
};
use verona_model::{
    apply::Payload,
    refs::ActorRef,
    transition::{Append, NewEntry, append},
};
use verona_store::{
    journal::{NewEvent, SqliteJournal},
    objects::MemoryObjectStore,
};

use super::*;
use crate::tui::{Event, tests::Client};

struct Fixture {
    reader: SessionReader,
    empty: Seq,
    entries: Vec<(Seq, EntryId)>,
    head: Seq,
}

async fn fixture(damaged: bool) -> Fixture {
    crate::runtime::blocking(move || {
        let env = SessionEnv::new(
            Arc::new(SqliteJournal::open_in_memory()?),
            Arc::new(MemoryObjectStore::new()),
        );
        let mut writer = Session::create(env.clone())?;
        writer.start_epoch(&RequestPreamble::default())?;
        let empty = writer.head();
        let mut entries = Vec::new();
        for index in 0..4 {
            let message = (0..35)
                .map(|line| format!("Private {index} line {line:02} 界"))
                .collect::<Vec<_>>()
                .join("\n");
            writer.receive_user_message(&ContentItem::text(Author::User, message))?;
            let selected = writer
                .state()
                .context
                .head()
                .and_then(verona_model::tree::Path::head_id)
                .context("appended entry")?;
            entries.push((writer.head(), selected));
        }
        let mut head = writer.head();
        if damaged {
            let row = writer
                .reader()
                .events(Seq::ZERO, head)?
                .pop()
                .context("last event")?;
            let mut broken = NewEvent::from_stored(&row.to_stored()?);
            broken.id = writer.next_id();
            broken.payload = b"private broken envelope".to_vec();
            head = env.journal.append(&writer.id(), head, &[broken])?.head;
        }
        Ok(Fixture {
            reader: writer.reader(),
            empty,
            entries,
            head,
        })
    })
    .await
    .unwrap()
}

/// The response and the harness correction both cite the same invocation.
/// Stop before a retry could put a newer answer at the end of the path.
async fn correction() -> Fixture {
    crate::runtime::blocking(|| {
        let mut writer = Session::create(SessionEnv::new(
            Arc::new(SqliteJournal::open_in_memory()?),
            Arc::new(MemoryObjectStore::new()),
        ))?;
        writer.start_epoch(&RequestPreamble::default())?;
        let empty = writer.head();
        writer.receive_user_message(&ContentItem::text(Author::User, "Private question"))?;
        let first = writer
            .state()
            .context
            .head()
            .and_then(verona_model::tree::Path::head_id)
            .context("question entry")?;
        let mut entries = vec![(writer.head(), first)];
        let invocation_id = writer.next_id();
        let model = ActorRef::Model {
            invocation_id: Some(invocation_id),
        };
        for (actor, role, text) in [
            (model, Author::Assistant, "Recorded answer"),
            (ActorRef::Harness, Author::User, "Private correction"),
        ] {
            let event = writer.next_id();
            let id = writer.next_id();
            let entry = EntryBody::Content {
                content_ref: writer.put_json(&ContentItem::text(role, text))?,
                source_refs: vec![SourceRef::Invocation { invocation_id }],
                origin_attempt_id: None,
                protocol_group_id: None,
            };
            let transition = append(
                writer.state(),
                Append {
                    expected_head: writer.state().head_revision_id,
                    revision_id: writer.next_id(),
                    added: vec![NewEntry::new(id, entry)],
                    defined_by: writer.event_ref(event),
                },
            )?;
            writer.commit(vec![EventDraft::new(
                event,
                actor,
                Payload::ContextTransitionCommitted(Box::new(transition)),
            )])?;
            entries.push((writer.head(), id));
        }
        Ok(Fixture {
            reader: writer.reader(),
            empty,
            entries,
            head: writer.head(),
        })
    })
    .await
    .unwrap()
}

fn open(fixture: &Fixture) -> Client {
    let mut client = Client::new(96, 28);
    client
        .app
        .attach_history("demo".into(), fixture.reader.clone(), fixture.head);
    client.draw();
    client.key(KeyCode::Char('e'));
    client
}

fn apply(client: &mut Client, seq: Seq) {
    assert!(client.app.history.apply(seq));
    client.app.open_resolved();
    client.draw();
}

#[tokio::test]
async fn a_late_projection_or_detail_cannot_fill_a_different_pin_or_entry() {
    let fixture = fixture(true).await;
    let mut client = open(&fixture);
    client.settle().await;
    assert!(client.line(3).contains("Context unavailable"));
    assert!(client.app.browser().selected().is_none());
    apply(&mut client, fixture.empty);
    client.settle().await;
    assert!(client.line(3).contains("Empty path"));
    let [(a, first), (b, _), (c, _), (d, _)] = fixture.entries[..] else {
        panic!("four messages")
    };
    apply(&mut client, a);
    let earlier = client.app.jobs.join_next().await.unwrap().unwrap().unwrap();
    apply(&mut client, b);
    apply(&mut client, a);
    client.app.complete(earlier);
    client.draw();
    assert!(client.app.browser().selected().is_none());
    assert!(client.line(3).contains("Loading"));
    client.settle().await;
    assert_eq!(client.focus(), &Id::Row(Item::Entry(first)));
    assert!(client.line(3).contains(&format!("N {a} ")));
    assert!(client.line(3).contains("Historical"));
    apply(&mut client, c);
    client.settle().await;
    client.key(KeyCode::Char('v'));
    let text = client.app.jobs.join_next().await.unwrap().unwrap().unwrap();
    client.key(KeyCode::Tab);
    client.key(KeyCode::Down);
    client.key(KeyCode::Up);
    client.app.complete(text);
    client.draw();
    assert!((0..28).all(|y| !client.line(y).contains("Private")));
    apply(&mut client, d);
    client.settle().await;
    apply(&mut client, fixture.head);
    client.settle().await;
    assert!(client.tree().node(&Id::Row(Item::Entry(first))).is_none());
    assert!(client.tree().node(&Id::Resolved(Control::Origin)).is_none());
}

#[tokio::test]
async fn only_a_read_bounded_by_the_same_pin_survives_a_head_change() {
    let fixture = fixture(false).await;
    let mut history = crate::tui::history::History::default();
    let session = fixture.reader.id();
    let at = fixture.entries[0].0;
    history.attach("demo".into(), fixture.reader, at);
    let mut page = Reads::default();
    let mut state = Reads::default();
    let position = history.position().unwrap();
    page.request(position, ());
    let (earlier, _) = page.next(&history).unwrap();
    state.request_at_pin(position, ());
    assert!(history.observe_head(session, fixture.entries[1].0));
    assert!(!page.finish(&history, &earlier));
    let (pending, _) = state.next(&history).unwrap();
    assert!(history.observe_head(session, fixture.entries[2].0));
    assert!(state.finish(&history, &pending));
    state.request_at_pin(history.position().unwrap(), ());
    let (old, _) = state.next(&history).unwrap();
    assert!(history.apply(fixture.entries[1].0));
    assert!(history.apply(at));
    assert!(!state.finish(&history, &old));
    history.toggle_follow();
    state.request_at_pin(history.position().unwrap(), ());
    let (follow, _) = state.next(&history).unwrap();
    assert!(history.observe_head(session, fixture.head));
    assert!(!state.finish(&history, &follow));
}

#[tokio::test]
async fn a_newer_head_cannot_replace_or_restart_content_at_a_fixed_pin() {
    let fixture = fixture(false).await;
    let mut client = Client::new(96, 28);
    let session = fixture.reader.id();
    let [(_, first), (at, second), (later, _), (head, _)] = fixture.entries[..] else {
        panic!("four messages")
    };
    client.app.attach_history("demo".into(), fixture.reader, at);
    client.draw();
    client.key(KeyCode::Char('e'));
    let Completion::Resolved(mut reply) =
        client.app.jobs.join_next().await.unwrap().unwrap().unwrap()
    else {
        panic!("initial projection")
    };
    let Ok(Data::Path(path)) = &mut reply.result else {
        panic!("readable fixture")
    };
    // The same content is historical by the time its reply arrives.
    path.latest = Some(second);
    client.app.observe_head(session, later);
    client.app.complete(Completion::Resolved(reply));
    client.draw();
    assert!(client.app.jobs.is_empty());
    assert_eq!(client.focus(), &Id::Row(Item::Entry(first)));
    assert_eq!(client.app.resolved.revealed, None);
    client.key(KeyCode::Char('v'));
    let detail = client.app.jobs.join_next().await.unwrap().unwrap().unwrap();
    client.app.observe_head(session, head);
    client.app.complete(detail);
    client.draw();
    assert!(client.app.jobs.is_empty());
    assert_eq!(client.focus(), &Id::Detail);
    assert!(
        client
            .line(3)
            .contains(&format!("N {at}   H {head}   Historical"))
    );
    assert!((0..28).any(|y| client.line(y).contains("Private 0")));
}

#[tokio::test]
async fn only_a_visible_entry_can_anchor_the_first_visit_instead_of_the_latest_answer() {
    let fixture = correction().await;
    let (at, first) = fixture.entries[0];
    let answer = fixture.entries[1].1;
    for visible in [false, true] {
        let mut client = Client::new(96, 28);
        client
            .app
            .attach_history("demo".into(), fixture.reader.clone(), at);
        client.app.history.toggle_follow();
        client.draw();
        client.key(KeyCode::Char('e'));
        if !visible {
            client.resize(48, 12);
        }
        client.settle().await;
        client.app.observe_head(fixture.reader.id(), fixture.head);
        client.settle().await;
        client.resize(96, 28);
        let selected = if visible { first } else { answer };
        assert_eq!(client.focus(), &Id::Row(Item::Entry(selected)));
        assert_eq!(client.app.resolved.revealed, (!visible).then_some(answer));
        assert_eq!(
            (0..28).any(|y| client.line(y).contains("Recorded answer")),
            !visible
        );
    }
}

#[tokio::test]
async fn a_correction_keeps_its_link_but_only_the_answer_opens_automatically() {
    let fixture = correction().await;
    let mut client = open(&fixture);
    client.settle().await;
    assert_eq!(client.focus(), &Id::Row(Item::Entry(fixture.entries[1].1)));
    let answer = client.app.browser().selected().unwrap();
    assert_eq!(answer.label, "2  Assistant");
    assert!((0..28).any(|y| client.line(y).contains("Recorded answer")));
    let (_, link) = client.app.resolved.selected().unwrap();
    let invocation = link.invocation.unwrap();
    client.key(KeyCode::Down);
    assert_eq!(client.focus(), &Id::Row(Item::Entry(fixture.entries[2].1)));
    let input = client.app.browser().selected().unwrap();
    assert_eq!(input.label, "3  Input");
    assert_eq!(
        client.app.resolved.selected().unwrap().1.invocation,
        Some(invocation)
    );
    assert!(client.app.jobs.is_empty());
    assert!((0..28).all(|y| !client.line(y).contains("Private")));
    client.key(KeyCode::Char('v'));
    client.settle().await;
    assert!((0..28).any(|y| client.line(y).contains("Private correction")));
}

#[tokio::test]
async fn a_candidate_with_a_non_assistant_object_requires_explicit_consent() {
    let fixture = fixture(false).await;
    let mut client = open(&fixture);
    client.settle().await;
    // Model a mismatch between a defining envelope and the stored item.
    let app = &mut client.app;
    let position = app.history.position().unwrap();
    app.resolved.show_detail(position, Reveal::LatestAnswer);
    app.start_resolved_read();
    client.settle().await;
    assert!(client.app.resolved.revealed.is_none());
    assert!((0..28).all(|y| !client.line(y).contains("Private")));
    client.key(KeyCode::Char('v'));
    client.settle().await;
    assert!((0..28).any(|y| client.line(y).contains("Private 0")));
}

#[tokio::test]
async fn a_filter_during_load_cannot_reveal_an_input_in_place_of_the_latest_answer() {
    let fixture = fixture(false).await;
    let mut client = open(&fixture);
    let Completion::Resolved(mut reply) =
        client.app.jobs.join_next().await.unwrap().unwrap().unwrap()
    else {
        panic!("initial projection")
    };
    // Mark the final entry as the default answer at the projection boundary.
    // The user has already filtered it out before this reply arrives.
    let Ok(Data::Path(path)) = &mut reply.result else {
        panic!("readable fixture")
    };
    path.latest = Some(fixture.entries[3].1);
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste("2  Input".into()));
    client.app.complete(Completion::Resolved(reply));
    client.draw();
    assert_eq!(client.focus(), &Id::Filter);
    assert_eq!(client.app.resolved.revealed, None);
    assert!(client.app.jobs.is_empty());
    client.key(KeyCode::Enter);
    assert_eq!(client.focus(), &Id::Row(Item::Entry(fixture.entries[1].1)));
    assert!((0..28).all(|y| !client.line(y).contains("Private")));
}

#[tokio::test]
async fn a_filter_started_while_reloading_keeps_focus_and_its_cancel_target() {
    let fixture = fixture(false).await;
    let mut client = open(&fixture);
    client.settle().await;
    client.key(KeyCode::End);
    let target = client.focus().clone();
    client.key(KeyCode::Char('r'));
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste("2  Input".into()));
    client.settle().await;
    assert_eq!(client.focus(), &Id::Filter);
    assert_eq!(
        client.app.browser().selected().unwrap().id,
        Item::Entry(fixture.entries[1].1)
    );
    client.key(KeyCode::Esc);
    assert_eq!(client.focus(), &target);
}

#[tokio::test]
async fn a_filter_during_a_fold_keeps_the_surviving_predecessor_for_enter_and_escape() {
    let fixture = fixture(false).await;
    let (three, third) = fixture.entries[2];
    for (text, finish) in [("Input", KeyCode::Enter), ("no match", KeyCode::Esc)] {
        let mut client = open(&fixture);
        client.settle().await;
        client.key(KeyCode::End);
        assert_eq!(client.focus(), &Id::Row(Item::Entry(fixture.entries[3].1)));
        // The next path drops the fourth entry. The user begins editing
        // before the read finishes, possibly hiding every visible entry.
        apply(&mut client, three);
        client.key(KeyCode::Char('/'));
        client.event(&Event::Paste(text.into()));
        client.settle().await;
        assert_eq!(client.focus(), &Id::Filter);
        client.key(finish);
        assert_eq!(client.focus(), &Id::Row(Item::Entry(third)));
        assert_eq!(client.app.history.position().unwrap().applied, three);
    }
}

#[tokio::test]
async fn following_advances_the_pin_without_stealing_an_origin_jump() {
    let fixture = fixture(false).await;
    let mut client = Client::new(60, 18);
    let reader = &fixture.reader;
    let (origin, entry) = fixture.entries[0];
    client
        .app
        .attach_history("demo".into(), reader.clone(), origin);
    client.app.history.toggle_follow();
    client.draw();
    client.key(KeyCode::Char('e'));
    client.settle().await;
    assert_eq!(client.focus(), &Id::Row(Item::Entry(entry)));
    client.key(KeyCode::Char('o'));
    for &(head, _) in &fixture.entries[1..] {
        client.app.observe_head(reader.id(), head);
        client.settle().await;
        assert_eq!(client.focus(), &Id::Row(Item::Event(origin)));
        assert_eq!(client.app.history.position().unwrap().applied, head);
    }
    client.key(KeyCode::Esc);
    client.settle().await;
    assert_eq!(client.focus(), &Id::Row(Item::Entry(entry)));
    client.key(KeyCode::Char('j'));
    client.settle().await;
    assert_eq!(client.focus(), &Id::Row(Item::Event(fixture.head)));
}

#[tokio::test]
async fn a_temporary_filter_preserves_only_the_original_excerpt_and_its_scroll_position() {
    let fixture = fixture(false).await;
    let mut client = open(&fixture);
    client.resize(60, 18);
    client.settle().await;
    client.key(KeyCode::Char('v'));
    // The detail read returns while the selected entry is hidden.
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste("2  Input".into()));
    client.settle().await;
    assert!((0..18).all(|y| !client.line(y).contains("Private")));
    client.key(KeyCode::Esc);
    assert_eq!(client.focus(), &Id::Detail);
    assert!(client.line(9).contains("Private 0 line 00"));
    client.key(KeyCode::PageDown);
    let before = client.line(8);
    assert!(before.contains("Private 0 line"));
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste("no match".into()));
    assert!(client.app.browser().selected().is_none());
    client.key(KeyCode::Esc);
    assert_eq!(client.focus(), &Id::Detail);
    assert_eq!(client.line(8), before);
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste("2  Input".into()));
    client.key(KeyCode::Enter);
    client.key(KeyCode::Esc);
    client.key(KeyCode::Home);
    assert!(client.app.resolved.revealed.is_none());
    assert!((0..18).all(|y| !client.line(y).contains("Private")));
}

#[tokio::test]
async fn an_origin_jump_does_not_move_the_pin_and_back_restores_the_detail_anchor() {
    let fixture = fixture(false).await;
    let mut client = open(&fixture);
    client.settle().await;
    client.key(KeyCode::End);
    client.key(KeyCode::Char('v'));
    client.settle().await;
    assert_eq!(client.focus(), &Id::Detail);
    let (three, third) = fixture.entries[2];
    apply(&mut client, three);
    client.settle().await;
    assert_eq!(client.focus(), &Id::Row(Item::Entry(third)));
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste("2  Input".into()));
    client.key(KeyCode::Enter);
    let (two, second) = fixture.entries[1];
    assert_eq!(client.focus(), &Id::Row(Item::Entry(second)));
    client.key(KeyCode::Esc);
    assert_eq!(client.focus(), &Id::Row(Item::Entry(second)));
    client.action(Id::Resolved(Control::View), Action::Activate);
    client.resize(60, 18);
    client.settle().await;
    assert!(client.line(9).contains("Private 1 line 00"));
    client.key(KeyCode::PageDown);
    let before = client.line(8);
    assert!(before.contains("Private 1 line"));
    client.key(KeyCode::Char('?'));
    assert_eq!(client.focus(), &Id::Close);
    client.key(KeyCode::Esc);
    assert_eq!(client.focus(), &Id::Detail);
    assert_eq!(client.line(8), before);
    assert!(
        client
            .tree()
            .nodes
            .iter()
            .all(|node| !node.name.contains("Private"))
    );
    let origin = client
        .tree()
        .node(&Id::Resolved(Control::Origin))
        .unwrap()
        .bounds;
    client.click(origin.x, origin.y);
    client.settle().await;
    assert_eq!(client.focus(), &Id::Row(Item::Event(two)));
    assert_eq!(client.app.history.position().unwrap().applied, three);
    client.key(KeyCode::Esc);
    assert_eq!(client.app.panel, Panel::Resolved);
    assert_eq!(client.focus(), &Id::Detail);
    assert_eq!(client.line(8), before);
    client.resize(140, 42);
    assert!(
        client
            .tree()
            .node(&Id::Row(Item::Entry(second)))
            .unwrap()
            .selected
            .unwrap()
    );
}

#[test]
fn detail_is_bounded_and_tool_arguments_do_not_enter_it() {
    let call = ToolCallBlock::new("key", "tool", serde_json::json!({"private": "argument"}));
    let blocks = [
        ContentBlock::ToolCall(call),
        ContentBlock::text("\u{1b}[2J"),
        ContentBlock::text("text\n".repeat(500)),
    ];
    let lines = display_blocks(&blocks);
    assert_eq!(lines.len(), 41);
    assert!(lines.last().unwrap().contains("excerpt"));
    assert!(
        lines
            .iter()
            .all(|line| !line.contains("private") && !line.contains('\u{1b}'))
    );
}
