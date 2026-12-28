//! Pinned dispatch evidence and explicit display of stored request bytes (#1641).

use std::sync::Arc;

use anyhow::Context;
use crossterm::event::{KeyEvent, KeyModifiers};
use verona_content::item::{Item as Message, Role as Author};
use verona_core::{
    prepare::{ModelConfig, RequestPreamble},
    session::{EventDraft, Session, SessionEnv},
};
use verona_model::{
    apply::Payload,
    id::{IdGen, SequentialIdGen},
    invocation::{InvocationInput, InvocationProgress, InvocationProgressed},
    refs::{ActorRef, EntryRef, EventRef},
};
use verona_provider::adapter::SourceMap;
use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};
use verona_types::MediaType;

use super::*;
use crate::tui::{Event, tests::Client};

struct Fixture {
    reader: SessionReader,
    id: InvocationId,
    revision: Seq,
    prepared: Seq,
    attempted: Seq,
    completed: Seq,
    broken: InvocationId,
    absent: InvocationId,
    head: Seq,
}

async fn recording() -> Fixture {
    crate::runtime::blocking(|| {
        let mut session = Session::create(SessionEnv::new(
            Arc::new(SqliteJournal::open_in_memory()?),
            Arc::new(MemoryObjectStore::new()),
        ))?;
        let epoch = session.start_epoch(&RequestPreamble::default())?;
        session.receive_user_message(&Message::text(Author::User, "Private prompt"))?;
        let revision = session.head();
        let id = session.next_id();
        let mut map = SourceMap::new();
        map.push("/private-pointer", "private-source".into(), None);
        let input = InvocationInput {
            included_source_refs: vec![SourceRef::External {
                locator: "private-location".into(),
                digest: None,
            }],
            request_ref: session.put(&MediaType::OCTET_STREAM, b"secret-body\x1b[2J")?,
            model_config_ref: session.put_json(&ModelConfig::new("demo"))?,
            source_map_ref: Some(session.put_json(&map)?),
            invocation_id: id,
            observed_through_seq: revision,
            epoch_id: epoch.id,
            control_revision_ref: epoch.defined_by,
            preamble_ref: epoch.preamble_ref,
            context_revision_id: session
                .state()
                .head_revision_id
                .context("fixture revision")?,
            adapter_version: "test".into(),
            adapter_id: "local".into(),
            cache_marks: None,
            omitted_bound_content: Vec::new(),
            reported_transformations_ref: None,
            wire_dialect: None,
        };
        let commit = |session: &mut Session, payload| -> Result<Seq> {
            session.commit(vec![EventDraft::new(
                session.next_id(),
                ActorRef::Harness,
                payload,
            )])?;
            Ok(session.head())
        };
        let prepared = commit(&mut session, Payload::InvocationPrepared(input.clone()))?;
        let attempted = commit(
            &mut session,
            Payload::InvocationDispatched(InvocationProgressed {
                invocation_id: id,
                progress: InvocationProgress::DispatchAttempted { attempt_ref: None },
            }),
        )?;
        let output_ref = session.put_json(&"private-answer")?;
        let completed = commit(
            &mut session,
            Payload::InvocationCompleted(InvocationProgressed {
                invocation_id: id,
                progress: InvocationProgress::OutputReceived { output_ref },
            }),
        )?;
        let broken = session.next_id();
        let bad = InvocationInput {
            invocation_id: broken,
            observed_through_seq: completed,
            source_map_ref: Some(session.put_json(&"private-map-failure")?),
            ..input
        };
        let head = commit(&mut session, Payload::InvocationPrepared(bad))?;
        Ok(Fixture {
            reader: session.reader(),
            id,
            revision,
            prepared,
            attempted,
            completed,
            broken,
            absent: session.next_id(),
            head,
        })
    })
    .await
    .unwrap()
}

async fn pinned(fixture: &Fixture, at: Seq) -> Client {
    let mut client = Client::new(96, 28);
    client
        .app
        .attach_history("demo".into(), fixture.reader.clone(), fixture.head);
    assert!(client.app.history.apply(at));
    client.draw();
    client.key(KeyCode::Char('e'));
    client.settle().await;
    client.key(KeyCode::Char('i'));
    client.settle().await;
    client
}

fn evidence(client: &Client) -> &str {
    &client
        .tree()
        .node(&Id::Invocation(Control::Evidence))
        .unwrap()
        .name
}

