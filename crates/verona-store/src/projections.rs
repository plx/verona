//! Projections updated in the same transaction as their event (spec 3.7,
//! 12, 16.1).
//!
//! Owned by #101: Projections updated in the same transaction as their event.
//!
//! A session's projections live in its own database, beside its journal
//! (spec 3.7). They are tables derived from the journal by the reducer in
//! `verona-model` ([`SessionState`]), so they are never a second authority:
//!
//! | Table | One row per | Indexed for |
//! | --- | --- | --- |
//! | `projection_sessions` | session | its head: frontier, revision, epoch, status |
//! | `projection_revisions` | committed context revision | its predecessor |
//! | `projection_scopes` | scope | the scope it revises |
//! | `projection_attempts` | attempt, with its closure | its scope and parent attempt |
//! | `projection_operations` | operation | its anchor, and whether it is outstanding (spec 12.2) |
//! | `projection_invocations` | model invocation | its dispatch status |
//!
//! Each row keeps the model's record as JSON beside the indexed columns, so
//! a read returns exactly what the reducer derived.
//!
//! # Writing
//!
//! [`Projector`] appends through a [`Journal`] and updates the projections
//! inside the append's transaction ([`Journal::append_with`]), so a reader
//! never sees an event without its projections or the reverse (spec 16.1).
//! It decodes each stored event through the model's payload enum, keeping
//! events of unknown kinds or newer schema versions raw, and applies the
//! reducer. If the reducer refuses an event, the append rolls back: the
//! journal does not accept an event its projections cannot reflect.
//!
//! The projector keeps each session's [`SessionState`] in memory and writes
//! only the rows an append changed. A projector that starts cold, or finds
//! that another writer appended without it, catches up from the journal in
//! the same transaction. [`Projector::rebuild`] replays the whole journal and
//! rewrites every row, and reaches the same rows as the incremental path.
//!
//! The projection tables carry a version, [`PROJECTION_VERSION`]. A database
//! whose tables have another version has them dropped and rebuilt from the
//! journal by the next projected append, rather than migrated: they are
//! derived data.
//!
//! # Reading
//!
//! [`Projections`] reads the tables over any connection to the session
//! database, including a read-only one from [`open_read_only`]. A read runs
//! `SELECT` statements and decodes the stored records. It never applies the
//! reducer, reads the journal's payloads, calls a model, or runs a tool
//! (spec 3.5, 16.2).

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use rusqlite::{Connection, OptionalExtension, Row, ToSql};
use serde::Serialize;
use serde::de::DeserializeOwned;
use verona_model::apply::{AnyEvent, ApplyError, Payload};
use verona_model::event::{JournalEvent, RawEvent, StoredFormError};
use verona_model::id::{
    AttemptId, EpochId, InvocationId, OperationId, ProjectId, RevisionId, ScopeId, SessionId,
};
use verona_model::invocation::InvocationRecord;
use verona_model::operation::{OperationAnchor, OperationRecord};
use verona_model::refs::Timestamp;
use verona_model::revision::ContextRevision;
use verona_model::scope::{AttemptClosure, Scope, ScopeAttempt};
use verona_model::session::RecordedWorkingDirectory;
use verona_model::state::{SessionState, SessionStatus};
use verona_types::error::ForeignError;

use crate::journal::{
    Appended, Journal, JournalError, NegativeSeq, NewEvent, Seq, SqlText, StoredEvent,
    UnstorableSeq, encode_batch, map_event_rows, seq_from_sql, seq_to_sql,
};
use crate::schema::StoreOptions;

/// The version of the projection tables and of what the reducer writes into
/// them. Raise it when either changes: databases projected under another
/// version are rebuilt from their journals (spec 16.1).
pub const PROJECTION_VERSION: u32 = 3;

/// How many times [`Projector::rebuild`] and [`Projector::catch_up`] retry
/// when another writer moves the head between reading it and locking it.
const HEAD_RETRIES: usize = 8;

/// The projection tables, created together and dropped together.
const SCHEMA: &str = "
CREATE TABLE projection_sessions (
    session_id          TEXT    PRIMARY KEY,
    applied_through_seq INTEGER NOT NULL CHECK (applied_through_seq >= 0),
    last_recorded_at    INTEGER,
    head_revision_id    TEXT,
    epoch_id            TEXT,
    status              TEXT,
    title               TEXT,
    project_id          TEXT,
    working_directory   TEXT
) STRICT;

CREATE TABLE projection_revisions (
    session_id    TEXT NOT NULL,
    revision_id   TEXT NOT NULL,
    epoch_id      TEXT NOT NULL,
    head_entry_id TEXT,
    previous_head TEXT,
    basis         TEXT,
    defined_by    TEXT NOT NULL,
    record        TEXT NOT NULL,
    PRIMARY KEY (session_id, revision_id)
) STRICT;
CREATE INDEX projection_revisions_previous
    ON projection_revisions (session_id, previous_head);

CREATE TABLE projection_scopes (
    session_id TEXT NOT NULL,
    scope_id   TEXT NOT NULL,
    revises    TEXT,
    defined_by TEXT NOT NULL,
    record     TEXT NOT NULL,
    PRIMARY KEY (session_id, scope_id)
) STRICT;
CREATE INDEX projection_scopes_revises ON projection_scopes (session_id, revises);

CREATE TABLE projection_attempts (
    session_id          TEXT NOT NULL,
    attempt_id          TEXT NOT NULL,
    scope_id            TEXT NOT NULL,
    parent_attempt_id   TEXT,
    started_revision_id TEXT NOT NULL,
    defined_by          TEXT NOT NULL,
    closure_disposition TEXT,
    closed_by           TEXT,
    record              TEXT NOT NULL,
    closure             TEXT,
    PRIMARY KEY (session_id, attempt_id)
) STRICT;
CREATE INDEX projection_attempts_scope ON projection_attempts (session_id, scope_id);
CREATE INDEX projection_attempts_parent ON projection_attempts (session_id, parent_attempt_id);

CREATE TABLE projection_operations (
    session_id           TEXT    NOT NULL,
    operation_id         TEXT    NOT NULL,
    anchor               TEXT    NOT NULL,
    state                TEXT    NOT NULL,
    outstanding          INTEGER NOT NULL CHECK (outstanding IN (0, 1)),
    origin_attempt_id    TEXT,
    origin_invocation_id TEXT,
    record               TEXT    NOT NULL,
    PRIMARY KEY (session_id, operation_id)
) STRICT;
CREATE INDEX projection_operations_anchor
    ON projection_operations (session_id, anchor, outstanding);

CREATE TABLE projection_invocations (
    session_id          TEXT    NOT NULL,
    invocation_id       TEXT    NOT NULL,
    context_revision_id TEXT    NOT NULL,
    epoch_id            TEXT    NOT NULL,
    status              TEXT    NOT NULL,
    accepted            INTEGER NOT NULL CHECK (accepted IN (0, 1)),
    record              TEXT    NOT NULL,
    PRIMARY KEY (session_id, invocation_id)
) STRICT;
CREATE INDEX projection_invocations_status ON projection_invocations (session_id, status);
";

/// One projection table: its name and the column that keys a row within a
/// session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Table {
    Sessions,
    Revisions,
    Scopes,
    Attempts,
    Operations,
    Invocations,
}

impl Table {
    const ALL: [Self; 6] = [
        Self::Sessions,
        Self::Revisions,
        Self::Scopes,
        Self::Attempts,
        Self::Operations,
        Self::Invocations,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Sessions => "projection_sessions",
            Self::Revisions => "projection_revisions",
            Self::Scopes => "projection_scopes",
            Self::Attempts => "projection_attempts",
            Self::Operations => "projection_operations",
            Self::Invocations => "projection_invocations",
        }
    }

    const fn key(self) -> &'static str {
        match self {
            Self::Sessions => "session_id",
            Self::Revisions => "revision_id",
            Self::Scopes => "scope_id",
            Self::Attempts => "attempt_id",
            Self::Operations => "operation_id",
            Self::Invocations => "invocation_id",
        }
    }
}

/// An error while projecting or reading projections.
#[derive(Debug, thiserror::Error)]
pub enum ProjectionError {
    /// The journal failed, or refused the append.
    #[error(transparent)]
    Journal(#[from] JournalError),

    /// A stored event does not read as a model event: the row is corrupt, or
    /// its payload is not valid for its kind (spec 3.2).
    #[error("session {session}, event {seq}")]
    Event {
        /// The session.
        session: SessionId,
        /// The event's sequence number.
        seq: Seq,
        /// What is wrong with it.
        #[source]
        source: StoredFormError,
    },

    /// A referenced object could not be verified while indexing archive text.
    #[error(transparent)]
    ArchiveObject(#[from] crate::objects::ObjectError),

    /// The reducer refused an event, so it cannot be projected. When this
    /// comes from an append, nothing was appended.
    #[error("session {session}: the reducer refused event {seq}")]
    Refused {
        /// The session.
        session: SessionId,
        /// The refused event's sequence number.
        seq: Seq,
        /// Why the reducer refused it.
        #[source]
        source: ApplyError,
    },

    /// The database has no projection tables, or tables of another
    /// [`PROJECTION_VERSION`]. A projected append or [`Projector::rebuild`]
    /// creates them.
    #[error("projection tables are at version {found:?}, not {expected}")]
    Version {
        /// The version found, if the tables exist.
        found: Option<i64>,
        /// The version this build reads.
        expected: u32,
    },

    /// A projection row does not hold what its table should. Rebuild the
    /// session's projections from its journal.
    #[error("{table} row {key}: {detail}")]
    Corrupt {
        /// The table.
        table: &'static str,
        /// The row's key within its session.
        key: String,
        /// What is wrong.
        detail: String,
    },

    /// A record could not be encoded for its row.
    #[error("a projection record could not be encoded")]
    Encode(#[source] serde_json::Error),

    /// A sequence number or time does not fit SQLite's integers.
    #[error("{0} is out of range")]
    OutOfRange(&'static str),

    /// SQLite reported an error.
    #[error("SQLite error in the projections")]
    Sqlite(#[source] ForeignError<rusqlite::Error>),
}

impl From<rusqlite::Error> for ProjectionError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error.into())
    }
}

impl ProjectionError {
    /// Recovers a projection error passed through [`JournalError::Within`].
    fn from_journal(err: JournalError) -> Self {
        match err {
            JournalError::Within(inner) => match inner.downcast::<Self>() {
                Ok(projection) => *projection,
                Err(other) => Self::Journal(JournalError::Within(other)),
            },
            other => Self::Journal(other),
        }
    }
}

/// Appends events and keeps their session's projections in step, in the
/// same transaction (spec 16.1).
///
/// Use one projector per journal or [`ProjectStore`](crate::layout::ProjectStore).
/// It caches each session's [`SessionState`], which it checks against the
/// journal's head on every append, so other writers on the same database
/// are caught up with rather than missed.
#[derive(Default)]
pub struct Projector {
    states: Mutex<HashMap<SessionId, SessionState>>,
}

impl fmt::Debug for Projector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Projector").finish_non_exhaustive()
    }
}

