//! The project catalog: a derived index of a project's sessions and the links
//! between them (spec 3.7).
//!
//! Owned by #355: Storage layout: a journal per session, a catalog and object
//! store per project.
//!
//! Each session records its own facts and links as events in its own journal.
//! The catalog indexes them so that two questions need no scan of session
//! files: "where is session X", which resolving an `EventRef` needs, and
//! "which sessions reference this one", which retention needs (spec 16.3).
//!
//! The catalog is a projection, never a second authority. Every row can be
//! rebuilt by reading the session journals ([`Catalog::rebuild`]), and an
//! incremental update ([`Catalog::catch_up`]) reaches the same rows as a
//! rebuild. Each session's row records the last sequence number indexed, so
//! the catalog can lag its journals and catch up later. It never commits in
//! the same transaction as a session's append, so no operation needs a
//! transaction across two databases.
//!
//! Event payloads are opaque to the store. A [`CatalogIndexer`] reads the
//! facts the catalog needs ([`CatalogFact`]) out of each event. The times and
//! heads come from the envelope, so [`EnvelopeOnly`] still gives every
//! session's file, head, creation and last use. [`ModelIndexer`] reads the
//! data model's events (spec 3.8, 14.2, 16.3), and is from #365.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior,
};
use verona_model::apply::Payload;
use verona_model::event::JournalEvent;
#[cfg(test)]
use verona_model::event::RawEvent;
use verona_model::id::{EventId, SessionId};
use verona_model::refs::{ActorRef, EventRef, Timestamp};
use verona_model::state::SessionStatus;
use verona_types::error::ForeignError;

use crate::journal::{
    Journal, JournalError, NegativeSeq, Seq, SqlText, StoredEvent, UnstorableSeq, seq_from_sql,
    seq_to_sql,
};
use crate::schema::{self, SchemaError, StoreOptions};

/// The SQL of the catalog's schema migrations, in the order they apply.
/// Append new migrations to the end. Never edit or reorder one that has
/// shipped.
const MIGRATIONS: &[&str] = &[include_str!("../migrations/catalog/0001_catalog.sql")];

/// How one session relates to another, as an event in the first session's
/// journal records it (spec 3.7, 14.2, 16.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LinkKind {
    /// This session continues the other one, as a handoff successor
    /// (`session.continued_from`).
    ContinuedFrom,
    /// This session is a child of the other one, which created it.
    ChildOf,
    /// This session created the other one as its child.
    ParentOf,
    /// This session sent the other one a message.
    MessageSent,
    /// This session received a message from the other one.
    MessageReceived,
    /// An entry or outcome in this session cites the other session's events
    /// or objects.
    Cites,
}

impl LinkKind {
    /// Every kind, in a stable order.
    pub const ALL: [Self; 6] = [
        Self::ContinuedFrom,
        Self::ChildOf,
        Self::ParentOf,
        Self::MessageSent,
        Self::MessageReceived,
        Self::Cites,
    ];

    /// The name the catalog stores.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ContinuedFrom => "continued_from",
            Self::ChildOf => "child_of",
            Self::ParentOf => "parent_of",
            Self::MessageSent => "message_sent",
            Self::MessageReceived => "message_received",
            Self::Cites => "cites",
        }
    }
}

impl fmt::Display for LinkKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The error from parsing an unknown [`LinkKind`] name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown session link kind {0:?}")]
pub struct UnknownLinkKind(String);

impl FromStr for LinkKind {
    type Err = UnknownLinkKind;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == s)
            .ok_or_else(|| UnknownLinkKind(s.to_owned()))
    }
}

/// A fact about a session that one of its events records.
///
/// When several events set the same field, the latest one wins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogFact {
    /// The session's status (spec 3.8).
    Status(SessionStatus),
    /// The session's title.
    Title(String),
    /// The session's working directory, as it was recorded.
    WorkingDir(String),
    /// The latest project assignment supplies no working directory.
    ClearWorkingDir,
    /// A link from this session to another.
    Link {
        /// How this session relates to the other.
        kind: LinkKind,
        /// The other session.
        to: SessionId,
    },
}

/// The error an indexer returns for an event it cannot read.
pub type IndexError = Box<dyn std::error::Error + Send + Sync>;

/// Reads the facts the catalog indexes out of journal events.
///
/// The journal does not interpret payloads, and neither does the catalog: an
/// indexer that knows the data model's event encoding supplies the facts.
/// An indexer must be a pure function of the event, so that a rebuild gives
/// the same catalog as the incremental updates did.
pub trait CatalogIndexer: Send + Sync {
    /// The facts `event` records, in order. Most events record none.
    ///
    /// # Errors
    ///
    /// Returns an error if the event's payload cannot be decoded. The
    /// catalog update that read it rolls back.
    fn facts(&self, event: &StoredEvent) -> Result<Vec<CatalogFact>, IndexError>;
}

impl<F> CatalogIndexer for F
where
    F: Fn(&StoredEvent) -> Result<Vec<CatalogFact>, IndexError> + Send + Sync,
{
    fn facts(&self, event: &StoredEvent) -> Result<Vec<CatalogFact>, IndexError> {
        self(event)
    }
}

/// An indexer that reads no payloads. The catalog still records each
/// session's file, head, creation and last use, which the envelope carries.
#[derive(Debug, Clone, Copy, Default)]
pub struct EnvelopeOnly;

impl CatalogIndexer for EnvelopeOnly {
    fn facts(&self, _event: &StoredEvent) -> Result<Vec<CatalogFact>, IndexError> {
        Ok(Vec::new())
    }
}

/// The indexer for the data model's events.
///
/// It reads each row in its stored form (spec 3.2) and records:
///
/// - status from `session.created` and `session.resumed` (`active`) and
///   `session.sealed` (`sealed`), as spec 3.8 derives it;
/// - the title from `session.renamed`, and the working directory from
///   the latest `session.project_assigned`;
/// - [`LinkKind::ContinuedFrom`] from `session.continued_from`;
/// - [`LinkKind::MessageSent`] from `message.sent`, to its target, and
///   [`LinkKind::MessageReceived`] from `message.received`, to the sender:
///   the origin event's session, or `from` when it is a session;
/// - [`LinkKind::ParentOf`] from `session.child_started` and
///   [`LinkKind::ChildOf`] from `session.child_of`;
/// - [`LinkKind::Cites`] for each `caused_by` reference into another
///   session (spec 16.3).
///
/// A kind this version does not read, or one at a newer schema version,
/// records no facts and is not an error, so an older harness can index a
/// newer journal. A corrupt row, or a payload that is invalid for a kind
/// this version reads, is an error.
#[derive(Debug, Clone, Copy, Default)]
pub struct ModelIndexer;

