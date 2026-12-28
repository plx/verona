//! Replayable storage, navigation and late-completion journeys (#1637).

use std::sync::{Arc, Mutex};

use serde_json::json;
use verona_core::session::SessionEnv;
use verona_model::{
    event::EventKind,
    id::{IdGen, SequentialIdGen},
    refs::ActorRef,
};
use verona_store::{
    journal::{
        Appended, Journal as StoreJournal, JournalError, NewEvent, SqliteJournal, StoredEvent,
        WithinAppend,
    },
    objects::MemoryObjectStore,
};
use verona_types::time::Timestamp;

use super::*;
use crate::tui::{history::History, tests::Client};

struct Counted {
    inner: SqliteJournal,
    ranges: Mutex<Vec<(Seq, Seq, usize)>>,
}

impl StoreJournal for Counted {
    fn head(&self, session: &SessionId) -> Result<Seq, JournalError> {
        self.inner.head(session)
    }

    fn read(&self, _: &SessionId, _: Seq) -> Result<Vec<StoredEvent>, JournalError> {
        panic!("the Journal must never ask for an unbounded range")
    }

    fn read_events_through(
        &self,
        session: &SessionId,
        after: Seq,
        through: Seq,
    ) -> Result<Vec<RawEvent>, JournalError> {
        let rows = self.inner.read_events_through(session, after, through)?;
        self.ranges
            .lock()
            // Preserve the read trace even if a test assertion panicked.
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((after, through, rows.len()));
        Ok(rows)
    }

    fn append_with(
        &self,
        _: &SessionId,
        _: Seq,
        _: &[NewEvent],
        _: &mut WithinAppend<'_>,
    ) -> Result<Appended, JournalError> {
        panic!("a history reader must never attempt a write")
    }
}

struct Recording {
    store: Arc<Counted>,
    ids: SequentialIdGen,
    reader: SessionReader,
    head: Seq,
}

impl Recording {
    fn new(start: u64) -> Self {
        let store = Arc::new(Counted {
            inner: SqliteJournal::open_in_memory().unwrap(),
            ranges: Mutex::default(),
        });
        let ids = SequentialIdGen::starting_at(start);
        let session = ids.next_id();
        let env = SessionEnv::new(
            Arc::<Counted>::clone(&store),
            Arc::new(MemoryObjectStore::new()),
        );
        let first = RawEvent {
            id: ids.next_id(),
            session_id: session,
            seq: Seq::new(1),
            recorded_at: Timestamp::from_millis(0),
            occurred_at: None,
            kind: EventKind::SessionCreated,
            schema_version: 1,
            actor: ActorRef::Harness,
            caused_by: Vec::new(),
            attribution: None,
            command_id: None,
            data: json!({}),
            unknown_fields: serde_json::Map::new(),
        };
        store
            .inner
            .append_events(&session, Seq::ZERO, &[first])
            .unwrap();
        Self {
            store,
            ids,
            reader: SessionReader::open(&env, session).unwrap(),
            head: Seq::new(1),
        }
    }

    fn append(&mut self, count: u64, damage_last: bool) {
        let session = self.reader.id();
        let mut entries = Vec::new();
        for offset in 1..=count {
            let seq = Seq::new(self.head.get() + offset);
            let mut row = RawEvent {
                id: self.ids.next_id(),
                session_id: session,
                seq,
                recorded_at: Timestamp::from_millis(0),
                occurred_at: None,
                kind: EventKind::SessionRenamed,
                schema_version: 1,
                actor: ActorRef::Harness,
                caused_by: Vec::new(),
                attribution: None,
                command_id: None,
                data: json!({"title":"PRIVATE recording"}),
                unknown_fields: serde_json::Map::new(),
            };
            match seq.get() {
                2 => row.kind = EventKind::parse("PRIVATE.future-kind"),
                3 => row.schema_version = u32::MAX,
                4 => row.data = json!({"title": ["PRIVATE"]}),
                _ => {}
            }
            let mut event = NewEvent::from_stored(&row.to_stored().unwrap());
            if damage_last && offset == count {
                event.payload = b"PRIVATE broken".to_vec();
            }
            entries.push(event);
        }
        self.head = self
            .store
            .inner
            .append(&session, self.head, &entries)
            .unwrap()
            .head;
    }

