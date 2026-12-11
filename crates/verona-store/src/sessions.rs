//! Create, restore, and list the sessions in one project (spec 3.1, 3.7,
//! 3.8, and 16.3). Owned by #106.
//!
//! Open a [`ProjectStore`] with [`ModelIndexer`](crate::catalog::ModelIndexer)
//! in the project's data directory. Creation and resumption commit ordinary
//! model events. Listing reads only the project's rebuildable catalog.

use verona_model::apply::{Payload, SCHEMA_VERSION};
use verona_model::control::ConfigApplied;
use verona_model::event::{EventPayload, RawEvent};
use verona_model::id::{IdGen, Seq, SessionId, SystemIdGen};
use verona_model::refs::{ActorRef, Timestamp};
use verona_model::session::{
    SessionCreated, SessionProjectAssigned, SessionRenamed, SessionResumed,
};
use verona_model::state::SessionState;

use crate::catalog::{CatalogError, SessionRecord};
use crate::journal::{Journal, JournalError, UnixMillis};
use crate::layout::ProjectStore;
use crate::objects::{Digest, ObjectError, ObjectStore};
use crate::projections::{ProjectionError, Projector};

/// Recorded inputs for a new session (spec 3.1). The project key and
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

/// A session could not be created, reconstructed, or resumed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SessionError {
    /// No journaled events exist for this ID in the selected project.
    #[error("session {0} has no events in this project")]
    NotFound(SessionId),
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

impl ProjectStore {
    /// Creates `session` with its identity, project, configuration layers
    /// and optional title, in one projected append. Callers allocate the ID
    /// before creation so they can identify an earlier successful commit.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError`] if the ID already has events, a snapshot
    /// is missing, or the events cannot be committed.
    pub fn create_session(
        &self,
        session: SessionId,
        start: SessionStart,
    ) -> Result<SessionState, SessionError> {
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
        self.commit_lifecycle(session, Seq::ZERO, payloads)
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
    /// A stale head, a sealed session, or a missing snapshot rejects the
    /// whole batch. Reload before deciding which changes still apply.
    pub fn resume_session(
        &self,
        session: SessionId,
        expected_head: Seq,
        changes: impl IntoIterator<Item = ConfigApplied>,
    ) -> Result<SessionState, SessionError> {
        self.require_session(session)?;
        let payloads = std::iter::once(Payload::SessionResumed(SessionResumed {}))
            .chain(changes.into_iter().map(Payload::ConfigApplied));
        self.commit_lifecycle(session, expected_head, payloads)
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
        let head = self.head(&session.to_string())?;
        if head == Seq::ZERO {
            return Err(SessionError::NotFound(session));
        }
        Ok(())
    }

    fn commit_lifecycle(
        &self,
        session: SessionId,
        expected_head: Seq,
        payloads: impl IntoIterator<Item = Payload>,
    ) -> Result<SessionState, SessionError> {
        let mut seq = expected_head;
        let mut events = Vec::new();
        for payload in payloads {
            if let Payload::ConfigApplied(config) = &payload {
                self.objects()
                    .meta(&Digest::from_bytes(*config.values_ref.digest()))?;
            }
            seq = seq
                .next()
                .ok_or(JournalError::OutOfRange("sequence number"))?;
            events.push(RawEvent {
                id: SystemIdGen.next_id(),
                session_id: session,
                seq,
                recorded_at: Timestamp::from_millis(UnixMillis::now().0),
                occurred_at: None,
                kind: payload.kind(),
                schema_version: SCHEMA_VERSION,
                actor: ActorRef::Harness,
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
    use std::{fs, path::PathBuf, sync::Arc};

    use verona_model::{
        apply::AnyEvent,
        control::ConfigLayer,
        event::EventKind,
        id::ObjectRef,
        session::{ProjectBasis, SealReason, SessionSealed},
    };

    use super::*;
    use crate::{
        catalog::ModelIndexer,
        objects::MediaType,
        projections::{Projections, open_read_only},
        schema::StoreOptions,
    };

    struct Projects(PathBuf);

    impl Projects {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!(
                "verona-sessions-{}",
                SystemIdGen.next_id::<SessionId>()
            )))
        }

        fn open(&self, name: &str) -> ProjectStore {
            ProjectStore::open(self.0.join(name), Arc::new(ModelIndexer)).unwrap()
        }
    }

    impl Drop for Projects {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn start() -> SessionStart {
        SessionStart {
            project: SessionProjectAssigned {
                project_id: "one".into(),
                basis: ProjectBasis::Declared,
                source: None,
                working_directory: Some("/src/one".into()),
            },
            config: Vec::new(),
            title: Some("Build".into()),
        }
    }

    fn layer(store: &ProjectStore, layer: ConfigLayer, bytes: &[u8]) -> ConfigApplied {
        let stored = store.objects().put(&MediaType::JSON, bytes).unwrap();
        ConfigApplied {
            layer,
            values_ref: ObjectRef::from_digest(*stored.meta.digest.as_bytes()),
            source: None,
        }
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
        fs::rename(store.session_path(&id), dirs.0.join("offline.db")).unwrap();
        let listed = store.list_sessions().unwrap();
        assert_eq!(listed.len(), 1);
        let record = &listed[0];
        assert_eq!(record.session_id, id);
        assert_eq!(record.created_at, Some(UnixMillis(created_at.as_millis())));
        assert_eq!(
            record.last_used_at,
            Some(UnixMillis(last_used_at.as_millis()))
        );
        assert_eq!(record.title.as_deref(), Some("Build"));
        assert_eq!(record.working_dir.as_deref(), Some("/src/one"));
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
        assert_eq!(store.head(&id.to_string()).unwrap(), Seq::ZERO);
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