impl CatalogIndexer for ModelIndexer {
    #[expect(
        clippy::match_same_arms,
        reason = "each arm's comment says why its kinds record no facts"
    )]
    fn facts(&self, event: &StoredEvent) -> Result<Vec<CatalogFact>, IndexError> {
        let event = match JournalEvent::<Payload>::from_raw(event.to_raw()?)? {
            JournalEvent::Known(event) => event,
            JournalEvent::Raw(_) => return Ok(Vec::new()),
        };
        let link = |kind, to| CatalogFact::Link { kind, to };
        let mut facts = match event.data {
            Payload::SessionCreated(_) | Payload::SessionResumed(_) => {
                vec![CatalogFact::Status(SessionStatus::Active)]
            }
            Payload::SessionSealed(_) => vec![CatalogFact::Status(SessionStatus::Sealed)],
            Payload::SessionRenamed(renamed) => vec![CatalogFact::Title(renamed.title)],
            // The catalog shows the directory as it was recorded, also if it
            // is not an absolute path here.
            Payload::SessionProjectAssigned(assigned) => vec![
                assigned
                    .working_directory
                    .map_or(CatalogFact::ClearWorkingDir, |dir| {
                        CatalogFact::WorkingDir(dir.as_str().to_owned())
                    }),
            ],
            Payload::SessionChildStarted(child) => {
                vec![link(LinkKind::ParentOf, child.child_session_id)]
            }
            Payload::SessionChildOf(parent) => {
                vec![link(LinkKind::ChildOf, parent.parent_session_id)]
            }
            Payload::SessionContinuedFrom(continued) => {
                vec![link(
                    LinkKind::ContinuedFrom,
                    continued.predecessor_session_id,
                )]
            }
            Payload::MessageSent(sent) => vec![link(LinkKind::MessageSent, sent.target_session_id)],
            Payload::MessageReceived(received) => {
                let sender =
                    received
                        .origin
                        .map(|origin| origin.session_id)
                        .or(match received.from {
                            ActorRef::Session { session_id } => Some(session_id),
                            _ => None,
                        });
                sender
                    .map(|sender| link(LinkKind::MessageReceived, sender))
                    .into_iter()
                    .collect()
            }
            // Every other kind is listed, so a new kind does not compile
            // until it is placed. Each records only the `caused_by`
            // citations that follow.
            //
            // Configuration, policy and live controls say how the session
            // runs, not what it is or what it links to.
            Payload::ConfigApplied(_)
            | Payload::PolicySelected(_)
            | Payload::ControlChanged(_)
            | Payload::GrantGiven(_)
            | Payload::GrantRevoked(_)
            | Payload::CancellationRequested(_) => Vec::new(),
            // A disposition settles a message whose sender `message.received`
            // already linked.
            Payload::MessageDispositionRecorded(_) => Vec::new(),
            // Epochs, snapshots, workspace references, pressure measurements
            // and invocations record the session's own context, workspace and
            // model calls.
            Payload::EpochStarted(_)
            | Payload::SnapshotRecorded(_)
            | Payload::WorkspaceRefRecorded(_)
            | Payload::PressureMeasured(_)
            | Payload::InvocationPrepared(_)
            | Payload::InvocationDispatched(_)
            | Payload::InvocationCompleted(_)
            | Payload::InvocationFailed(_) => Vec::new(),
            // Operations track tool work inside the session. One transferred
            // to another session is linked by the recipient's
            // `operation.adopted`, which cites the donor's event.
            Payload::OperationRequested(_)
            | Payload::OperationStarted(_)
            | Payload::OperationCompleted(_)
            | Payload::OperationFailed(_)
            | Payload::OperationCancellationRequested(_)
            | Payload::OperationCancelled(_)
            | Payload::OperationOutcomeUnknown(_)
            | Payload::OperationTransferred(_)
            | Payload::OperationAdopted(_) => Vec::new(),
            // Scope records carry no session-level facts: proposals,
            // verdicts, signals and transitions change the session's own
            // scopes and context.
            Payload::ProposalRecorded(_)
            | Payload::VerdictRecorded(_)
            | Payload::SignalRaised(_)
            | Payload::SignalResolved(_)
            | Payload::ContextTransitionCommitted(_) => Vec::new(),
            // Notes, learned rules and exports record what the work produced,
            // not facts about the session.
            Payload::NoteRecorded(_)
            | Payload::RuleCandidateRecorded(_)
            | Payload::RulePromoted(_)
            | Payload::ExportRecorded(_) => Vec::new(),
        };
        let mut cited: Vec<SessionId> = Vec::new();
        for EventRef { session_id, .. } in &event.caused_by {
            if *session_id != event.session_id && !cited.contains(session_id) {
                cited.push(*session_id);
            }
        }
        facts.extend(cited.into_iter().map(|to| link(LinkKind::Cites, to)));
        Ok(facts)
    }
}

/// One session as the catalog indexes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    /// The session.
    pub session_id: SessionId,
    /// The session's database, relative to the project directory.
    pub file: PathBuf,
    /// The last sequence number of the session that the catalog has indexed.
    pub head: Seq,
    /// When the session's first event was recorded, if it has one.
    pub created_at: Option<Timestamp>,
    /// When the session's latest event was recorded, if it has one.
    pub last_used_at: Option<Timestamp>,
    /// The latest status the session recorded.
    pub status: Option<SessionStatus>,
    /// The latest title the session recorded.
    pub title: Option<String>,
    /// The latest working directory the session recorded, as its text. It need
    /// not be an absolute path here.
    pub working_dir: Option<String>,
}

/// A link from one session to another, as an event in `from`'s journal
/// records it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionLink {
    /// The session whose journal records the link.
    pub from: SessionId,
    /// The ID of the event that records it, in `from`'s journal.
    pub event_id: EventId,
    /// How `from` relates to `to`.
    pub kind: LinkKind,
    /// The other session. The catalog need not hold it.
    pub to: SessionId,
}

/// A session's journal, as input to [`Catalog::rebuild`].
#[derive(Clone, Copy)]
pub struct CatalogSource<'a> {
    /// The session.
    pub session_id: SessionId,
    /// The session's database, relative to the project directory.
    pub file: &'a Path,
    /// A journal that holds the session.
    pub journal: &'a dyn Journal,
}

impl fmt::Debug for CatalogSource<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CatalogSource")
            .field("session_id", &self.session_id)
            .field("file", &self.file)
            .finish_non_exhaustive()
    }
}