    fn attach(&self, client: &mut Client) {
        client
            .app
            .attach_history("test".into(), self.reader.clone(), self.head);
        client.draw();
    }
}

async fn fixture(count: u64) -> (Client, Recording) {
    let recording = crate::runtime::blocking(move || {
        let mut recording = Recording::new(1);
        recording.append(count - 1, false);
        Ok(recording)
    })
    .await
    .unwrap();
    let mut client = Client::new(140, 42);
    recording.attach(&mut client);
    client.key(KeyCode::Char('j'));
    client.settle().await;
    (client, recording)
}

fn jump(client: &mut Client, value: &str) {
    client.key(KeyCode::Char(':'));
    assert_eq!(client.focus(), &Id::Journal(Control::Input));
    assert!(client.tree().node(&Id::List).is_none());
    client.event(&Event::Paste(value.into()));
    client.key(KeyCode::Enter);
}

fn assert_position(client: &Client, highlight: u64, applied: u64, head: u64) {
    assert_eq!(client.app.journal.selected(), Some(Seq::new(highlight)));
    let pin = client.app.history.position().unwrap();
    assert_eq!((pin.applied, pin.head), (Seq::new(applied), Seq::new(head)));
    let status = client.tree().node(&Id::Journal(Control::Position)).unwrap();
    assert!(status.name.contains(&format!("N {applied}   H {head}")));
    assert!(client.line(status.bounds.y).contains(&status.name));
    assert_eq!(
        client
            .tree()
            .node(&Id::Row(Item::Event(Seq::new(highlight))))
            .unwrap()
            .selected,
        Some(true)
    );
}

#[tokio::test]
async fn a_large_history_is_windowed_and_a_clicked_row_stays_put_after_resize() {
    let (mut client, recording) = fixture(4_096).await;
    assert_position(&client, 4_096, 4_096, 4_096);
    assert_eq!(
        client.tree().node(client.focus()).unwrap().position,
        Some((4_096, 4_096))
    );
    client.key(KeyCode::Home);
    client.settle().await;
    client.key(KeyCode::Char('a'));
    client.key(KeyCode::End);
    client.settle().await;
    assert_position(&client, 4_096, 1, 4_096);
    client.resize(60, 18);
    let clicked = client.tree().node(&Id::List).unwrap().bounds;
    let point = (clicked.x + 2, clicked.y + 1);
    let before = client
        .tree()
        .nodes
        .iter()
        .find(|n| n.role == Role::Item && n.bounds.y == point.1)
        .unwrap()
        .clone();
    client.click(point.0, point.1);
    assert_eq!(client.focus(), &before.id);
    assert_eq!(
        client.tree().node(&before.id).unwrap().bounds,
        before.bounds
    );
    assert_eq!(client.app.history.position().unwrap().applied, Seq::new(1));
    let ranges = recording.store.ranges.lock().unwrap();
    assert_eq!(
        *ranges,
        [
            (Seq::new(4_000), Seq::new(4_096), 96),
            (Seq::ZERO, Seq::new(96), 96),
            (Seq::new(4_000), Seq::new(4_096), 96),
        ]
    );
}

#[tokio::test]
async fn a_jump_from_details_selects_the_requested_event_across_pages() {
    let (mut client, _) = fixture(4_096).await;
    client.key(KeyCode::Enter);
    assert_eq!(client.focus(), &Id::Detail);
    jump(&mut client, "12");
    client.settle().await;
    assert_position(&client, 12, 4_096, 4_096);
    assert_eq!(client.focus(), &Id::Row(Item::Event(Seq::new(12))));
    client.key(KeyCode::Char('a'));
    assert_position(&client, 12, 12, 4_096);
}

