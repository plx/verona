//! Create, restore, and list the sessions in one project (spec 3.1, 3.7,
//! 3.8, and 16.3). Owned by #106.
//!
//! Open a [`ProjectStore`] with [`ModelIndexer`](crate::catalog::ModelIndexer)
//! in the project's data directory. Creation and resumption commit ordinary
//! model events, whose ids and times come from the store's id source and
//! clock ([`ProjectStore::with_ids`], [`ProjectStore::with_clock`]). Listing
//! reads only the project's rebuildable catalog.

use std::fs::{File, OpenOptions, TryLockError};

use verona_config::lock::FileLock;
use verona_model::apply::Payload;
use verona_model::control::ConfigApplied;
use verona_model::event::{EventPayload, RawEvent};
use verona_model::id::{EventId, Seq, SessionId};
use verona_model::refs::ActorRef;
use verona_model::session::{
    SealReason, SessionCreated, SessionProjectAssigned, SessionRenamed, SessionResumed,
    SessionSealed,
};
use verona_model::state::SessionState;

use crate::catalog::{CatalogError, SessionRecord};
use crate::journal::{Journal, JournalError};
use crate::layout::ProjectStore;
use crate::objects::{ObjectError, ObjectStore};
use crate::projections::{ProjectionError, Projector};

/// Recorded inputs for a new session (spec 3.1). The project id and
/// configuration values have already been resolved by the caller.
#[derive(Debug, Clone)]
pub struct SessionStart {
    /// The project and the evidence for that assignment.
    pub project: SessionProjectAssigned,
    /// Applied in this order, with one event per layer. Each values object
    /// must already be in the project's object store.
    pub config: Vec<ConfigApplied>,
    /// Optional harness-chosen title, recorded as a rename after the setup events.
    pub title: Option<String>,
}