/// An error from the catalog.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    /// A session's journal could not be read.
    #[error(transparent)]
    Journal(#[from] JournalError),

    /// The indexer could not read an event.
    #[error("session {session}, event {seq}: the catalog indexer failed")]
    Index {
        /// The session.
        session: SessionId,
        /// The event's sequence number.
        seq: Seq,
        /// What went wrong.
        #[source]
        source: IndexError,
    },

    /// A journal returned events that do not follow the catalog's head, so
    /// indexing them would leave a gap.
    #[error("session {session}: expected event {expected} next, got {actual}")]
    Gap {
        /// The session.
        session: SessionId,
        /// The sequence number the catalog expected next.
        expected: Seq,
        /// The sequence number it got.
        actual: Seq,
    },

    /// A stored value could not be read back.
    #[error("the catalog holds an unreadable {what}: {value:?}")]
    Corrupt {
        /// Which value.
        what: &'static str,
        /// The value as stored.
        value: String,
    },

    /// The catalog database could not be opened, configured, or migrated.
    #[error(transparent)]
    Schema(#[from] SchemaError),

    /// A catalog migration failed.
    #[error("catalog schema migration failed")]
    Migration(#[source] ForeignError<rusqlite_migration::Error>),

    /// SQLite reported an error.
    #[error("SQLite error in the catalog")]
    Sqlite(#[source] ForeignError<rusqlite::Error>),
}

impl From<rusqlite_migration::Error> for CatalogError {
    fn from(error: rusqlite_migration::Error) -> Self {
        Self::Migration(error.into())
    }
}

impl From<rusqlite::Error> for CatalogError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error.into())
    }
}

/// The catalog database of one project.
///
/// One instance holds one connection and serializes its callers. Several
/// instances, in this process or others, can share a file: every update runs
/// in an immediate transaction and starts from the head it finds there.
///
/// An update that finds another connection writing waits for it, up to the
/// busy timeout, without holding this instance's lock. Reads and other
/// sessions' updates in this process therefore do not queue behind one
/// wait (#793).
pub struct Catalog {
    conn: Mutex<Connection>,
    busy_timeout: Duration,
}

impl fmt::Debug for Catalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Catalog").finish_non_exhaustive()
    }
}

impl Catalog {
    /// Opens (creating if needed) the catalog database at `path`. An error
    /// does not name the file, because a client of `verona serve` sees it.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] if the database cannot be opened, configured,
    /// or migrated.
    pub fn open(path: &Path, options: &StoreOptions) -> Result<Self, CatalogError> {
        Self::prepare(schema::connect(path, OpenFlags::default())?, options)
    }

    /// Opens a private in-memory catalog that disappears when dropped.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] if the database cannot be configured or
    /// migrated.
    pub fn open_in_memory() -> Result<Self, CatalogError> {
        Self::prepare(Connection::open_in_memory()?, &StoreOptions::default())
    }

    fn prepare(mut conn: Connection, options: &StoreOptions) -> Result<Self, CatalogError> {
        schema::configure(&conn, options)?;
        schema::migrate(&mut conn, MIGRATIONS)?;
        Ok(Self {
            conn: Mutex::new(conn),
            busy_timeout: options.busy_timeout,
        })
    }