#[tokio::test]
async fn refreshing_the_same_event_preserves_its_row_as_the_page_moves() {
    for head in [30, 180] {
        let (mut client, mut recording) = fixture(head).await;
        client.resize(60, 18);
        for _ in 0..5 {
            client.key(KeyCode::Up);
        }
        let row = Id::Row(Item::Event(Seq::new(head - 5)));
        let before = client.tree().node(&row).unwrap().bounds;
        client.key(KeyCode::Tab);
        for _ in 0..2 {
            recording.append(1, false);
            client
                .app
                .observe_head(recording.reader.id(), recording.head);
            client.draw();
            assert!(client.tree().node(&row).is_none());
        }
        client.settle().await;
        assert_position(&client, head - 5, head, head + 2);
        assert_eq!(client.focus(), &Id::Detail);
        assert_eq!(client.tree().node(&row).unwrap().bounds, before);
    }
}

#[tokio::test]
async fn cancelling_a_filter_after_a_refresh_restores_the_original_highlight() {
    let (mut client, mut recording) = fixture(240).await;
    jump(&mut client, "12");
    client.settle().await;
    client.key(KeyCode::Enter);
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste("no match".into()));
    assert!(client.app.journal.selected().is_none());
    recording.append(2, false);
    client
        .app
        .observe_head(recording.reader.id(), recording.head);
    client.settle().await;
    assert_eq!(client.focus(), &Id::Filter);
    client.key(KeyCode::Esc);
    assert_position(&client, 12, 240, 242);
    assert_eq!(client.focus(), &Id::Detail);
    client.key(KeyCode::Char('r'));
    client.settle().await;
    assert_position(&client, 12, 240, 242);
    assert_eq!(client.focus(), &Id::Detail);
}

#[tokio::test]
async fn a_filter_started_during_a_page_read_can_return_to_the_jump_target() {
    let (mut client, _) = fixture(200).await;
    jump(&mut client, "12");
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste("no match".into()));
    client.settle().await;
    assert_eq!(client.focus(), &Id::Filter);
    client.key(KeyCode::Esc);
    assert_position(&client, 12, 200, 200);
    jump(&mut client, "185");
    client.key(KeyCode::Char('r'));
    client.settle().await;
    assert_position(&client, 185, 200, 200);
}

#[tokio::test]
async fn safe_metadata_jump_filter_and_independent_application() {
    let (mut client, _) = fixture(24).await;
    jump(&mut client, "2");
    assert_position(&client, 2, 24, 24);
    assert!(client.line(7).contains("Unknown event"));
    client.key(KeyCode::Down);
    assert!(client.line(8).contains("Unknown kind or version"));
    client.key(KeyCode::Down);
    assert!(client.line(8).contains("Unreadable payload"));
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste("PRIVATE".into()));
    client.key(KeyCode::Enter);
    assert!(client.app.browser().selected().is_none());
    client.key(KeyCode::Esc);
    jump(&mut client, "12");
    client.key(KeyCode::Enter);
    assert_position(&client, 12, 24, 24);
    client.action(Id::Journal(Control::Apply), Action::Activate);
    for invalid in [
        "",
        "0",
        "25",
        "-1",
        "+4",
        "12x",
        "18446744073709551616",
        "0000000000000000000019",
        "000000000000000000002x",
        "1\nq",
    ] {
        jump(&mut client, invalid);
        assert_position(&client, 12, 12, 24);
        assert!(client.line(4).contains("from 1 through H"));
    }
    client.key(KeyCode::Char(':'));
    for ch in "000000000000000000012".chars() {
        client.key(KeyCode::Char(ch));
    }
    client.key(KeyCode::Enter);
    assert_position(&client, 12, 12, 24);
    assert!(client.line(4).contains("from 1 through H"));
    jump(&mut client, "00000000000000000012");
    assert_position(&client, 12, 12, 24);
    assert!(!client.line(4).contains("from 1 through H"));
    client.key(KeyCode::Char(']'));
    assert_position(&client, 13, 13, 24);
    let button = client
        .tree()
        .node(&Id::Journal(Control::Earlier))
        .unwrap()
        .bounds;
    client.click(button.x, button.y);
    assert_position(&client, 12, 12, 24);
    assert!(
        client
            .tree()
            .nodes
            .iter()
            .all(|node| !node.name.contains("PRIVATE"))
    );
    assert!((0..42).all(|line| !client.line(line).contains("PRIVATE")));
}

