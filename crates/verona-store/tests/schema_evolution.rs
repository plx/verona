//! Frozen writer fixtures at the journal, projection and replay interfaces. Owned by #252.

#![cfg(test)]

use std::{fs, path::PathBuf, sync::Arc};

use proptest::prelude::*;
use serde_json::{Value, json};
use verona_model::{
    apply::{AnyEvent, Payload},
    control::{CancellationRequested, CancellationTarget},
    event::{EventKind, JournalEvent, RawEvent},
    id::{IdGen, Seq, SessionId, SystemIdGen},
    state::SessionState,
};
use verona_store::{
    catalog::ModelIndexer,
    journal::{Journal, NewEvent, UnixMillis},
    layout::ProjectStore,
    projections::{Projector, open_read_only, session_events},
    schema::StoreOptions,
};

const EARLY: &str = include_str!("fixtures/journal/early-v1.jsonl");
const LIFECYCLE: &str = include_str!("fixtures/journal/lifecycle-v1.jsonl");
const FORWARD: &str = include_str!("fixtures/journal/forward.jsonl");
const SESSION: &str = "ses_00000000000070008000000000000001";
const INVOCATION: &str = "inv_00000000000070008000000000000001";

struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "verona-schema-{}",
            SystemIdGen.next_id::<SessionId>()
        )))
    }

    fn open(&self) -> ProjectStore {
        ProjectStore::open(&self.0, Arc::new(ModelIndexer)).expect("open fixture project")
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn row(line: &str) -> NewEvent {
    let event: RawEvent = serde_json::from_str(line).expect("fixture envelope");
    NewEvent {
        id: event.id.to_string(),
        kind: event.kind.as_str().to_owned(),
        schema_version: event.schema_version,
        recorded_at: UnixMillis(event.recorded_at.as_millis()),
        payload: line.as_bytes().to_vec(),
    }
}

fn restored(fixtures: &[&str]) -> (Vec<AnyEvent>, SessionState) {
    let temp = Project::new();
    let session: SessionId = SESSION.parse().expect("fixture session");
    let rows: Vec<_> = fixtures
        .iter()
        .flat_map(|fixture| fixture.lines().map(row))
        .collect();
    temp.open()
        .append(SESSION, Seq::ZERO, &rows)
        .expect("write frozen envelopes");
    let store = temp.open();
    let state = store
        .load_session(session)
        .expect("restore historical session");
    let projector = Projector::new();
    projector
        .rebuild(&store, &session)
        .expect("rebuild old journal projections");
    assert_eq!(projector.cached_state(&session), Some(state.clone()));
    let connection = open_read_only(&store.session_path(&session), &StoreOptions::default())
        .expect("open read-only journal");
    let typed = session_events(&connection, &session).expect("read typed and raw history");
    assert_eq!(SessionState::replay(&typed).expect("cold replay"), state);
    let stored = store
        .read(SESSION, Seq::ZERO)
        .expect("reread immutable rows");
    assert_eq!(stored.len(), rows.len());
    for (original, persisted) in rows.iter().zip(stored) {
        assert_eq!(original.payload, persisted.payload);
        assert_eq!(original.schema_version, persisted.schema_version);
    }
    (typed, state)
}

#[test]
fn original_empty_v1_cancellation_replays_as_session_wide() {
    let (events, state) = restored(&[EARLY]);
    assert_eq!(state.applied_through_seq, Some(Seq::new(1)));
    assert!(state.controls.cancellation.is_some());
    assert_eq!(state.controls.cancellation_target, None);
    let JournalEvent::Known(event) = &events[0] else {
        panic!("expected known v1 cancellation")
    };
    assert_eq!(event.schema_version, 1);
    assert_eq!(
        event.data,
        Payload::CancellationRequested(CancellationRequested::default())
    );
    let upgraded = events[0].to_raw().unwrap();
    assert_eq!(upgraded.schema_version, 2);
    assert_eq!(upgraded.data, json!({}));
    assert_eq!(
        SessionState::replay(&[JournalEvent::from_raw(upgraded).unwrap()]).unwrap(),
        state
    );
}

#[test]
fn historical_targeted_v1_replays_while_newer_events_survive_raw() {
    let (events, state) = restored(&[LIFECYCLE, FORWARD]);
    assert_eq!(state.applied_through_seq, Some(Seq::new(5)));
    assert_eq!(state.session.title.as_deref(), Some("Compatibility check"));
    let target = CancellationTarget::Invocation {
        invocation_id: INVOCATION.parse().unwrap(),
    };
    assert_eq!(state.controls.cancellation_target, Some(target));
    let upgraded = events[2].to_raw().unwrap();
    let original: RawEvent = serde_json::from_str(LIFECYCLE.lines().last().unwrap()).unwrap();
    assert_eq!(
        upgraded,
        RawEvent {
            schema_version: 2,
            ..original
        }
    );
    let upgraded = AnyEvent::from_raw(upgraded).unwrap();
    let mut reencoded = events.clone();
    reencoded[2] = upgraded;
    assert_eq!(SessionState::replay(&reencoded).unwrap(), state);
    for (event, line) in events[3..].iter().zip(FORWARD.lines()) {
        assert!(matches!(event, JournalEvent::Raw(_)));
        assert_eq!(
            serde_json::to_value(event).unwrap(),
            serde_json::from_str::<Value>(line).unwrap()
        );
    }
    assert_eq!(events[0].to_raw().unwrap().schema_version, 1);
    assert_eq!(events[1].to_raw().unwrap().schema_version, 1);
}

proptest! {
    #[test]
    fn each_future_cancellation_version_preserves_values_and_skips_its_effect(
        version in 3u32..=u32::MAX,
        extension in prop::collection::vec(any::<i32>(), 0..24),
        target_id in any::<u64>(),
    ) {
        let mut original:RawEvent = serde_json::from_str(EARLY.trim()).unwrap();
        original.schema_version=version;
        original.data=json!({"target":{"type":"invocation","invocation_id":format!("inv_{target_id}")}, "new":extension});
        original.unknown_fields.insert("feature".into(),json!(extension));
        let event=AnyEvent::from_raw(original.clone()).unwrap();
        prop_assert!(matches!(event,JournalEvent::Raw(_)));
        prop_assert_eq!(event.to_raw().unwrap(),original);
        let state=SessionState::replay(&[event]).unwrap();
        prop_assert_eq!(state.applied_through_seq,Some(Seq::new(1)));
        prop_assert!(state.controls.cancellation.is_none());
    }
}

#[test]
fn malformed_supported_cancellation_fails_in_both_versions() {
    for version in [1, 2] {
        let mut raw: RawEvent = serde_json::from_str(EARLY.trim()).unwrap();
        raw.schema_version = version;
        raw.data = json!({"target":{"type":"invocation","invocation_id":"invalid"}});
        let error = AnyEvent::from_raw(raw).unwrap_err();
        assert_eq!(error.schema_version, version);
        assert_eq!(error.kind, EventKind::ControlCancellationRequested);
    }
}