    /// Locks the connection. Dropping a transaction rolls it back, so a lock
    /// poisoned by a panic is safe to reuse.
    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `write` in an immediate transaction and commits what it wrote.
    ///
    /// SQLite's busy handler would wait for another connection's write
    /// lock while this instance's lock is held. Each attempt here takes the
    /// write lock without waiting instead, and the pause between attempts
    /// releases the instance's lock. The attempts stop at the busy timeout
    /// the connection was configured with.
    #[expect(
        clippy::disallowed_methods,
        reason = "the deadline bounds a real wait, on a blocking thread, for another connection's SQLite lock, as the busy timeout it replaces does"
    )]
    fn update<T>(
        &self,
        write: impl FnOnce(&Transaction<'_>) -> Result<T, CatalogError>,
    ) -> Result<T, CatalogError> {
        let deadline = Instant::now() + self.busy_timeout;
        let mut pause = FIRST_PAUSE;
        loop {
            let mut conn = self.conn();
            conn.busy_timeout(Duration::ZERO)?;
            let error = match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
                Ok(tx) => {
                    tx.busy_timeout(self.busy_timeout)?;
                    let written = write(&tx)?;
                    tx.commit()?;
                    return Ok(written);
                }
                Err(error) => error,
            };
            conn.busy_timeout(self.busy_timeout)?;
            let now = Instant::now();
            if error.sqlite_error_code() != Some(ErrorCode::DatabaseBusy) || now >= deadline {
                return Err(error.into());
            }
            drop(conn);
            std::thread::sleep(pause.min(deadline - now));
            pause = (pause * 2).min(LONGEST_PAUSE);
        }
    }

    /// The session's database, relative to the project directory, if the
    /// catalog holds the session. Reads only the catalog.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] if the catalog cannot be read.
    pub fn locate(&self, session: &SessionId) -> Result<Option<PathBuf>, CatalogError> {
        let file: Option<String> = self
            .conn()
            .prepare_cached("SELECT file FROM sessions WHERE session_id = ?1")?
            .query_row([SqlText(session)], |row| row.get(0))
            .optional()?;
        Ok(file.map(PathBuf::from))
    }

    /// The last sequence number of the session that the catalog has indexed,
    /// or [`Seq::ZERO`] if it holds none.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] if the catalog cannot be read.
    pub fn indexed_head(&self, session: &SessionId) -> Result<Seq, CatalogError> {
        indexed_head(&self.conn(), session)
    }

    /// The session's record, if the catalog holds it.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] if the catalog cannot be read.
    pub fn session(&self, session: &SessionId) -> Result<Option<SessionRecord>, CatalogError> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {SESSION_COLUMNS} FROM sessions WHERE session_id = ?1"
        ))?;
        let row = stmt
            .query_row([SqlText(session)], RawSession::from_row)
            .optional()?;
        row.map(RawSession::into_record).transpose()
    }

    /// Every session the catalog holds, ordered by ID.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] if the catalog cannot be read.
    pub fn sessions(&self) -> Result<Vec<SessionRecord>, CatalogError> {
        Self::read_sessions(&self.conn())
    }

    /// Lists the sessions from an existing catalog connection, including a
    /// read-only one. Reads no journal files and performs no migrations.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] if the catalog cannot be queried or decoded.
    pub fn read_sessions(conn: &Connection) -> Result<Vec<SessionRecord>, CatalogError> {
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT {SESSION_COLUMNS} FROM sessions ORDER BY session_id"
        ))?;
        let rows = stmt.query_map([], RawSession::from_row)?;
        rows.map(|row| row?.into_record()).collect()
    }

    /// Every link the catalog holds, ordered by source session, event, kind
    /// and target.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] if the catalog cannot be read.
    pub fn links(&self) -> Result<Vec<SessionLink>, CatalogError> {
        self.query_links(
            "SELECT from_session, event_id, kind, to_session FROM links
             ORDER BY from_session, event_id, kind, to_session",
            None,
        )
    }

    /// The links that `session`'s journal records.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] if the catalog cannot be read.
    pub fn links_from(&self, session: &SessionId) -> Result<Vec<SessionLink>, CatalogError> {
        self.query_links(
            "SELECT from_session, event_id, kind, to_session FROM links
             WHERE from_session = ?1
             ORDER BY event_id, kind, to_session",
            Some(session),
        )
    }

    /// The links that other sessions record to `session`: the sessions that
    /// reference it, which retention needs (spec 16.3).
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] if the catalog cannot be read.
    pub fn links_to(&self, session: &SessionId) -> Result<Vec<SessionLink>, CatalogError> {
        self.query_links(
            "SELECT from_session, event_id, kind, to_session FROM links
             WHERE to_session = ?1
             ORDER BY from_session, event_id, kind",
            Some(session),
        )
    }

    fn query_links(
        &self,
        sql: &str,
        session: Option<&SessionId>,
    ) -> Result<Vec<SessionLink>, CatalogError> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(sql)?;
        let map = |row: &Row<'_>| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        };
        let rows = match session {
            Some(session) => stmt
                .query_map([SqlText(session)], map)?
                .collect::<Result<Vec<_>, _>>()?,
            None => stmt.query_map([], map)?.collect::<Result<Vec<_>, _>>()?,
        };
        rows.into_iter()
            .map(|(from, event_id, kind, to)| {
                Ok(SessionLink {
                    from: parse_session(from)?,
                    #[expect(
                        clippy::map_err_ignore,
                        reason = "the id's error repeats the stored text, which Corrupt has"
                    )]
                    event_id: event_id.parse().map_err(|_| CatalogError::Corrupt {
                        what: "event ID",
                        value: event_id,
                    })?,
                    kind: kind
                        .parse()
                        .map_err(|UnknownLinkKind(value)| CatalogError::Corrupt {
                            what: "link kind",
                            value,
                        })?,
                    to: parse_session(to)?,
                })
            })
            .collect()
    }

    /// Indexes the session's events after the catalog's head for it, reading
    /// them from `journal`, and returns the new head.
    ///
    /// The journal is read without holding the catalog's lock, so a caller
    /// that holds a session's write transaction and then updates the catalog
    /// cannot deadlock with this. The update then runs in one immediate
    /// transaction that starts from the head it finds, so concurrent callers
    /// never index an event twice. The session's own journal is only read.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] if the journal cannot be read, the indexer
    /// fails, or the catalog cannot be written. Nothing is indexed then.
    pub fn catch_up(
        &self,
        session: &SessionId,
        file: &Path,
        journal: &dyn Journal,
        indexer: &dyn CatalogIndexer,
    ) -> Result<Seq, CatalogError> {
        let mut read_after = self.indexed_head(session)?;
        loop {
            let events = journal.read(session, read_after)?;
            let caught_up = self.update(|tx| {
                let head = indexed_head(tx, session)?;
                if head < read_after {
                    // A rebuild reset the session's row since the read.
                    return Ok(Err(head));
                }
                let fresh: Vec<StoredEvent> = events
                    .into_iter()
                    .filter(|event| event.seq > head)
                    .collect();
                index_events(tx, session, file, head, &fresh, indexer).map(Ok)
            })?;
            match caught_up {
                Ok(head) => return Ok(head),
                // Read again from where the catalog now stands.
                Err(head) => read_after = head,
            }
        }
    }

    /// Replaces everything in the catalog with an index of `sources`, read
    /// from the start of each journal. The journals are read first, without
    /// holding the catalog's lock, and the catalog is then rewritten in one
    /// transaction. If anything fails, the catalog keeps its old contents.
    /// Events appended after the read are picked up by the next
    /// [`Catalog::catch_up`].
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] if a journal cannot be read, the indexer
    /// fails, or the catalog cannot be written.
    pub fn rebuild<'a>(
        &self,
        sources: impl IntoIterator<Item = CatalogSource<'a>>,
        indexer: &dyn CatalogIndexer,
    ) -> Result<(), CatalogError> {
        let read = sources
            .into_iter()
            .map(|source| {
                let events = source.journal.read(&source.session_id, Seq::ZERO)?;
                Ok((source, events))
            })
            .collect::<Result<Vec<_>, CatalogError>>()?;

        self.update(|tx| {
            tx.execute_batch("DELETE FROM links; DELETE FROM sessions;")?;
            for (source, events) in &read {
                index_events(
                    tx,
                    &source.session_id,
                    source.file,
                    Seq::ZERO,
                    events,
                    indexer,
                )?;
            }
            Ok(())
        })
    }
}

/// The first pause while another connection holds the catalog's write lock.
/// Each later pause doubles, up to [`LONGEST_PAUSE`].
const FIRST_PAUSE: Duration = Duration::from_millis(1);

/// The longest pause between attempts to take the catalog's write lock.
const LONGEST_PAUSE: Duration = Duration::from_millis(50);

/// The columns [`RawSession::from_row`] reads, in order.
const SESSION_COLUMNS: &str =
    "session_id, file, head, created_at, last_used_at, status, title, working_dir";

/// A session row as SQLite returns it, before parsing.
struct RawSession {
    session_id: String,
    file: String,
    head: i64,
    created_at: Option<i64>,
    last_used_at: Option<i64>,
    status: Option<String>,
    title: Option<String>,
    working_dir: Option<String>,
}

impl RawSession {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            session_id: row.get(0)?,
            file: row.get(1)?,
            head: row.get(2)?,
            created_at: row.get(3)?,
            last_used_at: row.get(4)?,
            status: row.get(5)?,
            title: row.get(6)?,
            working_dir: row.get(7)?,
        })
    }

    fn into_record(self) -> Result<SessionRecord, CatalogError> {
        Ok(SessionRecord {
            session_id: parse_session(self.session_id)?,
            file: PathBuf::from(self.file),
            head: seq_from_sql(self.head, "head")?,
            created_at: self.created_at.map(Timestamp::from_millis),
            last_used_at: self.last_used_at.map(Timestamp::from_millis),
            status: self.status.map(parse_status).transpose()?,
            title: self.title,
            working_dir: self.working_dir,
        })
    }
}