impl Projector {
    /// A projector with nothing cached.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn states(&self) -> MutexGuard<'_, HashMap<SessionId, SessionState>> {
        // A panic while the lock was held cannot leave a half-updated state:
        // the cache is only written after a commit.
        self.states.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The session state the projector last committed, if it has one cached.
    /// It reflects the journal through
    /// [`SessionState::applied_through_seq`], which may be behind the
    /// journal if another writer appended since.
    #[must_use]
    pub fn cached_state(&self, session: &SessionId) -> Option<SessionState> {
        self.states().get(session).cloned()
    }

    /// Appends model events in their stored form (spec 3.2), as
    /// [`Journal::append_events`] does, and updates the session's
    /// projections in the same transaction.
    ///
    /// # Errors
    ///
    /// As for [`Projector::append`], and [`JournalError::Misstamped`] or
    /// [`JournalError::Encode`] if an event names another session or
    /// sequence number or does not encode. In every case nothing is
    /// appended.
    pub fn append_events(
        &self,
        journal: &dyn Journal,
        session: &SessionId,
        expected_head: Seq,
        events: &[RawEvent],
    ) -> Result<Appended, ProjectionError> {
        let rows = encode_batch(session, expected_head, events)?;
        self.append(journal, session, expected_head, &rows)
    }

    /// Appends encoded events if the session's head is still
    /// `expected_head`, and updates its projections in the same
    /// transaction. An empty append brings the projections up to the
    /// journal's head.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError::Journal`] if the journal refuses the
    /// append (for example [`JournalError::HeadMismatch`]),
    /// [`ProjectionError::Event`] if an event does not decode, and
    /// [`ProjectionError::Refused`] if the reducer refuses one. In every case
    /// nothing is appended and no projection changes.
    pub fn append(
        &self,
        journal: &dyn Journal,
        session: &SessionId,
        expected_head: Seq,
        events: &[NewEvent],
    ) -> Result<Appended, ProjectionError> {
        self.run(journal, session, expected_head, events, false)
    }

    /// Brings the session's projections up to its journal's head, replaying
    /// whatever they lack, and returns that head. Appends nothing.
    ///
    /// # Errors
    ///
    /// As for [`Projector::append`].
    pub fn catch_up(
        &self,
        journal: &dyn Journal,
        session: &SessionId,
    ) -> Result<Seq, ProjectionError> {
        self.at_head(journal, session, false)
    }

    /// Replays the session's whole journal and rewrites every one of its
    /// projection rows, in one transaction. If anything fails, the old rows
    /// stay. Returns the head the projections now reflect.
    ///
    /// # Errors
    ///
    /// As for [`Projector::append`].
    pub fn rebuild(
        &self,
        journal: &dyn Journal,
        session: &SessionId,
    ) -> Result<Seq, ProjectionError> {
        self.states().remove(session);
        self.at_head(journal, session, true)
    }

    /// Runs an empty append at the journal's current head, retrying if
    /// another writer moves it in between.
    fn at_head(
        &self,
        journal: &dyn Journal,
        session: &SessionId,
        rewrite: bool,
    ) -> Result<Seq, ProjectionError> {
        let mut attempts = 0;
        loop {
            let head = journal.head(session)?;
            match self.run(journal, session, head, &[], rewrite) {
                Ok(appended) => return Ok(appended.head),
                Err(ProjectionError::Journal(JournalError::HeadMismatch { .. }))
                    if attempts < HEAD_RETRIES =>
                {
                    attempts += 1;
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn run(
        &self,
        journal: &dyn Journal,
        session: &SessionId,
        expected_head: Seq,
        events: &[NewEvent],
        rewrite: bool,
    ) -> Result<Appended, ProjectionError> {
        // Holding the cache lock across the append keeps two appends through
        // this projector from racing on one session's cached state.
        let mut states = self.states();
        let cached = states.get(session);
        let mut committed: Option<SessionState> = None;
        let result = journal.append_with(session, expected_head, events, &mut |tx, stored| {
            let state = project(
                tx,
                session,
                expected_head,
                cached,
                stored,
                rewrite,
                journal.archive_objects(),
            )
            .map_err(|err| JournalError::Within(Box::new(err)))?;
            committed = Some(state);
            Ok(())
        });
        let appended = result.map_err(ProjectionError::from_journal)?;
        if let Some(state) = committed {
            states.insert(*session, state);
        }
        Ok(appended)
    }
}

/// Opens a session database for reading projections only.
///
/// The connection is read-only and `query_only`, so nothing read through it
/// can write.
///
/// # Errors
///
/// Returns [`ProjectionError::Sqlite`] if the database cannot be opened.
pub fn open_read_only(path: &Path, options: &StoreOptions) -> Result<Connection, ProjectionError> {
    Ok(crate::schema::open_read_only(path, options)?)
}

/// As [`open_read_only`], for a session database that a scan of the project
/// found, or for the project's catalog. Returns `None` if no session was ever
/// created in it, or nothing was ever indexed in the catalog, for example
/// because the process that was creating the database was killed (see
/// [`crate::schema`]).
///
/// # Errors
///
/// Returns [`ProjectionError::Sqlite`] if the database cannot be opened or
/// its schema version cannot be read.
pub fn open_if_created(
    path: &Path,
    options: &StoreOptions,
) -> Result<Option<Connection>, ProjectionError> {
    Ok(crate::schema::open_if_created(path, options)?)
}

/// The version of the projection tables in `conn`'s database, or `None` if
/// it has none.
///
/// # Errors
///
/// Returns [`ProjectionError::Sqlite`] if the database cannot be read.
pub fn projection_version(conn: &Connection) -> Result<Option<i64>, ProjectionError> {
    let exists: bool = conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master
                            WHERE type = 'table' AND name = 'projection_meta')",
        )?
        .query_row([], |row| row.get(0))?;
    if !exists {
        return Ok(None);
    }
    Ok(conn
        .prepare_cached("SELECT value FROM projection_meta WHERE key = 'version'")?
        .query_row([], |row| row.get(0))
        .optional()?)
}

/// Creates the projection tables, or recreates them empty if they are of
/// another version.
fn ensure_schema(conn: &Connection) -> Result<(), ProjectionError> {
    if projection_version(conn)? == Some(i64::from(PROJECTION_VERSION)) {
        return Ok(());
    }
    for table in Table::ALL {
        conn.execute_batch(&format!("DROP TABLE IF EXISTS {}", table.name()))?;
    }
    conn.execute_batch(SCHEMA)?;
    crate::search::index::reset_schema(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS projection_meta (
             key   TEXT    PRIMARY KEY,
             value INTEGER NOT NULL
         ) STRICT",
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO projection_meta (key, value) VALUES ('version', ?1)",
        [PROJECTION_VERSION],
    )?;
    Ok(())
}

/// The sequence number a state has applied through, or [`Seq::ZERO`].
fn through(state: &SessionState) -> Seq {
    state.applied_through_seq.unwrap_or(Seq::ZERO)
}

/// Updates one session's projections inside an append's transaction and
/// returns the state after the append.
///
/// `previous_head` is the head the append checked. `cached` is the state the
/// projector last committed, if any. Unless `rewrite` is set and the
/// projections and the cached state are both at `previous_head`, only the
/// rows the new events change are written. Otherwise the state is caught up
/// from the journal and every row is rewritten.
fn project(
    tx: &Connection,
    session: &SessionId,
    previous_head: Seq,
    cached: Option<&SessionState>,
    stored: &[StoredEvent],
    rewrite: bool,
    objects: Option<&dyn crate::objects::ObjectStore>,
) -> Result<SessionState, ProjectionError> {
    ensure_schema(tx)?;
    let projected = frontier(tx, session)?;

    let base: Cow<'_, SessionState> = match cached {
        Some(state) if !rewrite && through(state) == previous_head => Cow::Borrowed(state),
        Some(state) if !rewrite && through(state) < previous_head => {
            let mut state = state.clone();
            let missing = read_events(tx, session, through(&state), Some(previous_head))?;
            apply_events(&mut state, session, &missing)?;
            Cow::Owned(state)
        }
        _ => {
            let mut state = SessionState::default();
            let all = read_events(tx, session, Seq::ZERO, Some(previous_head))?;
            apply_events(&mut state, session, &all)?;
            Cow::Owned(state)
        }
    };

    let mut next = base.as_ref().clone();
    let new_events = stored.iter().map(decode).collect::<Result<Vec<_>, _>>()?;
    apply_events(&mut next, session, &new_events)?;

    if rewrite || projected != previous_head {
        clear(tx, session)?;
        write_changes(tx, session, &SessionState::default(), &next)?;
    } else {
        write_changes(tx, session, &base, &next)?;
    }
    if let Some(objects) = objects {
        crate::search::index::update(
            tx,
            objects,
            *session,
            previous_head,
            &new_events,
            rewrite,
            &next.inbox,
        )?;
    }
    Ok(next)
}

/// The head a session's projections reflect: [`Seq::ZERO`] if it has none.
fn frontier(conn: &Connection, session: &SessionId) -> Result<Seq, ProjectionError> {
    let seq: Option<i64> = conn
        .prepare_cached(
            "SELECT applied_through_seq FROM projection_sessions WHERE session_id = ?1",
        )?
        .query_row([SqlText(session)], |row| row.get(0))
        .optional()?;
    seq.map_or(Ok(Seq::ZERO), |seq| {
        Ok(seq_from_sql(seq, "projected sequence number")?)
    })
}

/// Reads all committed events in sequence order from an existing connection.
/// A single SQLite query observes a consistent journal snapshot, including
/// events written by clients that did not update the SQL projections.
///
/// # Errors
///
/// Returns [`ProjectionError`] when the journal cannot be read or decoded.
pub fn session_events(
    conn: &Connection,
    session: &SessionId,
) -> Result<Vec<AnyEvent>, ProjectionError> {
    read_events(conn, session, Seq::ZERO, None)
}

/// Reads only the first journal envelope. Clients can identify the command
/// that created a session without loading its later conversation history.
///
/// # Errors
///
/// Returns [`ProjectionError`] when the envelope cannot be read or decoded.
pub fn session_creation(
    conn: &Connection,
    session: &SessionId,
) -> Result<Option<AnyEvent>, ProjectionError> {
    Ok(read_events(conn, session, Seq::ZERO, Some(Seq::new(1)))?.pop())
}

/// Reads and decodes a session's events in `(after, through]`, or after
/// `after` when `through` is `None`, from the journal table in the same
/// database.
pub(crate) fn read_events(
    conn: &Connection,
    session: &SessionId,
    after: Seq,
    through: Option<Seq>,
) -> Result<Vec<AnyEvent>, ProjectionError> {
    map_event_rows(
        conn,
        session,
        after,
        through,
        ProjectionError::OutOfRange,
        |row| decode(&row),
    )
}

/// Decodes a stored event through the model's payload enum. Unknown kinds
/// and newer schema versions stay raw.
fn decode(row: &StoredEvent) -> Result<AnyEvent, ProjectionError> {
    let event = |source| ProjectionError::Event {
        session: row.session,
        seq: row.seq,
        source,
    };
    let columns = row.columns().map_err(event)?;
    JournalEvent::<Payload>::from_stored(&columns, &row.payload).map_err(event)
}

fn apply_events(
    state: &mut SessionState,
    session: &SessionId,
    events: &[AnyEvent],
) -> Result<(), ProjectionError> {
    for event in events {
        state
            .apply(event)
            .map_err(|source| ProjectionError::Refused {
                session: *session,
                seq: match event {
                    JournalEvent::Known(event) => event.seq,
                    JournalEvent::Raw(raw) => raw.seq,
                },
                source,
            })?;
    }
    Ok(())
}

/// Deletes every projection row of one session.
fn clear(conn: &Connection, session: &SessionId) -> Result<(), ProjectionError> {
    for table in Table::ALL {
        conn.prepare_cached(&format!(
            "DELETE FROM {} WHERE session_id = ?1",
            table.name()
        ))?
        .execute([SqlText(session)])?;
    }
    Ok(())
}

/// Writes the rows that differ between `old` and `new`, given that the
/// tables hold `old`'s rows.
fn write_changes(
    conn: &Connection,
    session: &SessionId,
    old: &SessionState,
    new: &SessionState,
) -> Result<(), ProjectionError> {
    if new.session_id.is_some() {
        upsert_session(conn, session, new)?;
    } else if old.session_id.is_some() {
        delete(conn, session, Table::Sessions, session)?;
    }
    sync(
        conn,
        session,
        Table::Revisions,
        old.context.revisions().map(|r| (r.id, r)),
        new.context.revisions().map(|r| (r.id, r)),
        upsert_revision,
    )?;
    sync(
        conn,
        session,
        Table::Scopes,
        old.scopes.scopes().map(|s| (s.id(), s)),
        new.scopes.scopes().map(|s| (s.id(), s)),
        upsert_scope,
    )?;
    sync(
        conn,
        session,
        Table::Attempts,
        attempts(old),
        attempts(new),
        upsert_attempt,
    )?;
    sync(
        conn,
        session,
        Table::Operations,
        old.operations.records().map(|r| (r.id, r)),
        new.operations.records().map(|r| (r.id, r)),
        upsert_operation,
    )?;
    sync(
        conn,
        session,
        Table::Invocations,
        old.invocations.records().map(|r| (r.invocation_id(), r)),
        new.invocations.records().map(|r| (r.invocation_id(), r)),
        upsert_invocation,
    )?;
    Ok(())
}

/// Each attempt with its closure, keyed by id.
fn attempts(
    state: &SessionState,
) -> impl Iterator<Item = (AttemptId, (&ScopeAttempt, Option<&AttemptClosure>))> {
    state
        .attempts
        .attempts()
        .map(|a| (a.id, (a, state.context.closure(a.id))))
}

/// Upserts each row of `new` that is not equal in `old`, and deletes each
/// row of `old` that `new` lacks.
fn sync<K, V>(
    conn: &Connection,
    session: &SessionId,
    table: Table,
    old: impl IntoIterator<Item = (K, V)>,
    new: impl IntoIterator<Item = (K, V)>,
    upsert: fn(&Connection, &SessionId, V) -> Result<(), ProjectionError>,
) -> Result<(), ProjectionError>
where
    K: Ord + fmt::Display,
    V: PartialEq,
{
    let mut old: BTreeMap<K, V> = old.into_iter().collect();
    for (key, value) in new {
        if old.remove(&key).as_ref() != Some(&value) {
            upsert(conn, session, value)?;
        }
    }
    for key in old.into_keys() {
        delete(conn, session, table, key)?;
    }
    Ok(())
}

fn delete(
    conn: &Connection,
    session: &SessionId,
    table: Table,
    key: impl fmt::Display,
) -> Result<(), ProjectionError> {
    conn.prepare_cached(&format!(
        "DELETE FROM {} WHERE session_id = ?1 AND {} = ?2",
        table.name(),
        table.key()
    ))?
    .execute((SqlText(session), SqlText(key)))?;
    Ok(())
}

fn json<T: Serialize>(value: &T) -> Result<String, ProjectionError> {
    serde_json::to_string(value).map_err(ProjectionError::Encode)
}

/// The text a unit-variant enum serializes to, such as `"completed"`.
fn label<T: Serialize>(value: &T) -> Result<String, ProjectionError> {
    match serde_json::to_value(value).map_err(ProjectionError::Encode)? {
        serde_json::Value::String(text) => Ok(text),
        other => Ok(other.to_string()),
    }
}

fn text<T: fmt::Display>(value: Option<T>) -> Option<String> {
    value.map(|v| v.to_string())
}

fn upsert_session(
    conn: &Connection,
    session: &SessionId,
    state: &SessionState,
) -> Result<(), ProjectionError> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO projection_sessions
             (session_id, applied_through_seq, last_recorded_at, head_revision_id, epoch_id,
              status, title, project_id, working_directory)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?
    .execute((
        SqlText(session),
        seq_to_sql(through(state))?,
        state.last_recorded_at.map(Timestamp::as_millis),
        text(state.head_revision_id),
        text(state.epoch_id),
        state.session.status.map(SessionStatus::as_str),
        state.session.title.as_deref(),
        state.session.project_id().map(ProjectId::as_str),
        state
            .session
            .recorded_working_directory()
            .map(RecordedWorkingDirectory::as_str),
    ))?;
    Ok(())
}