#[tokio::test]
async fn a_source_identifies_the_journal_that_defines_it() {
    let f = recording().await;
    let ids = SequentialIdGen::new();
    let entry_id = ids.next_id();
    let event_id = ids.next_id();
    let sessions = [f.reader.id(), ids.next_id()];
    let summary = f
        .reader
        .offload(move |reader| -> Result<_> {
            let mut frozen = reader
                .invocation_at(f.id, f.prepared)?
                .context("prepared invocation")?;
            for session_id in sessions {
                frozen.record.input.included_source_refs.extend([
                    SourceRef::Entry {
                        entry: EntryRef {
                            session_id,
                            entry_id,
                        },
                    },
                    SourceRef::Event {
                        event: EventRef {
                            session_id,
                            event_id,
                        },
                    },
                ]);
            }
            Ok(Summary::project(reader, &frozen))
        })
        .await
        .unwrap();
    for session in sessions {
        assert!(
            summary
                .lines
                .contains(&format!("Entry {entry_id} · session {session}"))
        );
        assert!(
            summary
                .lines
                .contains(&format!("Event {event_id} · session {session}"))
        );
    }
    assert!(summary.lines.iter().all(|line| !line.contains("private")));
}

#[tokio::test]
async fn a_filter_during_reload_keeps_focus_and_esc_returns_to_the_link() {
    let f = recording().await;
    let mut client = pinned(&f, f.head).await;
    client.key(KeyCode::End);
    assert_eq!(client.focus(), &Id::Row(Item::Invocation(f.broken)));
    client.key(KeyCode::Char('r'));
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste("Completed".into()));
    client.settle().await;
    assert_eq!(client.focus(), &Id::Filter);
    assert_eq!(
        client.app.browser().selected().unwrap().id,
        Item::Invocation(f.id)
    );
    assert_eq!(evidence(&client).trim(), "Completed · receipt confirmed");
    client.key(KeyCode::Esc);
    client.settle().await;
    assert_eq!(client.focus(), &Id::Row(Item::Invocation(f.broken)));
    assert_eq!(evidence(&client).trim(), "Request unreadable");
}

#[tokio::test]
async fn a_new_request_cannot_take_the_place_of_one_hidden_by_a_temporary_filter() {
    let f = recording().await;
    let mut client = Client::new(96, 28);
    client
        .app
        .attach_history("demo".into(), f.reader.clone(), f.completed);
    client.app.history.toggle_follow();
    client.draw();
    client.key(KeyCode::Char('e'));
    client.settle().await;
    client.key(KeyCode::Char('i'));
    client.settle().await;
    assert_eq!(client.focus(), &Id::Row(Item::Invocation(f.id)));

    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste("Prepared".into()));
    assert!(client.app.browser().selected().is_none());
    client.app.observe_head(f.reader.id(), f.head);
    client.settle().await;
    assert_eq!(client.focus(), &Id::Filter);
    assert_eq!(
        client.app.browser().selected().unwrap().id,
        Item::Invocation(f.broken)
    );
    client.key(KeyCode::Esc);
    client.settle().await;
    assert_eq!(client.focus(), &Id::Row(Item::Invocation(f.id)));
    assert_eq!(evidence(&client).trim(), "Completed · receipt confirmed");
}

async fn following_preparation(f: &Fixture) -> Client {
    let mut client = Client::new(60, 18);
    client
        .app
        .attach_history("demo".into(), f.reader.clone(), f.prepared);
    client.app.history.toggle_follow();
    client.draw();
    client.key(KeyCode::Char('e'));
    client.settle().await;
    client.key(KeyCode::Char('i'));
    client.settle().await;
    assert_eq!(client.focus(), &Id::Row(Item::Invocation(f.id)));
    client
}

#[tokio::test]
async fn dispatch_during_a_revision_jump_keeps_the_origin_until_back() {
    let f = recording().await;
    for (filter, keep, another_append) in [
        ("Prepared".to_owned(), false, false),
        ("Prepared".to_owned(), false, true),
        (f.id.to_string(), true, true),
    ] {
        let mut client = following_preparation(&f).await;
        client.key(KeyCode::Char('/'));
        client.event(&Event::Paste(filter));
        client.key(KeyCode::Enter);
        client.key(KeyCode::Char('o'));
        for head in [f.attempted, f.completed] {
            client.app.observe_head(f.reader.id(), head);
            client.settle().await;
            assert_eq!(client.focus(), &Id::Row(Item::Event(f.revision)));
            assert_eq!(client.app.history.position().unwrap().applied, head);
        }
        client.key(KeyCode::Esc);
        if another_append {
            // A new prepared request can arrive before the return read.
            client.app.observe_head(f.reader.id(), f.head);
        }
        client.settle().await;
        assert_eq!(client.focus(), &Id::Row(Item::Invocation(f.id)));
        assert_eq!(evidence(&client).trim(), "Completed · receipt confirmed");
        assert_eq!(client.app.browser().filtered(), keep);
    }
}