fn parse_session(value: String) -> Result<SessionId, CatalogError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "the id's error repeats the stored text, which Corrupt has"
    )]
    value.parse().map_err(|_| CatalogError::Corrupt {
        what: "session ID",
        value,
    })
}

fn parse_status(value: String) -> Result<SessionStatus, CatalogError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "the status's error is only the stored text, which Corrupt has"
    )]
    value.parse().map_err(|_| CatalogError::Corrupt {
        what: "status",
        value,
    })
}

impl From<UnstorableSeq> for CatalogError {
    fn from(err: UnstorableSeq) -> Self {
        Self::Journal(err.into())
    }
}

impl From<NegativeSeq> for CatalogError {
    fn from(NegativeSeq { what, value }: NegativeSeq) -> Self {
        Self::Corrupt {
            what,
            value: value.to_string(),
        }
    }
}

fn indexed_head(conn: &Connection, session: &SessionId) -> Result<Seq, CatalogError> {
    let head: Option<i64> = conn
        .prepare_cached("SELECT head FROM sessions WHERE session_id = ?1")?
        .query_row([SqlText(session)], |row| row.get(0))
        .optional()?;
    head.map_or(Ok(Seq::ZERO), |head| Ok(seq_from_sql(head, "head")?))
}

/// Indexes `events`, which must follow `head` with no gap, into the
/// session's row, creating the row if needed. Returns the new head.
fn index_events(
    tx: &Transaction<'_>,
    session: &SessionId,
    file: &Path,
    head: Seq,
    events: &[StoredEvent],
    indexer: &dyn CatalogIndexer,
) -> Result<Seq, CatalogError> {
    let file = file.to_string_lossy();
    tx.prepare_cached(
        "INSERT INTO sessions (session_id, file, head) VALUES (?1, ?2, 0)
         ON CONFLICT (session_id) DO UPDATE SET file = excluded.file",
    )?
    .execute((SqlText(session), file.as_ref()))?;

    let mut next = head;
    for event in events {
        let expected = next
            .next()
            .ok_or(JournalError::OutOfRange("sequence number"))?;
        if event.seq != expected {
            return Err(CatalogError::Gap {
                session: *session,
                expected,
                actual: event.seq,
            });
        }
        next = expected;
        let facts = indexer.facts(event).map_err(|source| CatalogError::Index {
            session: *session,
            seq: event.seq,
            source,
        })?;
        for fact in facts {
            apply_fact(tx, session, &event.id, fact)?;
        }
    }

    if let (Some(first), Some(latest)) = (
        events.first().map(|event| event.recorded_at.as_millis()),
        events.last().map(|event| event.recorded_at.as_millis()),
    ) {
        tx.prepare_cached(
            "UPDATE sessions
             SET head = ?2,
                 created_at = COALESCE(created_at, ?3),
                 last_used_at = ?4
             WHERE session_id = ?1",
        )?
        .execute((SqlText(session), seq_to_sql(next)?, first, latest))?;
    }
    Ok(next)
}