fn upsert_revision(
    conn: &Connection,
    session: &SessionId,
    revision: &ContextRevision,
) -> Result<(), ProjectionError> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO projection_revisions
             (session_id, revision_id, epoch_id, head_entry_id, previous_head, basis,
              defined_by, record)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?
    .execute((
        SqlText(session),
        revision.id.to_string(),
        revision.epoch_id.to_string(),
        text(revision.head),
        text(revision.previous_head),
        text(revision.basis),
        revision.defined_by.event_id.to_string(),
        json(revision)?,
    ))?;
    Ok(())
}

fn upsert_scope(
    conn: &Connection,
    session: &SessionId,
    scope: &Scope,
) -> Result<(), ProjectionError> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO projection_scopes
             (session_id, scope_id, revises, defined_by, record)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute((
        SqlText(session),
        scope.id().to_string(),
        text(scope.revises()),
        scope.defined_by().event_id.to_string(),
        json(scope)?,
    ))?;
    Ok(())
}

fn upsert_attempt(
    conn: &Connection,
    session: &SessionId,
    (attempt, closure): (&ScopeAttempt, Option<&AttemptClosure>),
) -> Result<(), ProjectionError> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO projection_attempts
             (session_id, attempt_id, scope_id, parent_attempt_id, started_revision_id,
              defined_by, closure_disposition, closed_by, record, closure)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )?
    .execute((
        SqlText(session),
        attempt.id.to_string(),
        attempt.scope_id.to_string(),
        text(attempt.parent_attempt_id),
        attempt.started_revision_id.to_string(),
        attempt.defined_by.event_id.to_string(),
        closure.map(|c| label(&c.disposition)).transpose()?,
        closure.map(|c| c.defined_by.event_id.to_string()),
        json(attempt)?,
        closure.map(json).transpose()?,
    ))?;
    Ok(())
}

fn upsert_operation(
    conn: &Connection,
    session: &SessionId,
    record: &OperationRecord,
) -> Result<(), ProjectionError> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO projection_operations
             (session_id, operation_id, anchor, state, outstanding, origin_attempt_id,
              origin_invocation_id, record)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?
    .execute((
        SqlText(session),
        record.id.to_string(),
        record.anchor.to_string(),
        label(&record.state)?,
        record.state.is_outstanding(),
        text(record.origin_attempt_id),
        text(record.origin_invocation_id),
        json(record)?,
    ))?;
    Ok(())
}

fn upsert_invocation(
    conn: &Connection,
    session: &SessionId,
    record: &InvocationRecord,
) -> Result<(), ProjectionError> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO projection_invocations
             (session_id, invocation_id, context_revision_id, epoch_id, status, accepted,
              record)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?
    .execute((
        SqlText(session),
        record.invocation_id().to_string(),
        record.input.context_revision_id.to_string(),
        record.input.epoch_id.to_string(),
        label(&record.status)?,
        record.accepted,
        json(record)?,
    ))?;
    Ok(())
}

impl From<UnstorableSeq> for ProjectionError {
    fn from(_: UnstorableSeq) -> Self {
        Self::OutOfRange("sequence number")
    }
}

impl From<NegativeSeq> for ProjectionError {
    fn from(err: NegativeSeq) -> Self {
        Self::OutOfRange(err.what)
    }
}

/// A session's head, as its projection records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHead {
    /// The session.
    pub session_id: SessionId,
    /// The last event the projections reflect: the session frontier.
    pub applied_through_seq: Seq,
    /// When that event was recorded: the session's last use (spec 3.8).
    pub last_recorded_at: Option<Timestamp>,
    /// The selected context revision.
    pub head_revision_id: Option<RevisionId>,
    /// The current epoch.
    pub epoch_id: Option<EpochId>,
    /// Whether the session is active or sealed.
    pub status: Option<SessionStatus>,
    /// The session's title.
    pub title: Option<String>,
    /// The id of the session's project.
    pub project_id: Option<ProjectId>,
    /// The directory the session works in, as it was recorded.
    pub working_directory: Option<String>,
}