#[tokio::test]
async fn cancelling_a_filter_on_either_side_of_the_return_read_restores_the_link() {
    let f = recording().await;
    for cancel_before_reply in [true, false] {
        let mut client = following_preparation(&f).await;
        client.key(KeyCode::Char('/'));
        client.event(&Event::Paste("Prepared".into()));
        client.key(KeyCode::Enter);
        client.key(KeyCode::Char('o'));
        client.app.observe_head(f.reader.id(), f.completed);
        client.settle().await;
        client.key(KeyCode::Esc);
        client.key(KeyCode::Char('/'));
        // A replacement read finds another row that now fits the filter.
        client.app.observe_head(f.reader.id(), f.head);
        if cancel_before_reply {
            client.draw();
        } else {
            client.settle().await;
            assert_eq!(client.focus(), &Id::Filter);
            assert_eq!(
                client.app.browser().selected().unwrap().id,
                Item::Invocation(f.broken)
            );
        }
        client.key(KeyCode::Esc);
        client.settle().await;
        assert_eq!(client.focus(), &Id::Row(Item::Invocation(f.id)));
        assert_eq!(evidence(&client).trim(), "Completed · receipt confirmed");
        assert!(!client.app.browser().filtered());
    }
}

#[tokio::test]
async fn a_fresh_filter_while_returning_takes_precedence_over_the_link() {
    let f = recording().await;
    let mut client = following_preparation(&f).await;
    client.key(KeyCode::Char('o'));
    client.app.observe_head(f.reader.id(), f.completed);
    client.settle().await;
    client.key(KeyCode::Esc);
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste("Prepared".into()));
    client.key(KeyCode::Enter);
    client.settle().await;
    assert!(client.app.browser().selected().is_none());
    assert_eq!(evidence(&client).trim(), "No selection");
    client.app.observe_head(f.reader.id(), f.head);
    client.settle().await;
    assert_eq!(client.focus(), &Id::Row(Item::Invocation(f.broken)));
    assert!(client.app.browser().filtered());
}

#[tokio::test]
async fn head_updates_keep_the_requested_invocation_and_respect_the_pin() {
    let f = recording().await;
    for following in [false, true] {
        let mut client = Client::new(96, 28);
        client
            .app
            .attach_history("demo".into(), f.reader.clone(), f.prepared);
        if following {
            client.app.history.toggle_follow();
        }
        client.draw();
        client.key(KeyCode::Char('e'));
        client.settle().await;
        client.key(KeyCode::Char('i'));
        client.settle().await;
        assert_eq!(client.focus(), &Id::Row(Item::Invocation(f.id)));
        client.key(KeyCode::Char('/'));
        client.event(&Event::Paste(f.id.to_string()));
        for at in [f.attempted, f.completed, f.head] {
            client.app.observe_head(f.reader.id(), at);
            client.draw();
            assert_eq!(client.focus(), &Id::Filter);
        }
        client.settle().await;
        assert_eq!(client.focus(), &Id::Filter);
        client.key(KeyCode::Esc);
        client.settle().await;
        assert_eq!(client.focus(), &Id::Row(Item::Invocation(f.id)));
        let expected = if following {
            "Completed · receipt confirmed"
        } else {
            "Prepared · receipt unconfirmed"
        };
        assert_eq!(evidence(&client).trim(), expected);
        assert_eq!(client.app.history.position().unwrap().head, f.head);
    }
}

#[tokio::test]
async fn preparation_attempt_and_completion_are_visible_only_at_their_own_boundary() {
    let f = recording().await;
    assert_eq!(f.prepared.next().unwrap(), f.attempted);
    assert_eq!(f.attempted.next().unwrap(), f.completed);
    for (at, expected) in [
        (f.revision, "No requests at N"),
        (f.prepared, "Prepared · receipt unconfirmed"),
        (f.attempted, "Dispatch attempted · receipt unconfirmed"),
        (f.completed, "Completed · receipt confirmed"),
    ] {
        let client = pinned(&f, at).await;
        assert_eq!(evidence(&client).trim(), expected);
        assert!(client.line(4).contains(expected));
        if at != f.revision {
            assert_eq!(client.focus(), &Id::Row(Item::Invocation(f.id)));
            let row = client.app.browser().selected().unwrap();
            assert!(row.detail.iter().any(|line| line == "Model demo"));
            assert!(
                row.detail
                    .iter()
                    .all(|line| !line.contains("private") && !line.contains("secret"))
            );
            assert_eq!(row.label.contains("Completed"), at == f.completed);
        }
        assert!(
            client
                .tree()
                .nodes
                .iter()
                .all(|node| !node.name.contains("private") && !node.name.contains("secret"))
        );
    }
    assert_eq!(f.reader.head().unwrap(), f.head);
}