/// A session lifecycle or writer-lease operation failed.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// No journaled events exist for this ID in the selected project.
    #[error("session {0} has no events in this project")]
    NotFound(SessionId),
    /// An existing session writer holds the project lease.
    #[error("session {0} already has an active writer")]
    ActiveWriter(SessionId),
    /// The session lease could not be opened or locked.
    #[error("session writer lease")]
    Lease(#[from] std::io::Error),
    /// A referenced configuration snapshot could not be read.
    #[error(transparent)]
    Object(#[from] ObjectError),
    /// Reading the journal or encoding an event failed.
    #[error(transparent)]
    Journal(#[from] JournalError),
    /// The atomic append, reducer, or projection update failed.
    #[error(transparent)]
    Projection(#[from] ProjectionError),
}

/// Exclusive writer lease on one session, taken by
/// [`ProjectStore::try_session_writer`]. Dropping it unlocks the lock file
/// and leaves the file in place, so every writer locks the same one.
#[derive(Debug)]
pub struct SessionLease(FileLock);

impl SessionLease {
    /// Duplicates the lock file's descriptor, as a fork does. Tests use it to
    /// model a child process without depending on its timing.
    ///
    /// # Errors
    ///
    /// Fails if the descriptor cannot be duplicated.
    #[doc(hidden)]
    pub fn duplicate_descriptor(&self) -> std::io::Result<File> {
        self.0.file().try_clone()
    }
}

/// Exclusive writer for a session ID, including while a host prepares its
/// workspace (#216). Drop the reservation to release the lease.
#[derive(Debug)]
pub struct SessionReservation<'a> {
    store: &'a ProjectStore,
    session: SessionId,
    _lease: SessionLease,
}

impl SessionReservation<'_> {
    /// Commit creation while retaining the writer lease for any cleanup.
    ///
    /// # Errors
    /// Fails on a nonempty journal, missing snapshot or failed append.
    pub fn create(&self, start: SessionStart) -> Result<SessionState, SessionError> {
        let payloads = [
            Payload::SessionCreated(SessionCreated {}),
            Payload::SessionProjectAssigned(start.project),
        ]
        .into_iter()
        .chain(start.config.into_iter().map(Payload::ConfigApplied))
        .chain(
            start
                .title
                .map(|title| Payload::SessionRenamed(SessionRenamed { title })),
        );
        self.store
            .commit_lifecycle(self.session, Seq::ZERO, &ActorRef::Harness, payloads)
    }
}

impl ProjectStore {
    /// Reserve one session's writer across host setup and journal operations.
    /// Existing sessions can be reserved too. Creation still requires an empty journal.
    ///
    /// # Errors
    /// Returns [`SessionError::ActiveWriter`] on contention or a filesystem error.
    pub fn reserve_session(
        &self,
        session: SessionId,
    ) -> Result<SessionReservation<'_>, SessionError> {
        Ok(SessionReservation {
            store: self,
            session,
            _lease: self.try_session_writer(session)?,
        })
    }

    /// Creates `session` with its identity, project, configuration layers
    /// and optional title, in one projected append. Callers allocate the ID
    /// before creation so they can identify an earlier successful commit.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError`] if another writer owns the ID, it already has events, a snapshot
    /// is missing, or the events cannot be committed.
    pub fn create_session(
        &self,
        session: SessionId,
        start: SessionStart,
    ) -> Result<SessionState, SessionError> {
        self.reserve_session(session)?.create(start)
    }

    /// Loads the exact state at the session's journal frontier. A cold
    /// projector reconstructs the full reducer state and catches up any
    /// lagging SQL projections. Loading alone records no use or ambient
    /// changes. Use [`Self::resume_session`] to record continued work.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] for an absent or empty journal,
    /// or an error if the journal cannot be projected.
    pub fn load_session(&self, session: SessionId) -> Result<SessionState, SessionError> {
        self.require_session(session)?;
        let projector = Projector::new();
        projector.catch_up(self, &session)?;
        projector
            .cached_state(&session)
            .ok_or(SessionError::NotFound(session))
    }

    /// Continues a restored session at `expected_head`. Atomically records
    /// `session.resumed` (including its time for retention) and one event
    /// per explicitly supplied configuration delta. With no deltas the
    /// configuration remains the one reconstructed from the journal.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::NotFound`] for an absent or empty journal.
    /// An active writer, stale head, sealed session, or missing snapshot rejects the
    /// whole batch. Reload before deciding which changes still apply.
    pub fn resume_session(
        &self,
        session: SessionId,
        expected_head: Seq,
        changes: impl IntoIterator<Item = ConfigApplied>,
    ) -> Result<SessionState, SessionError> {
        self.require_session(session)?;
        let _lease = self.reserve_session(session)?;
        let payloads = std::iter::once(Payload::SessionResumed(SessionResumed {}))
            .chain(changes.into_iter().map(Payload::ConfigApplied));
        self.commit_lifecycle(session, expected_head, &ActorRef::Harness, payloads)
    }

    /// Acquires the session's exclusive writer lease. Dropping the returned
    /// [`SessionLease`] releases it. Engine writers and offline management use
    /// the same lock even when they open the project from different processes.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::ActiveWriter`] on contention, or a filesystem error.
    pub fn try_session_writer(&self, id: SessionId) -> Result<SessionLease, SessionError> {
        let path = self.sessions_dir().join(format!("{id}.writer-lock"));
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        lock.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => SessionError::ActiveWriter(id),
            TryLockError::Error(e) => SessionError::Lease(e),
        })?;
        Ok(SessionLease(FileLock::new(lock)))
    }

    /// Records the user's chosen session title at the expected journal head.
    ///
    /// # Errors
    ///
    /// Fails if another writer owns the session, the head moved, the session
    /// is absent or sealed, or its event and projections cannot be committed.
    pub fn rename_session(
        &self,
        session: SessionId,
        expected_head: Seq,
        title: String,
    ) -> Result<SessionState, SessionError> {
        self.manage_session(
            session,
            expected_head,
            Payload::SessionRenamed(SessionRenamed { title }),
        )
    }

    /// Archives a session by sealing its existing journal. The session and
    /// its immutable objects remain available for inspection and export.
    ///
    /// # Errors
    ///
    /// Fails under the same conditions as [`Self::rename_session`].
    pub fn archive_session(
        &self,
        session: SessionId,
        expected_head: Seq,
    ) -> Result<SessionState, SessionError> {
        self.manage_session(
            session,
            expected_head,
            Payload::SessionSealed(SessionSealed {
                reason: SealReason::Archived,
                continued_as: None,
            }),
        )
    }

    fn manage_session(
        &self,
        session: SessionId,
        expected_head: Seq,
        payload: Payload,
    ) -> Result<SessionState, SessionError> {
        self.require_session(session)?;
        let _lease = self.reserve_session(session)?;
        self.commit_lifecycle(session, expected_head, &ActorRef::User, [payload])
    }

    /// Lists sessions with committed events in this project's catalog,
    /// ordered by ID. No session database is opened. After an interrupted
    /// catalog update, [`Self::sync_catalog`] brings the index up to date.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] if the catalog cannot be read or decoded.
    pub fn list_sessions(&self) -> Result<Vec<SessionRecord>, CatalogError> {
        let mut sessions = self.catalog().sessions()?;
        sessions.retain(|s| s.head != Seq::ZERO);
        Ok(sessions)
    }

    fn require_session(&self, session: SessionId) -> Result<(), SessionError> {
        let head = self.head(&session)?;
        if head == Seq::ZERO {
            return Err(SessionError::NotFound(session));
        }
        Ok(())
    }

    fn commit_lifecycle(
        &self,
        session: SessionId,
        expected_head: Seq,
        actor: &ActorRef,
        payloads: impl IntoIterator<Item = Payload>,
    ) -> Result<SessionState, SessionError> {
        let mut seq = expected_head;
        let mut events = Vec::new();
        for payload in payloads {
            if let Payload::ConfigApplied(config) = &payload {
                self.objects().meta(config.values_ref.as_digest())?;
            }
            seq = seq
                .next()
                .ok_or(JournalError::OutOfRange("sequence number"))?;
            events.push(RawEvent {
                id: EventId::from_uuid(self.ids().next_uuid()),
                session_id: session,
                seq,
                recorded_at: self.clock().now(),
                occurred_at: None,
                kind: payload.kind(),
                schema_version: payload.current_schema_version(),
                actor: actor.clone(),
                caused_by: Vec::new(),
                attribution: None,
                command_id: None,
                data: payload.encode().map_err(JournalError::Encode)?,
                unknown_fields: serde_json::Map::new(),
            });
        }
        let projector = Projector::new();
        projector.append_events(self, &session, expected_head, &events)?;
        projector
            .cached_state(&session)
            .ok_or(SessionError::NotFound(session))
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, sync::Arc};

    use serde_json::json;
    use verona_model::{
        apply::AnyEvent,
        control::ConfigLayer,
        event::EventKind,
        id::{IdGen, ObjectRef, SequentialIdGen, SystemIdGen},
        refs::Timestamp,
        session::ProjectBasis,
    };
    use verona_types::time::ManualClock;

    use super::*;
    use crate::{
        catalog::ModelIndexer,
        projections::{Projections, open_read_only},
        schema::StoreOptions,
    };
    use verona_types::MediaType;

    /// Project directories under one temporary directory, removed on drop.
    struct Projects(tempfile::TempDir);

    impl Projects {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        fn open(&self, name: &str) -> ProjectStore {
            ProjectStore::open(self.0.path().join(name), Arc::new(ModelIndexer)).unwrap()
        }
    }

    fn start() -> SessionStart {
        SessionStart {
            project: SessionProjectAssigned {
                project_id: "one".into(),
                basis: ProjectBasis::Declared,
                source: None,
                working_directory: serde_json::from_value(json!("/src/one")).unwrap(),
            },
            config: Vec::new(),
            title: Some("Build".into()),
        }
    }

    fn layer(store: &ProjectStore, layer: ConfigLayer, bytes: &[u8]) -> ConfigApplied {
        let stored = store.objects().put(&MediaType::JSON, bytes).unwrap();
        ConfigApplied {
            layer,
            values_ref: stored.meta.object_ref(),
            source: None,
        }
    }

    #[test]
    fn reservation_holds_through_creation_and_releases_with_a_duplicate_descriptor_open() {
        let dirs = Projects::new();
        let store = dirs.open("one");
        let other = dirs.open("one");
        let id = SystemIdGen.next_id();
        let writer = store.reserve_session(id).unwrap();
        let SessionReservation { _lease: lease, .. } = &writer;
        let inherited = lease.duplicate_descriptor().unwrap();
        assert!(matches!(
            other.reserve_session(id),
            Err(SessionError::ActiveWriter(_))
        ));
        let head = writer.create(start()).unwrap().applied_through_seq.unwrap();
        assert!(writer.create(start()).is_err());
        assert!(matches!(
            other.archive_session(id, head),
            Err(SessionError::ActiveWriter(_))
        ));
        drop(writer);
        other.archive_session(id, head).unwrap();
        drop(inherited);
    }

    #[test]
    fn cold_load_reproduces_state_and_resume_records_only_explicit_deltas() {
        let dirs = Projects::new();
        let id = SystemIdGen.next_id();
        let (before, head) = {
            let store = dirs.open("one");
            let config = vec![
                layer(&store, ConfigLayer::Default, b"{\"effort\":1}"),
                layer(&store, ConfigLayer::Project, b"{\"effort\":2}"),
            ];
            let before = store
                .create_session(
                    id,
                    SessionStart {
                        config: config.clone(),
                        ..start()
                    },
                )
                .unwrap();
            assert_eq!(
                before
                    .config
                    .applied()
                    .map(|a| &a.config)
                    .collect::<Vec<_>>(),
                config.iter().collect::<Vec<_>>()
            );
            let events = store.read_events(&id, Seq::ZERO).unwrap();
            assert_eq!(events[0].data, serde_json::json!({}));
            assert_eq!(
                events.iter().map(|e| &e.kind).collect::<Vec<_>>(),
                [
                    &EventKind::SessionCreated,
                    &EventKind::SessionProjectAssigned,
                    &EventKind::ConfigApplied,
                    &EventKind::ConfigApplied,
                    &EventKind::SessionRenamed
                ]
            );
            (before, events.last().unwrap().seq)
        };
        let store = dirs.open("one");
        assert_eq!(store.load_session(id).unwrap(), before);
        let changed = layer(&store, ConfigLayer::Project, b"{\"effort\":3}");
        let resumed = store.resume_session(id, head, [changed.clone()]).unwrap();
        let delta = store.read_events(&id, head).unwrap();
        assert_eq!(delta.len(), 2);
        assert_eq!(delta[0].kind, EventKind::SessionResumed);
        assert_eq!(delta[1].kind, EventKind::ConfigApplied);
        let mut expected = before;
        for event in delta {
            expected.apply(&AnyEvent::from_raw(event).unwrap()).unwrap();
        }
        assert_eq!(resumed, expected);
        assert_eq!(
            resumed.config.latest(ConfigLayer::Project).unwrap().config,
            changed
        );
        let conn = open_read_only(&store.session_path(&id), &StoreOptions::default()).unwrap();
        let projected = Projections::new(&conn).unwrap().head(&id).unwrap().unwrap();
        assert_eq!(
            Some(projected.applied_through_seq),
            resumed.applied_through_seq
        );
        assert_eq!(projected.last_recorded_at, resumed.last_recorded_at);
    }

    #[test]
    fn management_observes_the_writer_lease_expected_head_and_terminal_seal() {
        let dirs = Projects::new();
        let store = dirs.open("one");
        let second = dirs.open("one");
        let id = SystemIdGen.next_id();
        let initial = store
            .create_session(id, start())
            .unwrap()
            .applied_through_seq
            .unwrap();
        let lease = store.try_session_writer(id).unwrap();
        assert!(
            matches!(second.rename_session(id, initial, "Later".into()), Err(SessionError::ActiveWriter(s)) if s == id)
        );
        assert!(
            matches!(second.archive_session(id, initial), Err(SessionError::ActiveWriter(s)) if s == id)
        );
        drop(lease);
        let named = second
            .rename_session(id, initial, "Reviewed setup".into())
            .unwrap();
        assert_eq!(named.session.title.as_deref(), Some("Reviewed setup"));
        assert!(store.archive_session(id, initial).is_err());
        let archived = store
            .archive_session(id, named.applied_through_seq.unwrap())
            .unwrap();
        assert_eq!(
            archived.session.sealed.as_ref().unwrap().sealed.reason,
            SealReason::Archived
        );
        let end = archived.applied_through_seq.unwrap();
        assert!(second.rename_session(id, end, "Too late".into()).is_err());
        assert!(second.resume_session(id, end, []).is_err());
        let receipts = second.read_events(&id, initial).unwrap();
        assert_eq!(
            receipts.iter().map(|r| &r.kind).collect::<Vec<_>>(),
            [&EventKind::SessionRenamed, &EventKind::SessionSealed]
        );
        assert!(receipts.iter().all(|r| r.actor == ActorRef::User));
        assert_eq!(second.load_session(id).unwrap(), archived);
    }

    #[test]
    fn listing_uses_only_the_selected_catalog_and_ignores_empty_files() {
        let dirs = Projects::new();
        let id = SystemIdGen.next_id();
        let (created_at, last_used_at) = {
            let store = dirs.open("one");
            store.create_session(id, start()).unwrap();
            let events = store.read_events(&id, Seq::ZERO).unwrap();
            let empty = SystemIdGen.next_id();
            store.session(&empty).unwrap();
            store.sync_catalog().unwrap();
            (events[0].recorded_at, events.last().unwrap().recorded_at)
        };
        let other = dirs.open("two");
        let other_id = SystemIdGen.next_id();
        let mut other_start = start();
        other_start.project.project_id = "two".into();
        other.create_session(other_id, other_start).unwrap();
        assert_eq!(other.list_sessions().unwrap()[0].session_id, other_id);
        let store = dirs.open("one");
        // If listing scans a journal, it cannot produce this record.
        fs::rename(store.session_path(&id), dirs.0.path().join("offline.db")).unwrap();
        let listed = store.list_sessions().unwrap();
        assert_eq!(listed.len(), 1);
        let record = &listed[0];
        assert_eq!(record.session_id, id);
        assert_eq!(record.created_at, Some(created_at));
        assert_eq!(record.last_used_at, Some(last_used_at));
        assert_eq!(record.title.as_deref(), Some("Build"));
        assert_eq!(record.working_dir.as_deref(), Some("/src/one"));
    }

    #[test]
    fn a_relative_working_directory_is_listed_as_recorded_and_is_no_path() {
        let dirs = Projects::new();
        let store = dirs.open("one");
        let id = SystemIdGen.next_id();
        let mut relative = start();
        relative.project.working_directory = serde_json::from_value(json!("src/one")).unwrap();
        let state = store.create_session(id, relative).unwrap();
        assert_eq!(state.session.working_directory(), None);

        store.sync_catalog().unwrap();
        let listed = store.list_sessions().unwrap();
        assert_eq!(listed[0].working_dir.as_deref(), Some("src/one"));
        let conn = open_read_only(&store.session_path(&id), &StoreOptions::default()).unwrap();
        let head = Projections::new(&conn).unwrap().head(&id).unwrap().unwrap();
        assert_eq!(head.working_directory.as_deref(), Some("src/one"));
    }

    #[test]
    fn lifecycle_events_take_their_ids_and_times_from_the_store() {
        let dirs = Projects::new();
        let clock = Arc::new(ManualClock::new(Timestamp::from_millis(1_000)));
        let store = dirs
            .open("one")
            .with_ids(Arc::new(SequentialIdGen::new()))
            .with_clock(Arc::<ManualClock>::clone(&clock));
        let id = SystemIdGen.next_id();
        let created = store.create_session(id, start()).unwrap();
        clock.set(Timestamp::from_millis(5_000));
        let resumed = store
            .resume_session(id, created.applied_through_seq.unwrap(), [])
            .unwrap();

        let expected = SequentialIdGen::new();
        let expected_id = || -> EventId { expected.next_id() };
        let events = store.read_events(&id, Seq::ZERO).unwrap();
        assert_eq!(
            events
                .iter()
                .map(|e| (&e.kind, e.id, e.recorded_at))
                .collect::<Vec<_>>(),
            [
                (
                    &EventKind::SessionCreated,
                    expected_id(),
                    Timestamp::from_millis(1_000)
                ),
                (
                    &EventKind::SessionProjectAssigned,
                    expected_id(),
                    Timestamp::from_millis(1_000)
                ),
                (
                    &EventKind::SessionRenamed,
                    expected_id(),
                    Timestamp::from_millis(1_000)
                ),
                (
                    &EventKind::SessionResumed,
                    expected_id(),
                    Timestamp::from_millis(5_000)
                ),
            ]
        );
        assert_eq!(
            resumed.last_recorded_at,
            Some(Timestamp::from_millis(5_000))
        );
        let listed = store.list_sessions().unwrap();
        assert_eq!(listed[0].created_at, Some(Timestamp::from_millis(1_000)));
        assert_eq!(listed[0].last_used_at, Some(Timestamp::from_millis(5_000)));
    }

    #[test]
    fn failed_lifecycle_commands_leave_no_events() {
        let dirs = Projects::new();
        let store = dirs.open("one");
        let id = SystemIdGen.next_id();
        assert!(matches!(
            store.load_session(id),
            Err(SessionError::NotFound(_))
        ));
        assert!(matches!(
            store.resume_session(id, Seq::ZERO, []),
            Err(SessionError::NotFound(_))
        ));
        assert!(!store.session_path(&id).exists());
        let missing = ConfigApplied {
            layer: ConfigLayer::Project,
            values_ref: ObjectRef::of(b"not stored"),
            source: None,
        };
        assert!(matches!(
            store.create_session(
                id,
                SessionStart {
                    config: vec![missing.clone()],
                    ..start()
                }
            ),
            Err(SessionError::Object(ObjectError::NotFound(_)))
        ));
        assert_eq!(store.head(&id).unwrap(), Seq::ZERO);
        let state = store.create_session(id, start()).unwrap();
        let head = state.applied_through_seq.unwrap();
        assert!(matches!(
            store.create_session(id, start()),
            Err(SessionError::Projection(ProjectionError::Journal(
                JournalError::HeadMismatch { .. }
            )))
        ));
        assert!(store.resume_session(id, Seq::new(1), []).is_err());
        assert!(store.resume_session(id, head, [missing]).is_err());
        assert_eq!(store.load_session(id).unwrap(), state);

        let sealed = store
            .commit_lifecycle(
                id,
                head,
                &ActorRef::Harness,
                [Payload::SessionSealed(SessionSealed {
                    reason: SealReason::Ended,
                    continued_as: None,
                })],
            )
            .unwrap();
        assert!(matches!(
            store.resume_session(id, sealed.applied_through_seq.unwrap(), []),
            Err(SessionError::Projection(ProjectionError::Refused { .. }))
        ));
        assert_eq!(store.load_session(id).unwrap(), sealed);
    }
}