#[tokio::test]
async fn old_replies_are_inert_even_after_reusing_the_same_position_and_session() {
    let (mut client, recording) = fixture(240).await;
    jump(&mut client, "12");
    let early = client.app.jobs.join_next().await.unwrap().unwrap().unwrap();
    jump(&mut client, "15");
    jump(&mut client, "12");
    assert!(client.app.jobs.is_empty());
    client.app.complete(early);
    client.draw();
    assert!(client.app.journal.selected().is_none());
    client.settle().await;
    assert_position(&client, 12, 240, 240);
    assert_eq!(recording.store.ranges.lock().unwrap().len(), 3);

    let mut history = History::default();
    history.attach("first".into(), recording.reader.clone(), recording.head);
    let mut reads = Reads::default();
    assert!(history.apply(Seq::new(12)));
    reads.request(history.position().unwrap(), View::Page(Seq::new(12)));
    let (old, _) = reads.next(&history).unwrap();
    assert!(history.apply(Seq::new(15)));
    assert!(history.apply(Seq::new(12)));
    assert!(!reads.finish(&history, &old));
    reads.request(history.position().unwrap(), View::Page(Seq::new(12)));
    let (prior, _) = reads.next(&history).unwrap();
    history.attach("second".into(), recording.reader.clone(), recording.head);
    history.attach("first".into(), recording.reader.clone(), recording.head);
    assert!(history.apply(Seq::new(12)));
    assert!(!reads.finish(&history, &prior));
    assert!(!reads.finish(&history, &old));
}

#[tokio::test]
async fn refresh_honors_the_pin_and_later_corruption_keeps_a_valid_prefix_reachable() {
    let (mut client, mut recording) = fixture(16).await;
    jump(&mut client, "12");
    client.key(KeyCode::Char('a'));
    recording.append(4, false);
    client.key(KeyCode::Char('r'));
    client.settle().await;
    assert_position(&client, 12, 12, 20);
    client.key(KeyCode::Char('f'));
    client.settle().await;
    assert_position(&client, 20, 20, 20);
    recording.append(2, false);
    client.key(KeyCode::Char('r'));
    client.settle().await;
    assert_position(&client, 22, 22, 22);
    recording.append(1, true);
    client.key(KeyCode::Char('r'));
    client.settle().await;
    assert!(client.app.journal.selected().is_none());
    assert!(client.line(4).contains("Read failed"));
    jump(&mut client, "12");
    client.settle().await;
    assert_position(&client, 12, 23, 23);
    assert!(client.line(4).contains("Nearby events unavailable"));
    client.key(KeyCode::Char('a'));
    client.key(KeyCode::Esc);
    assert_eq!(client.app.panel, Panel::Guide);
    assert_eq!(client.app.history.position().unwrap().applied, Seq::new(12));
}

#[tokio::test]
async fn changing_recordings_discards_old_rows_and_respects_an_active_editor() {
    let (mut client, original) = fixture(180).await;
    jump(&mut client, "1");
    let delayed = client.app.jobs.join_next().await.unwrap().unwrap().unwrap();
    let next = crate::runtime::blocking(|| Ok(Recording::new(10_000)))
        .await
        .unwrap();
    assert_ne!(original.reader.id(), next.reader.id());
    next.attach(&mut client);
    client.app.open_journal(next.head, Panel::Sessions);
    client.draw();
    client.app.complete(delayed);
    client.draw();
    assert!(client.app.journal.selected().is_none());
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste("created".into()));
    client.settle().await;
    assert_eq!(client.focus(), &Id::Filter);
    client.key(KeyCode::Enter);
    assert_position(&client, 1, 1, 1);
    assert_eq!(
        client.app.history.position().unwrap().session,
        next.reader.id()
    );
    client.app.observe_head(original.reader.id(), original.head);
    client.draw();
    assert_position(&client, 1, 1, 1);
}