#[tokio::test]
async fn only_plain_v_reveals_private_text_in_requests_and_resolved() {
    let f = recording().await;
    let mut client = pinned(&f, f.completed).await;
    for text in ["secret-body", "Private prompt"] {
        client.key(KeyCode::Char('/'));
        client.key(KeyCode::Char('v'));
        assert_eq!(client.focus(), &Id::Filter);
        assert!(client.app.browser().filtered());
        client.key(KeyCode::Esc);
        client.settle().await;
        for modifiers in [KeyModifiers::CONTROL, KeyModifiers::ALT] {
            client.event(&Event::Key(KeyEvent::new(KeyCode::Char('v'), modifiers)));
            assert!(client.app.jobs.is_empty());
            assert!((0..28).all(|y| !client.line(y).contains(text)));
        }
        client.key(KeyCode::Char('v'));
        client.settle().await;
        assert!((0..28).any(|y| client.line(y).contains(text)));
        client.key(KeyCode::Char('v'));
        assert!((0..28).all(|y| !client.line(y).contains(text)));
        // Return from Requests to the input entry in Resolved.
        client.key(KeyCode::Char('e'));
    }
}

#[tokio::test]
async fn private_text_never_enters_labels_and_back_restores_the_invocation() {
    let f = recording().await;
    let mut client = pinned(&f, f.completed).await;
    let show = client
        .tree()
        .node(&Id::Invocation(Control::Reveal))
        .unwrap()
        .bounds;
    client.click(show.x, show.y);
    client.resize(60, 18);
    client.settle().await;
    client.key(KeyCode::Char('?'));
    assert_eq!(client.focus(), &Id::Close);
    client.key(KeyCode::Esc);
    assert_eq!(client.focus(), &Id::Detail);
    assert!((0..18).any(|y| client.line(y).contains(r"secret-body\u001B")));
    assert!(
        client
            .tree()
            .nodes
            .iter()
            .all(|node| !node.name.contains("secret"))
    );
    client.key(KeyCode::Char('o'));
    client.settle().await;
    assert_eq!(client.focus(), &Id::Row(Item::Event(f.revision)));
    assert_eq!(client.app.history.position().unwrap().applied, f.completed);
    client.key(KeyCode::Esc);
    assert_eq!(
        client.app.browser().selected().unwrap().id,
        Item::Invocation(f.id)
    );
    assert!((0..18).all(|y| !client.line(y).contains("secret")));
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste("secret-body".into()));
    client.key(KeyCode::Enter);
    assert!(client.app.browser().selected().is_none());
}

#[tokio::test]
async fn absence_damage_and_stale_text_cannot_substitute_another_request() {
    let f = recording().await;
    let mut client = pinned(&f, f.head).await;
    assert_eq!(client.focus(), &Id::Row(Item::Invocation(f.broken)));
    assert_eq!(evidence(&client).trim(), "Request unreadable");
    assert!(
        client
            .tree()
            .node(&Id::Invocation(Control::Reveal))
            .is_none()
    );
    client.key(KeyCode::Home);
    client.settle().await;
    client.action(Id::Invocation(Control::Reveal), Action::Activate);
    let old = client.app.jobs.join_next().await.unwrap().unwrap().unwrap();
    client.key(KeyCode::Tab);
    client.key(KeyCode::Down);
    client.key(KeyCode::Up);
    client.app.complete(old);
    client.draw();
    client.settle().await;
    assert_eq!(client.focus(), &Id::Row(Item::Invocation(f.id)));
    assert!((0..28).all(|y| !client.line(y).contains("secret")));
    client.app.open_invocations(Some(f.absent));
    client.settle().await;
    assert_eq!(client.focus(), &Id::Row(Item::Invocation(f.absent)));
    assert_eq!(evidence(&client).trim(), "Request absent at N");
    client.key(KeyCode::Home);
    let old = client.app.jobs.join_next().await.unwrap().unwrap().unwrap();
    assert!(client.app.history.apply(f.prepared));
    client.app.open_resolved();
    client.app.complete(old);
    client.settle().await;
    client.key(KeyCode::Char('i'));
    client.settle().await;
    assert_eq!(evidence(&client).trim(), "Prepared · receipt unconfirmed");
    assert!(
        client
            .tree()
            .node(&Id::Row(Item::Invocation(f.broken)))
            .is_none()
    );
}

#[test]
fn text_pages_keep_original_json_spelling_and_escape_controls_across_utf8_boundaries() {
    let original = format!(
        "{{\"n\":1.0, \"n\":1}}\x1b[H{}a",
        "界\u{202e}".repeat(PAGE_BYTES)
    );
    let mut displayed = String::new();
    for page in 0..original.len().div_ceil(PAGE_BYTES) {
        let lines = private_page(original.as_bytes(), page).unwrap();
        assert!(lines.len() < 256);
        for line in lines {
            assert_eq!(line, safe(&line));
            displayed.push_str(&line);
        }
    }
    assert_eq!(displayed, Escaped::line(original).to_string());
    assert!(private_page(&[0xff], 0).unwrap()[0].contains("Non-UTF-8"));
    assert!(private_page(&[], 0).is_err());
}