/// An attempt and, once it has closed, its closure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedAttempt {
    /// The attempt.
    pub attempt: ScopeAttempt,
    /// Its closure, if it has closed. A closed attempt is never reopened.
    pub closure: Option<AttemptClosure>,
}

impl ProjectedAttempt {
    /// Whether the attempt has closed.
    #[must_use]
    pub const fn is_closed(&self) -> bool {
        self.closure.is_some()
    }
}

/// Reads a session database's projections.
///
/// Every read is a `SELECT` over the projection tables and decodes the
/// records stored there. Nothing is applied, inferred, or written. For
/// several reads from one snapshot, run them inside a transaction on the
/// connection.
#[derive(Debug, Clone, Copy)]
pub struct Projections<'c> {
    conn: &'c Connection,
}

impl<'c> Projections<'c> {
    /// Reads the projections in `conn`'s database.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError::Version`] if the database has no
    /// projection tables, or tables of another [`PROJECTION_VERSION`].
    pub fn new(conn: &'c Connection) -> Result<Self, ProjectionError> {
        match projection_version(conn)? {
            Some(found) if found == i64::from(PROJECTION_VERSION) => Ok(Self { conn }),
            found => Err(ProjectionError::Version {
                found,
                expected: PROJECTION_VERSION,
            }),
        }
    }