fn apply_fact(
    tx: &Transaction<'_>,
    session: &SessionId,
    event_id: &str,
    fact: CatalogFact,
) -> Result<(), CatalogError> {
    let set = |column: &str, value: Option<&str>| -> Result<(), CatalogError> {
        tx.prepare_cached(&format!(
            "UPDATE sessions SET {column} = ?2 WHERE session_id = ?1"
        ))?
        .execute((SqlText(session), value))?;
        Ok(())
    };
    match fact {
        CatalogFact::Status(status) => set("status", Some(status.as_str())),
        CatalogFact::Title(title) => set("title", Some(&title)),
        CatalogFact::WorkingDir(dir) => set("working_dir", Some(&dir)),
        CatalogFact::ClearWorkingDir => set("working_dir", None),
        CatalogFact::Link { kind, to } => {
            tx.prepare_cached(
                "INSERT OR IGNORE INTO links (from_session, event_id, kind, to_session)
                 VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute((SqlText(session), event_id, kind.as_str(), SqlText(to)))?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{NewEvent, SqliteJournal};
    use verona_model::event::EventKind;
    use verona_model::id::{IdGen, SequentialIdGen};

    /// The test event ID numbered `n`. Each session's events are numbered
    /// from 1.
    fn evt(n: u64) -> EventId {
        format!("evt_{n:032x}").parse().expect("event ID")
    }

    fn event(n: u64, kind: &str, at: i64, payload: &str) -> NewEvent {
        NewEvent {
            id: evt(n),
            kind: EventKind::parse(kind),
            schema_version: 1,
            recorded_at: Timestamp::from_millis(at),
            payload: payload.as_bytes().to_vec(),
        }
    }

    /// Reads `title:<text>` and `link:<session>` payloads.
    fn indexer(event: &StoredEvent) -> Result<Vec<CatalogFact>, IndexError> {
        let payload = std::str::from_utf8(&event.payload)?;
        Ok(match payload.split_once(':') {
            Some(("title", title)) => vec![CatalogFact::Title(title.to_owned())],
            Some(("link", to)) => vec![CatalogFact::Link {
                kind: LinkKind::ContinuedFrom,
                to: to.parse()?,
            }],
            Some(("bad", _)) => return Err("unreadable payload".into()),
            _ => Vec::new(),
        })
    }

    #[test]
    fn link_kinds_round_trip() {
        for kind in LinkKind::ALL {
            assert_eq!(kind.as_str().parse::<LinkKind>(), Ok(kind));
        }
        let unknown = "sibling_of".parse::<LinkKind>().expect_err("unknown kind");
        assert_eq!(
            unknown.to_string(),
            r#"unknown session link kind "sibling_of""#
        );
    }

    #[test]
    fn catch_up_indexes_only_new_events() {
        let ids = SequentialIdGen::new();
        let (a, b): (SessionId, SessionId) = (ids.next_id(), ids.next_id());
        let journal = SqliteJournal::open_in_memory().expect("journal");
        let catalog = Catalog::open_in_memory().expect("catalog");
        let file = Path::new("sessions/a.db");

        journal
            .append(
                &a,
                Seq::ZERO,
                &[event(1, "k", 10, "title:first"), event(2, "k", 30, "")],
            )
            .expect("append");
        let head = catalog
            .catch_up(&a, file, &journal, &indexer)
            .expect("catch up");
        assert_eq!(head, Seq::new(2));

        journal
            .append(
                &a,
                Seq::new(2),
                &[
                    event(3, "k", 20, &format!("link:{b}")),
                    event(4, "k", 40, "title:second"),
                ],
            )
            .expect("append");
        catalog
            .catch_up(&a, file, &journal, &indexer)
            .expect("catch up again");
        // Nothing new: a no-op.
        catalog
            .catch_up(&a, file, &journal, &indexer)
            .expect("catch up idle");

        let record = catalog.session(&a).expect("read").expect("present");
        assert_eq!(
            record,
            SessionRecord {
                session_id: a,
                file: file.to_path_buf(),
                head: Seq::new(4),
                created_at: Some(Timestamp::from_millis(10)),
                last_used_at: Some(Timestamp::from_millis(40)),
                status: None,
                title: Some("second".to_owned()),
                working_dir: None,
            }
        );
        let link = SessionLink {
            from: a,
            event_id: evt(3),
            kind: LinkKind::ContinuedFrom,
            to: b,
        };
        assert_eq!(
            catalog.links_from(&a).expect("from"),
            std::slice::from_ref(&link)
        );
        assert_eq!(catalog.links_to(&b).expect("to"), [link]);
        assert_eq!(catalog.locate(&a).expect("locate"), Some(file.into()));
        assert_eq!(catalog.locate(&b).expect("locate"), None);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test joins the two writers, and recv_timeout bounds its wait for the read"
    )]
    fn an_update_waiting_for_another_connection_leaves_this_catalog_usable() {
        use std::sync::{Arc, mpsc};

        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("catalog.db");
        let patient = StoreOptions {
            busy_timeout: Duration::from_secs(60),
        };
        let catalog = Arc::new(Catalog::open(&path, &patient).expect("catalog"));
        let ids = SequentialIdGen::new();
        let (held, waiting, other): (SessionId, SessionId, SessionId) =
            (ids.next_id(), ids.next_id(), ids.next_id());
        let journal = Arc::new(SqliteJournal::open_in_memory().expect("journal"));
        for session in [held, waiting] {
            journal
                .append(&session, Seq::ZERO, &[event(1, "k", 1, "title:t")])
                .expect("append");
        }

        // Another connection, as another process would, holds the write
        // lock while it indexes `held`.
        let (locked, lock_taken) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let holder = std::thread::spawn({
            let (path, journal) = (path.clone(), Arc::clone(&journal));
            move || {
                let elsewhere = Catalog::open(&path, &StoreOptions::default()).expect("catalog");
                let released = Mutex::new(released);
                let slow = move |_: &StoredEvent| -> Result<Vec<CatalogFact>, IndexError> {
                    locked.send(()).expect("report the held lock");
                    let released = released.lock().expect("release channel");
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "a dropped sender and a wait that is over both release the lock"
                    )]
                    let _ = released.recv_timeout(Duration::from_secs(30));
                    Ok(Vec::new())
                };
                elsewhere.catch_up(&held, Path::new("held.db"), journal.as_ref(), &slow)
            }
        });
        lock_taken
            .recv()
            .expect("the other connection holds the lock");
        let update = std::thread::spawn({
            let (catalog, journal) = (Arc::clone(&catalog), Arc::clone(&journal));
            move || {
                catalog.catch_up(
                    &waiting,
                    Path::new("waiting.db"),
                    journal.as_ref(),
                    &indexer,
                )
            }
        });
        // Give the update time to start waiting.
        std::thread::sleep(Duration::from_millis(100));

        let (read, reading) = mpsc::channel();
        std::thread::spawn({
            let catalog = Arc::clone(&catalog);
            move || read.send(catalog.indexed_head(&other))
        });
        let unindexed = reading
            .recv_timeout(Duration::from_secs(10))
            .expect("a read queued behind the waiting update")
            .expect("read");
        assert_eq!(unindexed, Seq::ZERO);
        assert!(!update.is_finished(), "the update waits for the lock");

        release.send(()).expect("release the lock");
        assert_eq!(holder.join().expect("holder").expect("held"), Seq::new(1));
        assert_eq!(
            update.join().expect("update").expect("waiting"),
            Seq::new(1)
        );
        assert_eq!(catalog.indexed_head(&waiting).expect("head"), Seq::new(1));
    }

    #[test]
    fn an_indexer_failure_indexes_nothing() {
        let a: SessionId = SequentialIdGen::new().next_id();
        let journal = SqliteJournal::open_in_memory().expect("journal");
        let catalog = Catalog::open_in_memory().expect("catalog");
        journal
            .append(
                &a,
                Seq::ZERO,
                &[event(1, "k", 1, "title:t"), event(2, "k", 2, "bad:")],
            )
            .expect("append");
        let err = catalog
            .catch_up(&a, Path::new("a.db"), &journal, &indexer)
            .expect_err("indexer fails");
        assert!(matches!(err, CatalogError::Index { seq, .. } if seq == Seq::new(2)));
        assert_eq!(catalog.session(&a).expect("read"), None);
    }

    #[test]
    fn a_link_with_an_unreadable_event_id_or_kind_is_corrupt() {
        let ids = SequentialIdGen::new();
        let (a, b): (SessionId, SessionId) = (ids.next_id(), ids.next_id());
        let journal = SqliteJournal::open_in_memory().expect("journal");
        let catalog = Catalog::open_in_memory().expect("catalog");
        journal
            .append(&a, Seq::ZERO, &[event(1, "k", 1, &format!("link:{b}"))])
            .expect("append");
        catalog
            .catch_up(&a, Path::new("a.db"), &journal, &indexer)
            .expect("catch up");
        let stored: (String, String, String) = catalog
            .conn()
            .query_row(
                "SELECT from_session, event_id, to_session FROM links",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("link row");
        assert_eq!(stored, (a.to_string(), evt(1).to_string(), b.to_string()));

        for (id, kind, field, invalid) in [
            ("e1", "continued_from", "event ID", "e1"),
            (stored.1.as_str(), "sibling_of", "link kind", "sibling_of"),
        ] {
            catalog
                .conn()
                .execute("UPDATE links SET event_id = ?1, kind = ?2", [id, kind])
                .expect("damage the link");
            for read in [
                catalog.links(),
                catalog.links_from(&a),
                catalog.links_to(&b),
            ] {
                assert!(
                    matches!(
                        read,
                        Err(CatalogError::Corrupt { what, ref value })
                            if what == field && value == invalid
                    ),
                    "{read:?}"
                );
            }
        }
    }

    #[test]
    fn a_damaged_head_or_status_is_corrupt() {
        let a: SessionId = SequentialIdGen::new().next_id();
        let journal = SqliteJournal::open_in_memory().expect("journal");
        let catalog = Catalog::open_in_memory().expect("catalog");
        journal
            .append(&a, Seq::ZERO, &[event(1, "k", 1, "")])
            .expect("append");
        catalog
            .catch_up(&a, Path::new("a.db"), &journal, &EnvelopeOnly)
            .expect("catch up");

        catalog
            .conn()
            .execute("UPDATE sessions SET status = 'archived'", [])
            .expect("damage the status");
        for read in [catalog.session(&a).map(drop), catalog.sessions().map(drop)] {
            assert!(
                matches!(
                    read,
                    Err(CatalogError::Corrupt { what: "status", ref value }) if value == "archived"
                ),
                "{read:?}"
            );
        }

        // The table's CHECK rules a negative head out, so only a damaged
        // database can hold one.
        let conn = catalog.conn();
        conn.pragma_update(None, "ignore_check_constraints", true)
            .expect("pragma");
        conn.execute("UPDATE sessions SET head = -1, status = 'sealed'", [])
            .expect("damage the head");
        drop(conn);
        for read in [
            catalog.session(&a).map(drop),
            catalog.indexed_head(&a).map(drop),
        ] {
            assert!(
                matches!(
                    read,
                    Err(CatalogError::Corrupt { what: "head", ref value }) if value == "-1"
                ),
                "{read:?}"
            );
        }
    }

    #[test]
    fn rebuild_replaces_everything() {
        let ids = SequentialIdGen::new();
        let (a, stale): (SessionId, SessionId) = (ids.next_id(), ids.next_id());
        let journal = SqliteJournal::open_in_memory().expect("journal");
        let catalog = Catalog::open_in_memory().expect("catalog");
        journal
            .append(&stale, Seq::ZERO, &[event(1, "k", 1, "")])
            .expect("append");
        catalog
            .catch_up(&stale, Path::new("stale.db"), &journal, &EnvelopeOnly)
            .expect("index stale");
        journal
            .append(&a, Seq::ZERO, &[event(1, "k", 5, "title:a")])
            .expect("append");

        catalog
            .rebuild(
                [CatalogSource {
                    session_id: a,
                    file: Path::new("a.db"),
                    journal: &journal,
                }],
                &indexer,
            )
            .expect("rebuild");
        let sessions = catalog.sessions().expect("sessions");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, a);
        assert_eq!(sessions[0].title.as_deref(), Some("a"));
    }

    mod model {
        use serde_json::{Value, json};
        use verona_model::event::EventKind;
        use verona_model::id::{IdGen, MessageId, ObjectRef, SequentialIdGen};

        use super::super::*;
        use crate::journal::SqliteJournal;

        /// Builds a session's journal from `(kind, data)` pairs, stamping
        /// each event with its session and sequence number.
        struct Builder<'a> {
            ids: &'a SequentialIdGen,
            session: SessionId,
            events: Vec<RawEvent>,
        }

        impl<'a> Builder<'a> {
            fn new(ids: &'a SequentialIdGen) -> Self {
                Self {
                    ids,
                    session: ids.next_id(),
                    events: Vec::new(),
                }
            }

            fn push(&mut self, kind: &str, version: u32, data: Value, caused_by: Value) -> EventId {
                let id: EventId = self.ids.next_id();
                let seq = self.events.len() + 1;
                let mut event = json!({
                    "id": id,
                    "session_id": self.session,
                    "seq": seq,
                    "recorded_at": 1_000 + seq,
                    "kind": kind,
                    "schema_version": version,
                    "actor": { "type": "harness" },
                });
                event["caused_by"] = caused_by;
                event["data"] = data;
                self.events
                    .push(serde_json::from_value(event).expect("event"));
                id
            }

            fn event(&mut self, kind: &str, data: Value) -> EventId {
                self.push(kind, 1, data, json!([]))
            }
        }

        fn object() -> String {
            ObjectRef::from(blake3::hash(b"content")).to_string()
        }

        fn link(from: SessionId, event_id: EventId, kind: LinkKind, to: SessionId) -> SessionLink {
            SessionLink {
                from,
                event_id,
                kind,
                to,
            }
        }

        proptest::proptest! {
            // Index both overlapping and fresh batches, with a clock free to
            // move in either direction. A rebuild must agree with the last
            // assignment and timestamp in journal order.
            #[test]
            fn lists_latest_assignment_and_event_time(
                events in proptest::collection::vec((proptest::option::of("[a-z]{1,8}"), proptest::num::i64::ANY), 1..12),
                split in 0usize..12,
            ) {
                let ids = SequentialIdGen::new();
                let mut b = Builder::new(&ids);
                b.event("session.created", json!({}));
                for (dir, time) in &events {
                    b.event("session.project_assigned", json!({
                        "project_id": "p", "basis": "declared", "working_directory": dir
                    }));
                    b.events.last_mut().unwrap().recorded_at = Timestamp::from_millis(*time);
                }
                let journal = SqliteJournal::open_in_memory().unwrap();
                let catalog = Catalog::open_in_memory().unwrap();
                let split = split.min(b.events.len());
                let first = journal.append_events(&b.session, Seq::ZERO, &b.events[..split]).unwrap();
                let file = Path::new("session.db");
                catalog.catch_up(&b.session, file, &journal, &ModelIndexer).unwrap();
                journal.append_events(&b.session, first.head, &b.events[split..]).unwrap();
                catalog.catch_up(&b.session, file, &journal, &ModelIndexer).unwrap();
                let incremental = catalog.session(&b.session).unwrap().unwrap();
                let (dir, time) = events.last().unwrap();
                proptest::prop_assert_eq!(incremental.working_dir.as_ref(), dir.as_ref());
                proptest::prop_assert_eq!(incremental.created_at, Some(Timestamp::from_millis(1001)));
                proptest::prop_assert_eq!(incremental.last_used_at, Some(Timestamp::from_millis(*time)));
                catalog.rebuild([CatalogSource { session_id: b.session, file, journal: &journal }], &ModelIndexer).unwrap();
                proptest::prop_assert_eq!(catalog.session(&b.session).unwrap(), Some(incremental));
            }
        }

        #[test]
        fn indexes_session_facts_and_links() {
            let ids = SequentialIdGen::new();
            let mut a = Builder::new(&ids);
            let [peer, old, child, parent, cited]: [SessionId; 5] =
                std::array::from_fn(|_| ids.next_id());
            let other_event: EventId = ids.next_id();

            a.event("session.created", json!({}));
            a.event(
                "session.project_assigned",
                json!({ "project_id": "p", "basis": "working_directory", "working_directory": "/work" }),
            );
            let cont = a.event(
                "session.continued_from",
                json!({
                    "predecessor_session_id": old,
                    "frontier": { "session_id": old, "event_id": other_event },
                    "handoff_ref": object(),
                }),
            );
            a.event("session.renamed", json!({ "title": "Fix the build" }));
            let sent = a.event(
                "message.sent",
                json!({ "message_id": ids.next_id::<MessageId>(), "target_session_id": peer, "content_ref": object() }),
            );
            let received = a.event(
                "message.received",
                json!({
                    "message_id": ids.next_id::<MessageId>(),
                    "from": { "type": "session", "session_id": peer },
                    "target_session_id": a.session,
                    "content_ref": object(),
                }),
            );
            let child_started = a.event(
                "session.child_started",
                json!({ "child_session_id": child }),
            );
            let child_of = a.event(
                "session.child_of",
                json!({ "parent_session_id": parent, "cause": { "session_id": parent, "event_id": other_event } }),
            );
            let own = a.events[0].id;
            let citing = a.push(
                "session.renamed",
                1,
                json!({ "title": "Cited" }),
                json!([
                    { "session_id": cited, "event_id": other_event },
                    { "session_id": a.session, "event_id": own },
                    { "session_id": cited, "event_id": other_event },
                ]),
            );
            // Kinds and versions this version does not read: no facts.
            a.event("session.archived", json!({ "reason": "idle" }));
            a.push(
                "session.renamed",
                99,
                json!({ "headline": "newer" }),
                json!([]),
            );
            a.push(
                "session.child_of",
                2,
                json!({ "elsewhere": true }),
                json!([]),
            );
            a.event("session.sealed", json!({ "reason": "ended" }));

            let journal = SqliteJournal::open_in_memory().expect("journal");
            let catalog = Catalog::open_in_memory().expect("catalog");
            let file = Path::new("sessions/a.db");
            // Append in two batches, catching up after each.
            for (after, batch) in [(0, &a.events[..5]), (5, &a.events[5..])] {
                journal
                    .append_events(&a.session, Seq::new(after), batch)
                    .expect("append");
                catalog
                    .catch_up(&a.session, file, &journal, &ModelIndexer)
                    .expect("catch up");
            }

            let record = catalog.session(&a.session).expect("read").expect("present");
            assert_eq!(record.status, Some(SessionStatus::Sealed));
            assert_eq!(record.title.as_deref(), Some("Cited"));
            assert_eq!(record.working_dir.as_deref(), Some("/work"));
            assert_eq!(record.head, Seq::new(13));

            let mut expected = vec![
                link(a.session, cont, LinkKind::ContinuedFrom, old),
                link(a.session, sent, LinkKind::MessageSent, peer),
                link(a.session, received, LinkKind::MessageReceived, peer),
                link(a.session, child_started, LinkKind::ParentOf, child),
                link(a.session, child_of, LinkKind::ChildOf, parent),
                link(a.session, citing, LinkKind::Cites, cited),
            ];
            expected.sort();
            assert_eq!(catalog.links_from(&a.session).expect("links"), expected);

            assert_rebuild_matches(&catalog, a.session, file, &journal);
        }

        /// A rebuild gives the same catalog as the incremental updates did.
        fn assert_rebuild_matches(
            catalog: &Catalog,
            session_id: SessionId,
            file: &Path,
            journal: &SqliteJournal,
        ) {
            let sessions = catalog.sessions().expect("sessions");
            let links = catalog.links().expect("links");
            catalog
                .rebuild(
                    [CatalogSource {
                        session_id,
                        file,
                        journal,
                    }],
                    &ModelIndexer,
                )
                .expect("rebuild");
            assert_eq!(catalog.sessions().expect("sessions"), sessions);
            assert_eq!(catalog.links().expect("links"), links);
        }

        #[test]
        fn a_received_message_links_to_its_origin_first() {
            let ids = SequentialIdGen::new();
            let mut a = Builder::new(&ids);
            let (origin, actor): (SessionId, SessionId) = (ids.next_id(), ids.next_id());
            let origin_event: EventId = ids.next_id();
            let with_origin = a.event(
                "message.received",
                json!({
                    "message_id": ids.next_id::<MessageId>(),
                    "from": { "type": "session", "session_id": actor },
                    "target_session_id": a.session,
                    "origin": { "session_id": origin, "event_id": origin_event },
                    "content_ref": object(),
                }),
            );
            // From the user, with no origin: no link.
            a.event(
                "message.received",
                json!({
                    "message_id": ids.next_id::<MessageId>(),
                    "from": { "type": "user" },
                    "target_session_id": a.session,
                    "content_ref": object(),
                }),
            );
            let journal = SqliteJournal::open_in_memory().expect("journal");
            let catalog = Catalog::open_in_memory().expect("catalog");
            journal
                .append_events(&a.session, Seq::ZERO, &a.events)
                .expect("append");
            catalog
                .catch_up(&a.session, Path::new("a.db"), &journal, &ModelIndexer)
                .expect("catch up");
            assert_eq!(
                catalog.links_from(&a.session).expect("links"),
                [link(
                    a.session,
                    with_origin,
                    LinkKind::MessageReceived,
                    origin
                )]
            );
        }

        #[test]
        fn a_corrupt_row_or_bad_payload_is_an_error() {
            let ids = SequentialIdGen::new();
            let mut a = Builder::new(&ids);
            a.event("session.renamed", json!({ "no_title": true }));
            let journal = SqliteJournal::open_in_memory().expect("journal");
            let catalog = Catalog::open_in_memory().expect("catalog");
            journal
                .append_events(&a.session, Seq::ZERO, &a.events)
                .expect("append");
            let err = catalog
                .catch_up(&a.session, Path::new("a.db"), &journal, &ModelIndexer)
                .expect_err("invalid payload for a known kind");
            assert!(matches!(err, CatalogError::Index { .. }));

            // A row whose payload is not the stored event is corrupt.
            let b: SessionId = ids.next_id();
            journal
                .append(
                    &b,
                    Seq::ZERO,
                    &[crate::journal::NewEvent {
                        id: ids.next_id(),
                        kind: EventKind::SessionCreated,
                        schema_version: 1,
                        recorded_at: Timestamp::from_millis(1),
                        payload: b"{}".to_vec(),
                    }],
                )
                .expect("append");
            let err = catalog
                .catch_up(&b, Path::new("b.db"), &journal, &ModelIndexer)
                .expect_err("corrupt row");
            assert!(matches!(err, CatalogError::Index { .. }));
        }
    }
}