    /// The session's head, or `None` if no event of it has been projected.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if the row cannot be read.
    pub fn head(&self, session: &SessionId) -> Result<Option<SessionHead>, ProjectionError> {
        let key = session.to_string();
        let row = self
            .conn
            .prepare_cached(
                "SELECT applied_through_seq, last_recorded_at, head_revision_id, epoch_id,
                        status, title, project_id, working_directory
                 FROM projection_sessions WHERE session_id = ?1",
            )?
            .query_row([SqlText(session)], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            })
            .optional()?;
        let Some((seq, recorded_at, revision, epoch, status, title, project, directory)) = row
        else {
            return Ok(None);
        };
        let corrupt = |detail: String| ProjectionError::Corrupt {
            table: Table::Sessions.name(),
            key: key.clone(),
            detail,
        };
        let status = status
            .map(|status| status.parse::<SessionStatus>())
            .transpose()
            .map_err(|other| corrupt(format!("unknown status {:?}", other.as_str())))?;
        Ok(Some(SessionHead {
            session_id: *session,
            applied_through_seq: seq_from_sql(seq, "projected sequence number")?,
            last_recorded_at: recorded_at.map(Timestamp::from_millis),
            head_revision_id: parse_id(revision, Table::Sessions, &key)?,
            epoch_id: parse_id(epoch, Table::Sessions, &key)?,
            status,
            title,
            project_id: project.map(ProjectId::from),
            working_directory: directory,
        }))
    }

    /// The session's journal head in the same database, to compare with
    /// [`SessionHead::applied_through_seq`].
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError::Sqlite`] if the journal cannot be read.
    pub fn journal_head(&self, session: &SessionId) -> Result<Seq, ProjectionError> {
        let max: Option<i64> = self
            .conn
            .prepare_cached("SELECT MAX(seq) FROM events WHERE session_id = ?1")?
            .query_row([SqlText(session)], |row| row.get(0))?;
        max.map_or(Ok(Seq::ZERO), |seq| {
            Ok(seq_from_sql(seq, "stored sequence number")?)
        })
    }

    /// Whether the session's projections reflect its whole journal. They
    /// always do when every append goes through a [`Projector`].
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if either head cannot be read.
    pub fn is_current(&self, session: &SessionId) -> Result<bool, ProjectionError> {
        let projected = self
            .head(session)?
            .map_or(Seq::ZERO, |head| head.applied_through_seq);
        Ok(projected == self.journal_head(session)?)
    }

    /// A committed context revision.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if the row cannot be read or decoded.
    pub fn revision(
        &self,
        session: &SessionId,
        id: RevisionId,
    ) -> Result<Option<ContextRevision>, ProjectionError> {
        self.one(Table::Revisions, session, &id.to_string())
    }

    /// Every committed context revision, by id.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if a row cannot be read or decoded.
    pub fn revisions(&self, session: &SessionId) -> Result<Vec<ContextRevision>, ProjectionError> {
        self.all(Table::Revisions, session, "", &[])
    }

    /// A scope.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if the row cannot be read or decoded.
    pub fn scope(
        &self,
        session: &SessionId,
        id: ScopeId,
    ) -> Result<Option<Scope>, ProjectionError> {
        self.one(Table::Scopes, session, &id.to_string())
    }

    /// Every scope, by id.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if a row cannot be read or decoded.
    pub fn scopes(&self, session: &SessionId) -> Result<Vec<Scope>, ProjectionError> {
        self.all(Table::Scopes, session, "", &[])
    }

    /// An attempt, with its closure if it has closed.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if the row cannot be read or decoded.
    pub fn attempt(
        &self,
        session: &SessionId,
        id: AttemptId,
    ) -> Result<Option<ProjectedAttempt>, ProjectionError> {
        let key = id.to_string();
        let row = self
            .conn
            .prepare_cached(
                "SELECT attempt_id, record, closure FROM projection_attempts
                 WHERE session_id = ?1 AND attempt_id = ?2",
            )?
            .query_row((SqlText(session), key), attempt_row)
            .optional()?;
        row.map(|(key, record, closure)| decode_attempt(&key, &record, closure.as_deref()))
            .transpose()
    }

    /// Every attempt, by id, with its closure if it has closed.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if a row cannot be read or decoded.
    pub fn attempts(&self, session: &SessionId) -> Result<Vec<ProjectedAttempt>, ProjectionError> {
        self.attempts_where(session, "", None)
    }

    /// The attempts of one scope, by id.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if a row cannot be read or decoded.
    pub fn attempts_of_scope(
        &self,
        session: &SessionId,
        scope: ScopeId,
    ) -> Result<Vec<ProjectedAttempt>, ProjectionError> {
        self.attempts_where(session, "AND scope_id = ?2", Some(scope.to_string()))
    }

    /// The attempts that run directly inside `parent`, by id.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if a row cannot be read or decoded.
    pub fn child_attempts(
        &self,
        session: &SessionId,
        parent: AttemptId,
    ) -> Result<Vec<ProjectedAttempt>, ProjectionError> {
        self.attempts_where(
            session,
            "AND parent_attempt_id = ?2",
            Some(parent.to_string()),
        )
    }

    fn attempts_where(
        self,
        session: &SessionId,
        filter: &str,
        value: Option<String>,
    ) -> Result<Vec<ProjectedAttempt>, ProjectionError> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT attempt_id, record, closure FROM projection_attempts
             WHERE session_id = ?1 {filter} ORDER BY attempt_id"
        ))?;
        let rows = match value {
            Some(value) => stmt
                .query_map((SqlText(session), value), attempt_row)?
                .collect::<Result<Vec<_>, _>>()?,
            None => stmt
                .query_map([SqlText(session)], attempt_row)?
                .collect::<Result<Vec<_>, _>>()?,
        };
        rows.iter()
            .map(|(key, record, closure)| decode_attempt(key, record, closure.as_deref()))
            .collect()
    }

    /// An operation.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if the row cannot be read or decoded.
    pub fn operation(
        &self,
        session: &SessionId,
        id: OperationId,
    ) -> Result<Option<OperationRecord>, ProjectionError> {
        self.one(Table::Operations, session, &id.to_string())
    }

    /// Every operation, by id.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if a row cannot be read or decoded.
    pub fn operations(&self, session: &SessionId) -> Result<Vec<OperationRecord>, ProjectionError> {
        self.all(Table::Operations, session, "", &[])
    }

    /// The operations that have not settled, by id.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if a row cannot be read or decoded.
    pub fn outstanding_operations(
        &self,
        session: &SessionId,
    ) -> Result<Vec<OperationRecord>, ProjectionError> {
        self.all(Table::Operations, session, "AND outstanding = 1", &[])
    }

    /// The outstanding operations whose anchor is `anchor`, by id. Uses the
    /// anchor index (spec 12.2).
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if a row cannot be read or decoded.
    pub fn outstanding_with_anchor(
        &self,
        session: &SessionId,
        anchor: OperationAnchor,
    ) -> Result<Vec<OperationRecord>, ProjectionError> {
        self.all(
            Table::Operations,
            session,
            "AND anchor = ?2 AND outstanding = 1",
            &[anchor.to_string()],
        )
    }

    /// The outstanding operations anchored to `attempt`: the ones its
    /// closure must record a disposition for (spec 12.2, invariant 18).
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if a row cannot be read or decoded.
    pub fn outstanding_anchored_to(
        &self,
        session: &SessionId,
        attempt: AttemptId,
    ) -> Result<Vec<OperationRecord>, ProjectionError> {
        self.outstanding_with_anchor(session, OperationAnchor::Attempt(attempt))
    }

    /// A model invocation.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if the row cannot be read or decoded.
    pub fn invocation(
        &self,
        session: &SessionId,
        id: InvocationId,
    ) -> Result<Option<InvocationRecord>, ProjectionError> {
        self.one(Table::Invocations, session, &id.to_string())
    }

    /// Every model invocation, by id.
    ///
    /// # Errors
    ///
    /// Returns [`ProjectionError`] if a row cannot be read or decoded.
    pub fn invocations(
        &self,
        session: &SessionId,
    ) -> Result<Vec<InvocationRecord>, ProjectionError> {
        self.all(Table::Invocations, session, "", &[])
    }

    fn one<T: DeserializeOwned>(
        self,
        table: Table,
        session: &SessionId,
        key: &str,
    ) -> Result<Option<T>, ProjectionError> {
        let record: Option<String> = self
            .conn
            .prepare_cached(&format!(
                "SELECT record FROM {} WHERE session_id = ?1 AND {} = ?2",
                table.name(),
                table.key()
            ))?
            .query_row((SqlText(session), key), |row| row.get(0))
            .optional()?;
        record
            .map(|record| decode_record(table, key, &record))
            .transpose()
    }

    fn all<T: DeserializeOwned>(
        self,
        table: Table,
        session: &SessionId,
        filter: &str,
        values: &[String],
    ) -> Result<Vec<T>, ProjectionError> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {key}, record FROM {table} WHERE session_id = ?1 {filter} ORDER BY {key}",
            key = table.key(),
            table = table.name(),
        ))?;
        let session = SqlText(session);
        let params = std::iter::once::<&dyn ToSql>(&session)
            .chain(values.iter().map(|value| -> &dyn ToSql { value }));
        let rows = stmt
            .query_map(rusqlite::params_from_iter(params), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.iter()
            .map(|(key, record)| decode_record(table, key, record))
            .collect()
    }
}

fn attempt_row(row: &Row<'_>) -> rusqlite::Result<(String, String, Option<String>)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

fn decode_attempt(
    key: &str,
    record: &str,
    closure: Option<&str>,
) -> Result<ProjectedAttempt, ProjectionError> {
    Ok(ProjectedAttempt {
        attempt: decode_record(Table::Attempts, key, record)?,
        closure: closure
            .map(|closure| decode_record(Table::Attempts, key, closure))
            .transpose()?,
    })
}

fn decode_record<T: DeserializeOwned>(
    table: Table,
    key: &str,
    record: &str,
) -> Result<T, ProjectionError> {
    serde_json::from_str(record).map_err(|err| ProjectionError::Corrupt {
        table: table.name(),
        key: key.to_owned(),
        detail: err.to_string(),
    })
}

fn parse_id<T: std::str::FromStr>(
    value: Option<String>,
    table: Table,
    key: &str,
) -> Result<Option<T>, ProjectionError> {
    value
        .map(|value| {
            #[expect(
                clippy::map_err_ignore,
                reason = "the id's error repeats the stored text, which the detail has"
            )]
            value.parse().map_err(|_| ProjectionError::Corrupt {
                table: table.name(),
                key: key.to_owned(),
                detail: format!("{value:?} is not a valid id"),
            })
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    mod archive;

    use std::path::PathBuf;

    use proptest::prelude::*;
    use rusqlite::types::Value as SqlValue;
    use serde_json::{Map, json};
    use verona_model::apply::SCHEMA_VERSION;
    use verona_model::control::ApprovalMode;
    use verona_model::cut::ProtocolRules;
    use verona_model::entry::{ContextEntry, EntryBody};
    use verona_model::epoch::{Epoch, EpochReason};
    use verona_model::event::{EventKind, SessionEvent};
    use verona_model::id::{EventId, IdGen, ObjectRef, PolicyId, ProtocolGroupId, SequentialIdGen};
    use verona_model::invocation::{
        DispatchStatus, InvocationInput, InvocationProgress, InvocationProgressed,
    };
    use verona_model::operation::{
        OperationCancellationRequested, OperationDisposition, OperationDispositionKind,
        OperationOutcomeUnknown, OperationOwner, OperationSettled, OperationStarted,
        OperationState,
    };
    use verona_model::outcome::{Elided, Outcome, Projection, Rung};
    use verona_model::proposal::{Decision, Proposal, ProposalKind, ProposalSurface, Verdict};
    use verona_model::refs::{ActorRef, EventRef};
    use verona_model::scope::{ClosureDisposition, Declaration, ScopeDraft};
    use verona_model::session::{
        ProjectBasis, SessionCreated, SessionProjectAssigned, SessionRenamed,
    };
    use verona_model::transition::{self, Append, Enter, Finish, LifecycleDecision, NewEntry};

    use super::*;
    use crate::journal::SqliteJournal;
    use crate::layout::ProjectStore;

    /// The session database in `dir`.
    fn db(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("session.db")
    }

    /// No content here belongs to a protocol group, so no group is ever
    /// judged.
    struct NoGroups;

    impl ProtocolRules for NoGroups {
        fn group_complete(&self, _group: ProtocolGroupId, _sequence: &[&ContextEntry]) -> bool {
            true
        }
    }

    fn obj(name: &str) -> ObjectRef {
        ObjectRef::of(name.as_bytes())
    }

    fn model() -> ActorRef {
        ActorRef::Model {
            invocation_id: None,
        }
    }

    /// Builds one session's journal from valid model events, keeping a
    /// mirror of the reducer's state to build each next event against.
    struct Builder {
        ids: SequentialIdGen,
        session: SessionId,
        state: SessionState,
        events: Vec<RawEvent>,
    }

    impl Builder {
        /// A session with `session.created` and its first epoch.
        fn new() -> Self {
            Self::with_ids(SequentialIdGen::new())
        }

        fn with_ids(ids: SequentialIdGen) -> Self {
            let session = ids.next_id();
            let mut builder = Self {
                ids,
                session,
                state: SessionState::default(),
                events: Vec::new(),
            };
            builder.commit(Payload::SessionCreated(SessionCreated {}));
            let (id, at) = builder.next_ref();
            let epoch = Epoch {
                id: builder.ids.next_id(),
                session_id: session,
                preamble_ref: obj("preamble"),
                reason: EpochReason::SessionStart,
                rebuilt_from: None,
                defined_by: at,
            };
            builder.commit_as(id, Payload::EpochStarted(epoch));
            builder
        }

        fn head(&self) -> Seq {
            Seq::new(u64::try_from(self.events.len()).expect("fits"))
        }

        fn next_ref(&self) -> (EventId, EventRef) {
            let id = self.ids.next_id();
            (
                id,
                EventRef {
                    session_id: self.session,
                    event_id: id,
                },
            )
        }

        fn next_seq(&self) -> Seq {
            self.head().next().expect("fits")
        }

        fn commit(&mut self, payload: Payload) {
            let id = self.ids.next_id();
            self.commit_as(id, payload);
        }

        fn commit_as(&mut self, id: EventId, payload: Payload) {
            let seq = self.next_seq();
            let event: AnyEvent = JournalEvent::Known(SessionEvent {
                id,
                session_id: self.session,
                seq,
                recorded_at: Timestamp::from_millis(
                    1_765_400_000_000 + i64::try_from(seq.get()).expect("fits"),
                ),
                occurred_at: None,
                kind: payload.kind(),
                schema_version: SCHEMA_VERSION,
                actor: ActorRef::Harness,
                caused_by: Vec::new(),
                attribution: None,
                command_id: None,
                data: payload,
                unknown_fields: Map::new(),
            });
            self.state.apply(&event).expect("a valid event");
            self.events.push(event.to_raw().expect("encodes"));
        }

        /// An event of a kind this version does not read.
        fn future_event(&mut self) {
            let seq = self.next_seq();
            let raw: RawEvent = SessionEvent {
                id: self.ids.next_id(),
                session_id: self.session,
                seq,
                recorded_at: Timestamp::from_millis(1_765_400_000_000),
                occurred_at: None,
                kind: EventKind::parse("future.thing"),
                schema_version: 1,
                actor: ActorRef::Harness,
                caused_by: Vec::new(),
                attribution: None,
                command_id: None,
                data: json!({ "anything": [1, 2, 3] }),
                unknown_fields: Map::new(),
            };
            self.state
                .apply(&JournalEvent::Raw(raw.clone()))
                .expect("a raw event applies");
            self.events.push(raw);
        }

        fn rename(&mut self, title: &str) {
            self.commit(Payload::SessionRenamed(SessionRenamed {
                title: title.to_owned(),
            }));
        }

        fn content(&self) -> NewEntry {
            NewEntry::new(
                self.ids.next_id(),
                EntryBody::Content {
                    content_ref: obj("work"),
                    source_refs: Vec::new(),
                    origin_attempt_id: None,
                    protocol_group_id: None,
                },
            )
        }

        fn accept(
            &self,
            kind: ProposalKind,
            attempt_id: Option<AttemptId>,
            at: EventRef,
        ) -> LifecycleDecision {
            let proposal = Proposal {
                id: self.ids.next_id(),
                kind,
                proposed_by: model(),
                surface: ProposalSurface::Host,
                attempt_id,
                body_ref: obj("proposal"),
                informed_by: None,
                defined_by: at,
            };
            let verdict = Verdict {
                proposal_id: proposal.id,
                mode: ApprovalMode::AcceptAll,
                decided_by: ActorRef::Harness,
                policy_id: PolicyId::new("approval.accept_all", 1).expect("policy id"),
                decision: Decision::Accept,
                reason_ref: None,
                defined_by: at,
            };
            LifecycleDecision::Embedded {
                proposal: Box::new(proposal),
                verdict: Box::new(verdict),
            }
        }

        fn transition(&mut self, id: EventId, t: transition::ContextTransition) {
            self.commit_as(id, Payload::ContextTransitionCommitted(Box::new(t)));
        }

        fn append_content(&mut self) {
            let (id, at) = self.next_ref();
            let t = transition::append(
                &self.state,
                Append {
                    expected_head: self.state.head_revision_id,
                    revision_id: self.ids.next_id(),
                    added: vec![self.content()],
                    defined_by: at,
                },
            )
            .expect("append");
            self.transition(id, t);
        }

        fn top(&self) -> Option<AttemptId> {
            self.state
                .context
                .stack()
                .expect("stack")
                .top()
                .map(|frame| frame.attempt_id)
        }

        fn enter(&mut self) -> AttemptId {
            let (id, at) = self.next_ref();
            let scope = Scope::new(ScopeDraft {
                id: self.ids.next_id(),
                goal_ref: obj("goal"),
                goal_brief_ref: None,
                outcome_contract_ref: None,
                signal_hints: Vec::new(),
                goal_authority: model(),
                declared: Declaration::Upfront,
                revises: None,
                template_ref: None,
                defined_by: at,
            });
            let attempt_id = self.ids.next_id();
            let t = transition::enter(
                &self.state,
                Enter {
                    expected_head: self.state.head_revision_id,
                    revision_id: self.ids.next_id(),
                    scope,
                    attempt_id,
                    marker_id: self.ids.next_id(),
                    initial: vec![self.content()],
                    decision: self.accept(ProposalKind::Enter, None, at),
                    trigger: None,
                    defined_by: at,
                },
            )
            .expect("enter");
            self.transition(id, t);
            attempt_id
        }

        /// Finishes the top attempt, retaining its outstanding operations
        /// for the attempt below it or the session. Appends content instead
        /// when no attempt is open.
        fn finish(&mut self, failed: bool) {
            let Some(top) = self.top() else {
                self.append_content();
                return;
            };
            let parent = self
                .state
                .attempts
                .get(top)
                .and_then(|a| a.parent_attempt_id);
            let owner = parent.map_or(
                OperationOwner::Session(self.session),
                OperationOwner::Attempt,
            );
            let operations = self
                .state
                .operations
                .outstanding_anchored_to(top)
                .map(|r| OperationDisposition {
                    operation_id: r.id,
                    disposition: OperationDispositionKind::Retained,
                    new_owner: Some(owner),
                })
                .collect();
            let (id, at) = self.next_ref();
            let projection = Projection {
                id: self.ids.next_id(),
                rung: Rung::new("result"),
                content_ref: Some(obj("result")),
                selected_entries: Vec::new(),
                stated_facts: Vec::new(),
                elided: Elided::default(),
                authored_by: model(),
                first_hand: true,
                defined_by: at,
            };
            let projection_id = projection.id;
            let outcome = Outcome {
                id: self.ids.next_id(),
                attempt_id: top,
                narrative_ref: Some(obj("narrative")),
                structured_ref: None,
                projections: vec![projection],
                exports: Vec::new(),
                notes: Vec::new(),
                source_refs: Vec::new(),
                signal_id: None,
                contract_check: None,
                template_ref: None,
                defined_by: at,
            };
            let t = transition::finish(
                &self.state,
                Finish {
                    expected_head: self.state.head_revision_id,
                    revision_id: self.ids.next_id(),
                    disposition: if failed {
                        ClosureDisposition::Failed
                    } else {
                        ClosureDisposition::Completed
                    },
                    reason_ref: None,
                    outcome,
                    projection_id,
                    result_entry_id: self.ids.next_id(),
                    operations,
                    decision: self.accept(ProposalKind::Finish, Some(top), at),
                    trigger: None,
                    defined_by: at,
                },
                &NoGroups,
                &self.ids,
            )
            .expect("finish");
            self.transition(id, t);
        }

        fn request_operation(&mut self) -> OperationId {
            let record = OperationRecord::requested(
                self.ids.next_id(),
                self.session,
                self.top(),
                None,
                obj("request"),
            );
            let id = record.id;
            self.commit(Payload::OperationRequested(record));
            id
        }

        /// An outstanding operation, chosen by `pick`, or a new one.
        fn outstanding(&mut self, pick: usize) -> OperationId {
            let ids: Vec<OperationId> = self.state.operations.outstanding().map(|r| r.id).collect();
            if ids.is_empty() {
                self.request_operation()
            } else {
                ids[pick % ids.len()]
            }
        }

        fn operation_step(&mut self, step: u8, pick: usize) {
            let operation_id = self.outstanding(pick);
            let payload = match step % 6 {
                0 => Payload::OperationStarted(OperationStarted { operation_id }),
                1 => Payload::OperationCompleted(OperationSettled {
                    operation_id,
                    result_ref: Some(obj("result")),
                }),
                2 => Payload::OperationFailed(OperationSettled {
                    operation_id,
                    result_ref: None,
                }),
                3 => Payload::OperationCancellationRequested(OperationCancellationRequested {
                    operation_id,
                }),
                4 => Payload::OperationOutcomeUnknown(OperationOutcomeUnknown {
                    operation_id,
                    reason_ref: None,
                }),
                _ => Payload::OperationTransferred(OperationDisposition {
                    operation_id,
                    disposition: OperationDispositionKind::Retained,
                    new_owner: Some(OperationOwner::Session(self.session)),
                }),
            };
            self.commit(payload);
        }

        fn prepare_invocation(&mut self) -> InvocationId {
            let invocation_id = self.ids.next_id();
            let (_, control) = self.next_ref();
            self.commit(Payload::InvocationPrepared(InvocationInput {
                invocation_id,
                context_revision_id: self
                    .state
                    .head_revision_id
                    .unwrap_or_else(|| self.ids.next_id()),
                epoch_id: self.state.epoch_id.expect("an epoch"),
                preamble_ref: obj("preamble"),
                observed_through_seq: self.head(),
                included_source_refs: Vec::new(),
                control_revision_ref: control,
                adapter_id: "test".into(),
                adapter_version: String::from("1"),
                wire_dialect: None,
                model_config_ref: obj("model"),
                request_ref: obj("request"),
                source_map_ref: None,
                omitted_bound_content: Vec::new(),
                cache_marks: None,
                reported_transformations_ref: None,
            }));
            invocation_id
        }

        fn invocation_step(&mut self, step: u8, pick: usize) {
            let ids: Vec<InvocationId> = self
                .state
                .invocations
                .records()
                .map(InvocationRecord::invocation_id)
                .collect();
            let invocation_id = if ids.is_empty() {
                self.prepare_invocation()
            } else {
                ids[pick % ids.len()]
            };
            let progress = match step % 4 {
                0 => InvocationProgress::DispatchIntended,
                1 => InvocationProgress::Acknowledged,
                2 => InvocationProgress::OutputReceived {
                    output_ref: obj("output"),
                },
                _ => InvocationProgress::Failed {
                    error_ref: obj("error"),
                },
            };
            let progressed = InvocationProgressed {
                invocation_id,
                progress,
            };
            self.commit(match step % 3 {
                0 => Payload::InvocationDispatched(progressed),
                1 => Payload::InvocationCompleted(progressed),
                _ => Payload::InvocationFailed(progressed),
            });
        }

        /// One step of a generated session. Every step yields valid events.
        fn step(&mut self, action: u8, pick: u8) {
            let pick = usize::from(pick);
            match action % 11 {
                0 => self.rename(&format!("title {pick}")),
                1 => self.append_content(),
                2 | 3 => {
                    self.enter();
                }
                4 => self.finish(pick % 2 == 0),
                5 => {
                    self.request_operation();
                }
                6 | 7 => self.operation_step(action / 11, pick),
                8 => {
                    self.prepare_invocation();
                }
                9 => self.invocation_step(action / 11, pick),
                _ => self.future_event(),
            }
        }
    }

    /// Every projection row, table by table, in key order.
    fn dump(conn: &Connection) -> Vec<(&'static str, Vec<Vec<SqlValue>>)> {
        Table::ALL
            .iter()
            .map(|table| {
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT * FROM {} ORDER BY session_id, {}",
                        table.name(),
                        table.key()
                    ))
                    .expect("prepare");
                let columns = stmt.column_count();
                let rows = stmt
                    .query_map([], |row| {
                        (0..columns)
                            .map(|i| row.get::<_, SqlValue>(i))
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .expect("query")
                    .collect::<Result<Vec<_>, _>>()
                    .expect("rows");
                (table.name(), rows)
            })
            .collect()
    }

    /// Dumps the projections through the journal's own connection, inside
    /// an empty append, so that in-memory journals can be inspected.
    fn dump_through(
        journal: &dyn Journal,
        session: &SessionId,
    ) -> Vec<(&'static str, Vec<Vec<SqlValue>>)> {
        let head = journal.head(session).expect("head");
        let mut out = Vec::new();
        journal
            .append_with(session, head, &[], &mut |tx, _| {
                out = dump(tx);
                Ok(())
            })
            .expect("dump");
        out
    }

    /// Asserts that the projections in `conn` say what `state` says.
    fn assert_matches_state(conn: &Connection, session: &SessionId, state: &SessionState) {
        let view = Projections::new(conn).expect("projections");
        let head = view.head(session).expect("head").expect("a head row");
        assert_eq!(Some(head.applied_through_seq), state.applied_through_seq);
        assert_eq!(head.last_recorded_at, state.last_recorded_at);
        assert_eq!(head.head_revision_id, state.head_revision_id);
        assert_eq!(head.epoch_id, state.epoch_id);
        assert_eq!(head.status, state.session.status);
        assert_eq!(head.title, state.session.title);
        assert!(view.is_current(session).expect("current"));
        assert_eq!(
            view.revisions(session).expect("revisions"),
            state.context.revisions().cloned().collect::<Vec<_>>()
        );
        assert_eq!(
            view.scopes(session).expect("scopes"),
            state.scopes.scopes().cloned().collect::<Vec<_>>()
        );
        assert_eq!(
            view.attempts(session).expect("attempts"),
            state
                .attempts
                .attempts()
                .map(|a| ProjectedAttempt {
                    attempt: a.clone(),
                    closure: state.context.closure(a.id).cloned(),
                })
                .collect::<Vec<_>>()
        );
        assert_eq!(
            view.operations(session).expect("operations"),
            state.operations.records().cloned().collect::<Vec<_>>()
        );
        assert_eq!(
            view.outstanding_operations(session).expect("outstanding"),
            state.operations.outstanding().cloned().collect::<Vec<_>>()
        );
        for attempt in state.attempts.attempts() {
            assert_eq!(
                view.outstanding_anchored_to(session, attempt.id)
                    .expect("anchored"),
                state
                    .operations
                    .outstanding_anchored_to(attempt.id)
                    .cloned()
                    .collect::<Vec<_>>()
            );
        }
        assert_eq!(
            view.invocations(session).expect("invocations"),
            state.invocations.records().cloned().collect::<Vec<_>>()
        );
    }

    /// A session with an open attempt, an operation anchored to it, and an
    /// invocation.
    fn busy_session() -> (Builder, AttemptId, OperationId, InvocationId) {
        let mut b = Builder::new();
        b.rename("first");
        let attempt = b.enter();
        let operation = b.request_operation();
        let invocation = b.prepare_invocation();
        b.invocation_step(1, 0);
        (b, attempt, operation, invocation)
    }

    #[test]
    fn an_append_updates_projections_in_its_transaction() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let journal = SqliteJournal::open(&db(&dir)).expect("journal");
        let projector = Projector::new();
        let (b, attempt, operation, invocation) = busy_session();
        let appended = projector
            .append_events(&journal, &b.session, Seq::ZERO, &b.events)
            .expect("append");
        assert_eq!(appended.head, b.head());

        let conn = open_read_only(&db(&dir), &StoreOptions::default()).expect("reader");
        assert_matches_state(&conn, &b.session, &b.state);
        let view = Projections::new(&conn).expect("projections");
        let anchored = view
            .outstanding_anchored_to(&b.session, attempt)
            .expect("anchored");
        assert_eq!(
            anchored.iter().map(|r| r.id).collect::<Vec<_>>(),
            [operation]
        );
        assert_eq!(
            view.outstanding_with_anchor(&b.session, OperationAnchor::Session)
                .expect("session anchored"),
            Vec::<OperationRecord>::new()
        );
        let projected = view
            .attempt(&b.session, attempt)
            .expect("read")
            .expect("attempt");
        assert!(!projected.is_closed());
        let record = view
            .invocation(&b.session, invocation)
            .expect("read")
            .expect("invocation");
        assert_eq!(record.status, DispatchStatus::Acknowledged);
        assert_eq!(
            view.head(&b.session)
                .expect("head")
                .expect("row")
                .title
                .as_deref(),
            Some("first")
        );
        assert_eq!(projector.cached_state(&b.session), Some(b.state.clone()));
    }

    #[test]
    fn closing_an_attempt_moves_its_operations_and_records_the_closure() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let journal = SqliteJournal::open(&db(&dir)).expect("journal");
        let projector = Projector::new();
        let (mut b, attempt, operation, _) = busy_session();
        projector
            .append_events(&journal, &b.session, Seq::ZERO, &b.events)
            .expect("append");
        let before = b.head();
        b.finish(false);
        let added = &b.events[usize::try_from(before.get()).expect("fits")..];
        projector
            .append_events(&journal, &b.session, before, added)
            .expect("append the finish");

        let conn = open_read_only(&db(&dir), &StoreOptions::default()).expect("reader");
        assert_matches_state(&conn, &b.session, &b.state);
        let view = Projections::new(&conn).expect("projections");
        let closed = view
            .attempt(&b.session, attempt)
            .expect("read")
            .expect("attempt");
        assert_eq!(
            closed.closure.map(|c| c.disposition),
            Some(ClosureDisposition::Completed)
        );
        assert_eq!(
            view.outstanding_anchored_to(&b.session, attempt)
                .expect("read"),
            Vec::<OperationRecord>::new()
        );
        let retained = view
            .outstanding_with_anchor(&b.session, OperationAnchor::Session)
            .expect("read");
        assert_eq!(
            retained.iter().map(|r| r.id).collect::<Vec<_>>(),
            [operation]
        );
        assert_eq!(retained[0].state, OperationState::Requested);
    }

    #[test]
    fn a_refused_event_appends_nothing_and_projects_nothing() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let journal = SqliteJournal::open(&db(&dir)).expect("journal");
        let projector = Projector::new();
        let (mut b, ..) = busy_session();
        projector
            .append_events(&journal, &b.session, Seq::ZERO, &b.events)
            .expect("append");
        let conn = Connection::open(db(&dir)).expect("conn");
        let before = dump(&conn);

        // A start for an operation that was never requested.
        let head = b.head();
        let mut bogus = b.events[0].clone();
        bogus.id = b.ids.next_id();
        bogus.seq = head.next().expect("fits");
        bogus.kind = EventKind::parse("operation.started");
        bogus.data = json!({ "operation_id": b.ids.next_id::<OperationId>() });
        let err = projector
            .append_events(&journal, &b.session, head, &[bogus])
            .expect_err("refused");
        assert!(
            matches!(err, ProjectionError::Refused { session, seq, .. } if session == b.session && seq == head.next().expect("fits"))
        );
        assert_eq!(journal.head(&b.session).expect("head"), head);
        assert_eq!(dump(&conn), before);
        assert_eq!(projector.cached_state(&b.session), Some(b.state.clone()));

        // The session goes on from where it was.
        b.rename("second");
        projector
            .append_events(&journal, &b.session, head, &b.events[b.events.len() - 1..])
            .expect("append after the refusal");
        assert_matches_state(&conn, &b.session, &b.state);
    }

    #[test]
    fn both_append_paths_check_the_whole_batch_before_the_head() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let journal = SqliteJournal::open(&db(&dir)).expect("journal");
        let projector = Projector::new();
        let b = Builder::new();
        let reject = |head, events: &[RawEvent]| {
            let plain = journal
                .append_events(&b.session, head, events)
                .expect_err("journal");
            let projected = projector
                .append_events(&journal, &b.session, head, events)
                .expect_err("projector");
            let ProjectionError::Journal(inner) = projected else {
                panic!("wrong error: {projected:?}");
            };
            [plain, inner]
        };
        let mut bad = b.events.clone();
        bad[1].seq = Seq::new(3);
        let check_stamp = |events: &[RawEvent]| {
            let row = &events[1];
            for err in reject(Seq::ZERO, events) {
                assert!(matches!(
                    err, JournalError::Misstamped { session, id, expected, stamped }
                    if session == b.session && id == row.id
                        && expected == format!("{} #2", b.session)
                        && stamped == format!("{} #{}", row.session_id, row.seq)
                ));
            }
        };
        check_stamp(&bad);
        bad[1].seq = Seq::new(2);
        bad[1].session_id = b.ids.next_id();
        check_stamp(&bad);
        for err in reject(Seq::new(u64::MAX), &bad) {
            assert!(matches!(err, JournalError::OutOfRange("sequence number")));
        }
        assert_eq!(journal.head(&b.session).expect("head"), Seq::ZERO);
        assert!(projector.cached_state(&b.session).is_none());

        projector
            .append_events(&journal, &b.session, Seq::ZERO, &b.events)
            .expect("append");
        check_stamp(&bad);
        for err in reject(Seq::ZERO, &b.events) {
            assert!(matches!(
                err, JournalError::HeadMismatch { session, expected: Seq::ZERO, actual }
                if session == b.session && actual == b.head()
            ));
        }
        assert_eq!(
            journal.read_events(&b.session, Seq::ZERO).expect("read"),
            b.events
        );
        let conn = Connection::open(db(&dir)).expect("conn");
        assert_matches_state(&conn, &b.session, &b.state);
        assert_eq!(projector.cached_state(&b.session), Some(b.state));
    }

    #[test]
    fn both_read_paths_bound_the_query_and_keep_their_own_decode_errors() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let journal = SqliteJournal::open(&db(&dir)).expect("journal");
        let conn = Connection::open(db(&dir)).expect("conn");
        let projector = Projector::new();
        let mut b = Builder::new();
        let after = b.head();
        b.future_event();
        let through = b.head();
        journal
            .append_events(&b.session, Seq::ZERO, &b.events)
            .expect("append");
        projector
            .append_events(&journal, &b.session, through, &[])
            .expect("catch up");
        assert_matches_state(&conn, &b.session, &b.state);
        let before = dump(&conn);
        let max = Seq::new(u64::MAX);
        assert!(matches!(
            journal.read(&b.session, max),
            Err(JournalError::OutOfRange("sequence number"))
        ));
        assert!(matches!(
            read_events(&conn, &b.session, max, None),
            Err(ProjectionError::OutOfRange("sequence number"))
        ));

        // The first bad row has an unreadable envelope. The next one has
        // a schema version that fits SQLite but cannot fit a stored event.
        let future = b.events.last().expect("future");
        let mut row = NewEvent::from_stored(&future.to_stored().expect("encode"));
        row.id = b.ids.next_id();
        row.payload = b"broken".to_vec();
        let corrupt = journal
            .append(&b.session, through, &[row])
            .expect("raw append")
            .head;
        assert_eq!(
            journal.read(&b.session, through).expect("raw read")[0].payload,
            b"broken"
        );
        let tail = corrupt.next().expect("fits");
        conn.execute(
            "INSERT INTO events
                 (session_id, seq, event_id, kind, schema_version, recorded_at, payload)
             VALUES (?1, ?2, ?3, 'future.thing', ?4, 0, x'')",
            (
                SqlText(&b.session),
                seq_to_sql(tail).expect("fits"),
                SqlText(b.ids.next_id::<EventId>()),
                i64::from(u32::MAX) + 1,
            ),
        )
        .expect("insert oversized schema version");

        let plain = |lo, hi| journal.read_events_through(&b.session, lo, hi);
        let projected = |lo, hi| read_events(&conn, &b.session, lo, Some(hi));
        assert_eq!(
            plain(after, through).expect("prefix"),
            std::slice::from_ref(future)
        );
        assert_eq!(
            projected(after, through).expect("prefix"),
            [JournalEvent::Raw(future.clone())]
        );
        assert!(matches!(plain(through, corrupt),
            Err(JournalError::CorruptRow { session, seq, .. }) if session == b.session && seq == corrupt));
        assert!(matches!(projected(through, corrupt),
            Err(ProjectionError::Event { session, seq, .. }) if session == b.session && seq == corrupt));
        assert!(matches!(
            projected(corrupt, max),
            Err(ProjectionError::OutOfRange("stored schema version"))
        ));

        // With both faults in range the journal reads all columns before
        // decoding envelopes. The projector decodes each row as it goes.
        assert!(matches!(
            plain(through, max),
            Err(JournalError::OutOfRange("stored schema version"))
        ));
        assert!(matches!(projected(through, max),
            Err(ProjectionError::Event { seq, .. }) if seq == corrupt));
        let mut next = future.clone();
        next.seq = tail.next().expect("fits");
        next.id = b.ids.next_id();
        assert!(matches!(
            projector.append_events(&journal, &b.session, tail, &[next]),
            Err(ProjectionError::Event { seq, .. }) if seq == corrupt
        ));
        assert_eq!(journal.head(&b.session).expect("head"), tail);
        assert_eq!(dump(&conn), before);
        assert_eq!(projector.cached_state(&b.session), Some(b.state));
    }

    #[test]
    fn unprojected_appends_are_caught_up_in_the_next_transaction() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let journal = SqliteJournal::open(&db(&dir)).expect("journal");
        let projector = Projector::new();
        let (mut b, ..) = busy_session();
        projector
            .append_events(&journal, &b.session, Seq::ZERO, &b.events[..3])
            .expect("append");
        // Another writer appends without projecting.
        journal
            .append_events(&b.session, Seq::new(3), &b.events[3..])
            .expect("plain append");
        let conn = open_read_only(&db(&dir), &StoreOptions::default()).expect("reader");
        let view = Projections::new(&conn).expect("projections");
        assert!(!view.is_current(&b.session).expect("current"));

        let head = b.head();
        b.rename("again");
        projector
            .append_events(&journal, &b.session, head, &b.events[b.events.len() - 1..])
            .expect("projected append");
        assert_matches_state(&conn, &b.session, &b.state);

        // A cold projector catches up too.
        b.finish(true);
        let cold = Projector::new();
        journal
            .append_events(
                &b.session,
                b.head().get().checked_sub(1).map(Seq::new).expect("seq"),
                &b.events[b.events.len() - 1..],
            )
            .expect("plain append");
        assert_eq!(
            cold.catch_up(&journal, &b.session).expect("catch up"),
            b.head()
        );
        assert_matches_state(&conn, &b.session, &b.state);
    }

    #[test]
    fn tables_of_another_version_are_rebuilt() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let journal = SqliteJournal::open(&db(&dir)).expect("journal");
        let projector = Projector::new();
        let (b, ..) = busy_session();
        projector
            .append_events(&journal, &b.session, Seq::ZERO, &b.events)
            .expect("append");
        let conn = Connection::open(db(&dir)).expect("conn");
        let projected = dump(&conn);
        conn.execute(
            "UPDATE projection_meta SET value = 0 WHERE key = 'version'",
            [],
        )
        .expect("downgrade");
        conn.execute("DELETE FROM projection_operations", [])
            .expect("damage");
        assert!(matches!(
            Projections::new(&conn),
            Err(ProjectionError::Version { found: Some(0), .. })
        ));

        projector.catch_up(&journal, &b.session).expect("catch up");
        assert_eq!(dump(&conn), projected);
        assert_matches_state(&conn, &b.session, &b.state);
    }

    #[test]
    fn rebuild_rewrites_damaged_rows() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let journal = SqliteJournal::open(&db(&dir)).expect("journal");
        let projector = Projector::new();
        let (b, ..) = busy_session();
        projector
            .append_events(&journal, &b.session, Seq::ZERO, &b.events)
            .expect("append");
        let conn = Connection::open(db(&dir)).expect("conn");
        let projected = dump(&conn);
        conn.execute("UPDATE projection_scopes SET record = 'not json'", [])
            .expect("damage");
        conn.execute("DELETE FROM projection_invocations", [])
            .expect("damage");
        assert!(matches!(
            Projections::new(&conn).expect("view").scopes(&b.session),
            Err(ProjectionError::Corrupt { .. })
        ));

        assert_eq!(
            projector.rebuild(&journal, &b.session).expect("rebuild"),
            b.head()
        );
        assert_eq!(dump(&conn), projected);
    }

    #[test]
    fn a_damaged_session_head_is_reported() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let journal = SqliteJournal::open(&db(&dir)).expect("journal");
        let (b, ..) = busy_session();
        Projector::new()
            .append_events(&journal, &b.session, Seq::ZERO, &b.events)
            .expect("append");
        let conn = Connection::open(db(&dir)).expect("conn");
        let view = Projections::new(&conn).expect("view");
        assert_eq!(
            view.head(&b.session)
                .expect("head")
                .expect("projected")
                .status,
            Some(SessionStatus::Active)
        );

        conn.execute("UPDATE projection_sessions SET status = 'archived'", [])
            .expect("damage the status");
        let err = view.head(&b.session).expect_err("unknown status");
        assert_eq!(
            err.to_string(),
            format!(
                "projection_sessions row {}: unknown status \"archived\"",
                b.session
            )
        );

        // The table's CHECK rules a negative sequence number out, so only a
        // damaged database can hold one.
        conn.pragma_update(None, "ignore_check_constraints", true)
            .expect("pragma");
        conn.execute(
            "UPDATE projection_sessions SET status = 'sealed', applied_through_seq = -1",
            [],
        )
        .expect("damage the frontier");
        let err = view.head(&b.session).expect_err("negative frontier");
        assert!(
            matches!(
                err,
                ProjectionError::OutOfRange("projected sequence number")
            ),
            "{err:?}"
        );
    }

    #[test]
    fn a_project_id_is_stored_as_its_text() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let journal = SqliteJournal::open(&db(&dir)).expect("journal");
        let mut b = Builder::new();
        b.commit(Payload::SessionProjectAssigned(SessionProjectAssigned {
            project_id: "github.com/plx/verona".into(),
            basis: ProjectBasis::Declared,
            working_directory: None,
            source: None,
        }));
        Projector::new()
            .append_events(&journal, &b.session, Seq::ZERO, &b.events)
            .expect("append");

        let conn = Connection::open(db(&dir)).expect("conn");
        let column: SqlValue = conn
            .query_row("SELECT project_id FROM projection_sessions", [], |row| {
                row.get(0)
            })
            .expect("the session's row");
        assert_eq!(column, SqlValue::Text("github.com/plx/verona".to_owned()));
        let view = Projections::new(&conn).expect("view");
        let head = view.head(&b.session).expect("head").expect("projected");
        assert_eq!(head.project_id, Some("github.com/plx/verona".into()));
    }

    #[test]
    fn reading_projections_has_no_effect() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let journal = SqliteJournal::open(&db(&dir)).expect("journal");
        let projector = Projector::new();
        let (b, attempt, operation, invocation) = busy_session();
        projector
            .append_events(&journal, &b.session, Seq::ZERO, &b.events)
            .expect("append");
        let writer = Connection::open(db(&dir)).expect("conn");
        let before = dump(&writer);
        let events_before = journal.read(&b.session, Seq::ZERO).expect("read");

        // A read-only, query-only connection: any write would fail. No
        // projector, reducer, or journal object is involved in reading.
        let conn = open_read_only(&db(&dir), &StoreOptions::default()).expect("reader");
        let view = Projections::new(&conn).expect("projections");
        let session = &b.session;
        let revision = b.state.head_revision_id.expect("a revision");
        let scope = b.state.attempts.get(attempt).expect("attempt").scope_id;
        view.head(session).expect("head");
        view.journal_head(session).expect("journal head");
        view.is_current(session).expect("current");
        view.revision(session, revision).expect("revision");
        view.revisions(session).expect("revisions");
        view.scope(session, scope).expect("scope");
        view.scopes(session).expect("scopes");
        view.attempt(session, attempt).expect("attempt");
        view.attempts(session).expect("attempts");
        view.attempts_of_scope(session, scope).expect("of scope");
        view.child_attempts(session, attempt).expect("children");
        view.operation(session, operation).expect("operation");
        view.operations(session).expect("operations");
        view.outstanding_operations(session).expect("outstanding");
        view.outstanding_anchored_to(session, attempt)
            .expect("anchored");
        view.invocation(session, invocation).expect("invocation");
        view.invocations(session).expect("invocations");
        assert_eq!(conn.total_changes(), 0);
        assert!(conn.execute("DELETE FROM projection_scopes", []).is_err());

        assert_eq!(dump(&writer), before);
        assert_eq!(
            journal.read(&b.session, Seq::ZERO).expect("read"),
            events_before
        );
        assert_eq!(
            view.scope(session, scope).expect("scope"),
            b.state.scopes.get(scope).cloned()
        );
    }

    #[test]
    fn a_database_without_projections_is_reported() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let journal = SqliteJournal::open(&db(&dir)).expect("journal");
        let (b, ..) = busy_session();
        journal
            .append_events(&b.session, Seq::ZERO, &b.events)
            .expect("plain append");
        let conn = open_read_only(&db(&dir), &StoreOptions::default()).expect("reader");
        assert!(matches!(
            Projections::new(&conn),
            Err(ProjectionError::Version { found: None, .. })
        ));
    }

    #[test]
    fn raw_events_are_kept_and_advance_the_frontier() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let journal = SqliteJournal::open(&db(&dir)).expect("journal");
        let projector = Projector::new();
        let mut b = Builder::new();
        b.future_event();
        projector
            .append_events(&journal, &b.session, Seq::ZERO, &b.events)
            .expect("append");
        let stored = journal.read_events(&b.session, Seq::ZERO).expect("read");
        assert_eq!(stored, b.events);
        let conn = open_read_only(&db(&dir), &StoreOptions::default()).expect("reader");
        assert_matches_state(&conn, &b.session, &b.state);
    }

    #[test]
    fn works_through_the_project_layout() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let store = ProjectStore::open(
            dir.path().join("project"),
            std::sync::Arc::new(crate::catalog::EnvelopeOnly),
        )
        .expect("store");
        let projector = Projector::new();
        let (b, ..) = busy_session();
        projector
            .append_events(&store, &b.session, Seq::ZERO, &b.events)
            .expect("append");
        let conn = open_read_only(&store.session_path(&b.session), &StoreOptions::default())
            .expect("reader");
        assert_matches_state(&conn, &b.session, &b.state);
        assert_eq!(
            store.catalog().indexed_head(&b.session).expect("catalog"),
            b.head()
        );
    }

    /// How a generated batch is appended.
    #[derive(Debug, Clone, Copy)]
    enum Via {
        /// Through the long-lived projector.
        Projector,
        /// Through a fresh projector, as after a restart.
        Restarted,
        /// Straight to the journal, without projecting.
        Unprojected,
    }

    fn via() -> impl Strategy<Value = Via> {
        prop_oneof![
            6 => Just(Via::Projector),
            1 => Just(Via::Restarted),
            1 => Just(Via::Unprojected),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        /// Incremental projections equal a full rebuild, whatever the
        /// batches, restarts, and unprojected writers along the way.
        #[test]
        fn incremental_projections_equal_a_full_rebuild(
            steps in prop::collection::vec((any::<u8>(), any::<u8>(), 1usize..4, via()), 1..40),
        ) {
            let mut b = Builder::new();
            let mut batches = vec![(b.events.len(), Via::Projector)];
            for (action, pick, every, how) in &steps {
                b.step(*action, *pick);
                if usize::from(*pick) % every == 0 {
                    batches.push((b.events.len(), *how));
                }
            }
            batches.push((b.events.len(), Via::Projector));

            let journal = SqliteJournal::open_in_memory().expect("journal");
            let mut projector = Projector::new();
            let mut from = 0;
            for (to, how) in batches {
                if to == from {
                    continue;
                }
                let head = Seq::new(u64::try_from(from).expect("fits"));
                let batch = &b.events[from..to];
                match how {
                    Via::Projector => {
                        projector.append_events(&journal, &b.session, head, batch).expect("append");
                    }
                    Via::Restarted => {
                        projector = Projector::new();
                        projector.append_events(&journal, &b.session, head, batch).expect("append");
                    }
                    Via::Unprojected => {
                        journal.append_events(&b.session, head, batch).expect("plain append");
                    }
                }
                from = to;
            }
            projector.catch_up(&journal, &b.session).expect("catch up");
            let incremental = dump_through(&journal, &b.session);

            // A rebuild in place, and a projection of the whole journal at
            // once into a fresh database, reach the same rows.
            projector.rebuild(&journal, &b.session).expect("rebuild");
            prop_assert_eq!(&dump_through(&journal, &b.session), &incremental);
            let fresh = SqliteJournal::open_in_memory().expect("journal");
            Projector::new()
                .append_events(&fresh, &b.session, Seq::ZERO, &b.events)
                .expect("append all");
            prop_assert_eq!(&dump_through(&fresh, &b.session), &incremental);
            prop_assert_eq!(projector.cached_state(&b.session), Some(b.state.clone()));
        }
    }
}
