//! The session journal: a durable, ordered, append-only event log per session.
//!
//! Owned by #70: SQLite journal: append-only events with expected-head checks.
//!
//! Each session's events carry a sequence number ([`Seq`]) that counts from 1
//! with no gaps. A session's *head* is the sequence number of its last event,
//! or [`Seq::ZERO`] when it has none. Every append names the head the writer
//! expects, and fails with [`JournalError::HeadMismatch`] unless that is still
//! the head when the append's transaction starts. Of several writers that
//! read the same head, exactly one can extend it.
//!
//! Payloads are opaque bytes. `verona-model` owns the event types and their
//! encoding; the journal stores the envelope fields it needs to order, find,
//! and route events (spec 3.2 and 16.1).
//!
//! [`Journal`] is the interface. [`SqliteJournal`] keeps every session in one
//! SQLite database; another layout, such as one database per session, can
//! implement the same trait.

use std::fmt;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, ErrorCode, Transaction, TransactionBehavior};

use crate::schema::{self, SchemaError, StoreOptions};

/// A position in one session's journal.
///
/// The first event of a session has sequence number 1. [`Seq::ZERO`] is the
/// head of a session with no events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Seq(u64);

impl Seq {
    /// The head of an empty session, before its first event.
    pub const ZERO: Self = Self(0);

    /// Wraps a raw sequence number.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// The raw sequence number.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// The sequence number after this one, or `None` on overflow.
    #[must_use]
    pub const fn next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }
}

impl fmt::Display for Seq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A wall-clock time in whole milliseconds since the Unix epoch, as the
/// journal stores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UnixMillis(pub i64);

impl UnixMillis {
    /// The current wall-clock time.
    ///
    /// A clock set before the epoch gives a negative value, and one beyond
    /// the range of `i64` milliseconds saturates.
    #[must_use]
    pub fn now() -> Self {
        Self::from(SystemTime::now())
    }
}

impl From<SystemTime> for UnixMillis {
    fn from(time: SystemTime) -> Self {
        match time.duration_since(UNIX_EPOCH) {
            Ok(after) => Self(i64::try_from(after.as_millis()).unwrap_or(i64::MAX)),
            Err(before) => Self(
                i64::try_from(before.duration().as_millis()).map_or(i64::MIN, |millis| -millis),
            ),
        }
    }
}

/// An event to append. The journal assigns its sequence number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEvent {
    /// The event's ID, unique within its session.
    pub id: String,
    /// The event kind, such as `scope.enter`.
    pub kind: String,
    /// The version of the payload's schema for this kind.
    pub schema_version: u32,
    /// When the harness recorded the event.
    pub recorded_at: UnixMillis,
    /// The encoded event. The journal does not interpret it.
    pub payload: Vec<u8>,
}

/// An event as the journal holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEvent {
    /// The session the event belongs to.
    pub session: String,
    /// The event's position in its session.
    pub seq: Seq,
    /// The event's ID, unique within its session.
    pub id: String,
    /// The event kind.
    pub kind: String,
    /// The version of the payload's schema for this kind.
    pub schema_version: u32,
    /// When the harness recorded the event.
    pub recorded_at: UnixMillis,
    /// The encoded event.
    pub payload: Vec<u8>,
}

/// What a successful append changed.
///
/// The appended events have sequence numbers `previous_head + 1` through
/// `head`. When nothing was appended, the two are equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Appended {
    /// The session's head before the append, which matched the expected head.
    pub previous_head: Seq,
    /// The session's head after the append.
    pub head: Seq,
}

/// Statements to run inside an append's transaction, after its events are
/// inserted and before it commits.
///
/// The closure receives the transaction and the events as stored, with their
/// sequence numbers. If it returns an error, the whole append rolls back,
/// events included. It must not commit or roll back the transaction itself.
/// The journal's own triggers stop it from changing or removing events.
pub type WithinAppend<'a> =
    dyn FnMut(&Transaction<'_>, &[StoredEvent]) -> Result<(), JournalError> + 'a;

/// An error from the journal.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum JournalError {
    /// The session's head was not the one the writer expected, so nothing was
    /// appended. Read the events after `expected`, then decide again.
    #[error("session {session}: expected head {expected}, but the head is {actual}")]
    HeadMismatch {
        /// The session.
        session: String,
        /// The head the writer expected.
        expected: Seq,
        /// The session's head when the append started.
        actual: Seq,
    },

    /// An appended event reused an ID already in its session, or repeated
    /// within the same append. Nothing was appended.
    #[error("session {session}: event ID {id} is already in the journal")]
    DuplicateEventId {
        /// The session.
        session: String,
        /// The repeated event ID.
        id: String,
    },

    /// A sequence number or schema version does not fit the journal's
    /// storage, or a stored value is outside its range.
    #[error("{0} is out of range")]
    OutOfRange(&'static str),

    /// Statements run inside an append failed for a reason of the caller's.
    #[error("statements inside the append failed: {0}")]
    Within(#[source] Box<dyn std::error::Error + Send + Sync>),

    /// The database could not be opened, configured, or migrated.
    #[error(transparent)]
    Schema(#[from] SchemaError),

    /// SQLite reported an error.
    #[error("SQLite error in the journal: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

/// A durable, ordered, append-only event log per session.
///
/// Implementations must make each append atomic: either every event in it,
/// together with any statements run inside it, is recorded, or none is.
pub trait Journal: Send + Sync {
    /// The session's head: the sequence number of its last event, or
    /// [`Seq::ZERO`] if it has none.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if the journal cannot be read.
    fn head(&self, session: &str) -> Result<Seq, JournalError>;

    /// The session's events after `after`, in sequence order.
    ///
    /// Pass [`Seq::ZERO`] to read the whole session, or a previously seen
    /// head to read only what came since.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if the journal cannot be read.
    fn read(&self, session: &str, after: Seq) -> Result<Vec<StoredEvent>, JournalError>;

    /// Appends `events` to the session in one transaction, if its head is
    /// still `expected_head`.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::HeadMismatch`] if the head has moved, and
    /// [`JournalError::DuplicateEventId`] if an event ID repeats. In either
    /// case, and on any other error, nothing is appended.
    fn append(
        &self,
        session: &str,
        expected_head: Seq,
        events: &[NewEvent],
    ) -> Result<Appended, JournalError> {
        self.append_with(session, expected_head, events, &mut |_, _| Ok(()))
    }

    /// Like [`Journal::append`], and runs `within` in the same transaction
    /// after inserting the events, so that projections commit with the events
    /// that define them.
    ///
    /// # Errors
    ///
    /// As for [`Journal::append`], plus any error `within` returns. In every
    /// case nothing is appended and nothing `within` did is kept.
    fn append_with(
        &self,
        session: &str,
        expected_head: Seq,
        events: &[NewEvent],
        within: &mut WithinAppend<'_>,
    ) -> Result<Appended, JournalError>;
}

/// A [`Journal`] that keeps every session in one SQLite database.
///
/// One instance holds one connection and serializes its callers. Several
/// instances, in this process or others, can share a database file: SQLite's
/// write lock and each append's head check keep them consistent.
pub struct SqliteJournal {
    conn: Mutex<Connection>,
}

impl fmt::Debug for SqliteJournal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteJournal").finish_non_exhaustive()
    }
}

impl SqliteJournal {
    /// Opens (creating if needed) the journal database at `path`, with
    /// default options.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::Schema`] if the database cannot be opened,
    /// configured, or migrated.
    pub fn open(path: &Path) -> Result<Self, JournalError> {
        Self::open_with(path, &StoreOptions::default())
    }

    /// Opens (creating if needed) the journal database at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::Schema`] if the database cannot be opened,
    /// configured, or migrated.
    pub fn open_with(path: &Path, options: &StoreOptions) -> Result<Self, JournalError> {
        Ok(Self::from_prepared(schema::open(path, options)?))
    }

    /// Opens a private in-memory journal that disappears when dropped.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::Schema`] if the database cannot be configured
    /// or migrated.
    pub fn open_in_memory() -> Result<Self, JournalError> {
        Ok(Self::from_prepared(schema::open_in_memory(
            &StoreOptions::default(),
        )?))
    }

    /// Wraps an existing connection, preparing it with [`schema::prepare`].
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::Schema`] if the database cannot be configured
    /// or migrated.
    pub fn from_connection(
        mut conn: Connection,
        options: &StoreOptions,
    ) -> Result<Self, JournalError> {
        schema::prepare(&mut conn, options)?;
        Ok(Self::from_prepared(conn))
    }

    fn from_prepared(conn: Connection) -> Self {
        Self {
            conn: Mutex::new(conn),
        }
    }

    /// Locks the connection. A caller that panicked while holding the lock
    /// cannot have left a transaction open, because dropping a transaction
    /// rolls it back, so a poisoned lock is safe to reuse.
    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Journal for SqliteJournal {
    fn head(&self, session: &str) -> Result<Seq, JournalError> {
        head_of(&self.conn(), session)
    }

    fn read(&self, session: &str, after: Seq) -> Result<Vec<StoredEvent>, JournalError> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT seq, event_id, kind, schema_version, recorded_at, payload
             FROM events
             WHERE session_id = ?1 AND seq > ?2
             ORDER BY seq",
        )?;
        let rows = stmt.query_map((session, to_sql_seq(after)?), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Vec<u8>>(5)?,
            ))
        })?;
        rows.map(|row| {
            let (seq, id, kind, schema_version, recorded_at, payload) = row?;
            Ok(StoredEvent {
                session: session.to_owned(),
                seq: from_sql_seq(seq)?,
                id,
                kind,
                schema_version: u32::try_from(schema_version)
                    .map_err(|_| JournalError::OutOfRange("stored schema version"))?,
                recorded_at: UnixMillis(recorded_at),
                payload,
            })
        })
        .collect()
    }

    fn append_with(
        &self,
        session: &str,
        expected_head: Seq,
        events: &[NewEvent],
        within: &mut WithinAppend<'_>,
    ) -> Result<Appended, JournalError> {
        let mut conn = self.conn();
        // IMMEDIATE takes the write lock before reading the head, so no other
        // connection can append between the check and the insert. A plain
        // deferred transaction could read a stale head and then fail to
        // upgrade its lock.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let actual = head_of(&tx, session)?;
        if actual != expected_head {
            return Err(JournalError::HeadMismatch {
                session: session.to_owned(),
                expected: expected_head,
                actual,
            });
        }

        let mut stored = Vec::with_capacity(events.len());
        let mut head = actual;
        {
            let mut insert = tx.prepare_cached(
                "INSERT INTO events
                     (session_id, seq, event_id, kind, schema_version, recorded_at, payload)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for event in events {
                head = head
                    .next()
                    .ok_or(JournalError::OutOfRange("sequence number"))?;
                let inserted = insert.execute((
                    session,
                    to_sql_seq(head)?,
                    &event.id,
                    &event.kind,
                    i64::from(event.schema_version),
                    event.recorded_at.0,
                    &event.payload,
                ));
                match inserted {
                    Ok(_) => {}
                    Err(err) if is_constraint_violation(&err) => {
                        // The head check rules out a clash on (session, seq),
                        // so the clash is on the event ID.
                        return Err(JournalError::DuplicateEventId {
                            session: session.to_owned(),
                            id: event.id.clone(),
                        });
                    }
                    Err(err) => return Err(err.into()),
                }
                stored.push(StoredEvent {
                    session: session.to_owned(),
                    seq: head,
                    id: event.id.clone(),
                    kind: event.kind.clone(),
                    schema_version: event.schema_version,
                    recorded_at: event.recorded_at,
                    payload: event.payload.clone(),
                });
            }
        }

        within(&tx, &stored)?;
        tx.commit()?;
        Ok(Appended {
            previous_head: actual,
            head,
        })
    }
}

/// The session's head as seen by `conn`.
fn head_of(conn: &Connection, session: &str) -> Result<Seq, JournalError> {
    let max: Option<i64> = conn
        .prepare_cached("SELECT MAX(seq) FROM events WHERE session_id = ?1")?
        .query_row([session], |row| row.get(0))?;
    max.map_or(Ok(Seq::ZERO), from_sql_seq)
}

fn to_sql_seq(seq: Seq) -> Result<i64, JournalError> {
    i64::try_from(seq.get()).map_err(|_| JournalError::OutOfRange("sequence number"))
}

fn from_sql_seq(value: i64) -> Result<Seq, JournalError> {
    u64::try_from(value)
        .map(Seq::new)
        .map_err(|_| JournalError::OutOfRange("stored sequence number"))
}

fn is_constraint_violation(err: &rusqlite::Error) -> bool {
    err.sqlite_error_code() == Some(ErrorCode::ConstraintViolation)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;

    use super::*;

    /// A directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let unique = format!(
                "verona-store-journal-{}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed),
                UnixMillis::now().0,
            );
            let path = std::env::temp_dir().join(unique);
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn db(&self) -> PathBuf {
            self.0.join("journal.sqlite")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn event(id: &str) -> NewEvent {
        NewEvent {
            id: id.to_owned(),
            kind: "test.event".to_owned(),
            schema_version: 1,
            recorded_at: UnixMillis(1_765_000_000_000),
            payload: id.as_bytes().to_vec(),
        }
    }

    fn ids(events: &[StoredEvent]) -> Vec<&str> {
        events.iter().map(|event| event.id.as_str()).collect()
    }

    #[test]
    fn empty_session_has_zero_head_and_no_events() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        assert_eq!(journal.head("s").expect("head"), Seq::ZERO);
        assert_eq!(journal.read("s", Seq::ZERO).expect("read"), Vec::new());
    }

    #[test]
    fn append_assigns_consecutive_seqs_and_reads_in_order() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        let first = journal
            .append("s", Seq::ZERO, &[event("a"), event("b")])
            .expect("first append");
        assert_eq!(
            first,
            Appended {
                previous_head: Seq::ZERO,
                head: Seq::new(2),
            }
        );
        let second = journal
            .append("s", Seq::new(2), &[event("c")])
            .expect("second append");
        assert_eq!(second.head, Seq::new(3));
        assert_eq!(journal.head("s").expect("head"), Seq::new(3));

        let all = journal.read("s", Seq::ZERO).expect("read");
        assert_eq!(ids(&all), ["a", "b", "c"]);
        let seqs: Vec<u64> = all.iter().map(|event| event.seq.get()).collect();
        assert_eq!(seqs, [1, 2, 3]);
        assert_eq!(
            all[0],
            StoredEvent {
                session: "s".to_owned(),
                seq: Seq::new(1),
                id: "a".to_owned(),
                kind: "test.event".to_owned(),
                schema_version: 1,
                recorded_at: UnixMillis(1_765_000_000_000),
                payload: b"a".to_vec(),
            }
        );

        let tail = journal.read("s", Seq::new(1)).expect("read tail");
        assert_eq!(ids(&tail), ["b", "c"]);
        assert_eq!(
            journal.read("s", Seq::new(3)).expect("read past head"),
            Vec::new()
        );
    }

    #[test]
    fn sessions_are_independent() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        journal.append("s1", Seq::ZERO, &[event("a")]).expect("s1");
        journal.append("s2", Seq::ZERO, &[event("a")]).expect("s2");
        journal
            .append("s2", Seq::new(1), &[event("b")])
            .expect("s2 again");
        assert_eq!(journal.head("s1").expect("head"), Seq::new(1));
        assert_eq!(journal.head("s2").expect("head"), Seq::new(2));
        assert_eq!(ids(&journal.read("s1", Seq::ZERO).expect("read")), ["a"]);
    }

    #[test]
    fn head_mismatch_is_rejected_and_appends_nothing() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        journal
            .append("s", Seq::ZERO, &[event("a")])
            .expect("append");

        for stale in [Seq::ZERO, Seq::new(2)] {
            let err = journal
                .append("s", stale, &[event("b")])
                .expect_err("stale head");
            match err {
                JournalError::HeadMismatch {
                    session,
                    expected,
                    actual,
                } => {
                    assert_eq!(session, "s");
                    assert_eq!(expected, stale);
                    assert_eq!(actual, Seq::new(1));
                }
                other => panic!("expected a head mismatch, got {other}"),
            }
        }
        assert_eq!(ids(&journal.read("s", Seq::ZERO).expect("read")), ["a"]);
    }

    #[test]
    fn empty_append_checks_the_head() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        let appended = journal.append("s", Seq::ZERO, &[]).expect("empty append");
        assert_eq!(appended.previous_head, appended.head);
        assert!(matches!(
            journal.append("s", Seq::new(1), &[]),
            Err(JournalError::HeadMismatch { .. })
        ));
    }

    #[test]
    fn duplicate_event_id_rolls_back_the_whole_append() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        journal
            .append("s", Seq::ZERO, &[event("a")])
            .expect("append");

        let err = journal
            .append("s", Seq::new(1), &[event("b"), event("a")])
            .expect_err("duplicate across appends");
        assert!(matches!(err, JournalError::DuplicateEventId { ref id, .. } if id == "a"));

        let err = journal
            .append("s", Seq::new(1), &[event("c"), event("c")])
            .expect_err("duplicate within an append");
        assert!(matches!(err, JournalError::DuplicateEventId { ref id, .. } if id == "c"));

        assert_eq!(journal.head("s").expect("head"), Seq::new(1));
        assert_eq!(ids(&journal.read("s", Seq::ZERO).expect("read")), ["a"]);
    }

    /// Creates a side table standing in for a projection.
    fn with_projection_table(journal: &SqliteJournal) {
        journal
            .conn()
            .execute_batch("CREATE TABLE projection (seq INTEGER NOT NULL, id TEXT NOT NULL)")
            .expect("create projection table");
    }

    fn projection_rows(journal: &SqliteJournal) -> i64 {
        journal
            .conn()
            .query_row("SELECT COUNT(*) FROM projection", [], |row| row.get(0))
            .expect("count projection rows")
    }

    fn project(tx: &Transaction<'_>, stored: &[StoredEvent]) -> Result<(), JournalError> {
        for event in stored {
            tx.execute(
                "INSERT INTO projection (seq, id) VALUES (?1, ?2)",
                (to_sql_seq(event.seq)?, &event.id),
            )?;
        }
        Ok(())
    }

    #[test]
    fn append_with_commits_statements_with_the_events() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        with_projection_table(&journal);

        let mut seen = Vec::new();
        journal
            .append_with(
                "s",
                Seq::ZERO,
                &[event("a"), event("b")],
                &mut |tx, stored| {
                    seen.extend(stored.iter().map(|event| event.seq));
                    project(tx, stored)
                },
            )
            .expect("append_with");

        assert_eq!(seen, [Seq::new(1), Seq::new(2)]);
        assert_eq!(projection_rows(&journal), 2);
        assert_eq!(journal.head("s").expect("head"), Seq::new(2));
    }

    #[test]
    fn failed_statements_leave_nothing_behind() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        with_projection_table(&journal);

        let err = journal
            .append_with("s", Seq::ZERO, &[event("a")], &mut |tx, stored| {
                project(tx, stored)?;
                Err(JournalError::Within("projection rejected the event".into()))
            })
            .expect_err("caller error");
        assert!(matches!(err, JournalError::Within(_)));

        assert_eq!(journal.head("s").expect("head"), Seq::ZERO);
        assert_eq!(journal.read("s", Seq::ZERO).expect("read"), Vec::new());
        assert_eq!(projection_rows(&journal), 0);
    }

    #[test]
    fn a_panic_inside_the_append_leaves_nothing_behind() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        with_projection_table(&journal);

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            journal.append_with("s", Seq::ZERO, &[event("a")], &mut |tx, stored| {
                project(tx, stored)?;
                panic!("projection code panicked");
            })
        }));
        assert!(unwound.is_err());

        // The lock is poisoned, but the transaction was rolled back on drop,
        // so the journal is consistent and still usable.
        assert_eq!(journal.head("s").expect("head"), Seq::ZERO);
        assert_eq!(projection_rows(&journal), 0);
        journal
            .append("s", Seq::ZERO, &[event("a")])
            .expect("append after the panic");
        assert_eq!(journal.head("s").expect("head"), Seq::new(1));
    }

    #[test]
    fn dropped_transaction_on_a_shared_file_leaves_nothing_behind() {
        let dir = TempDir::new();
        let writer = SqliteJournal::open(&dir.db()).expect("open writer");
        let reader = SqliteJournal::open(&dir.db()).expect("open reader");

        let _ = writer.append_with("s", Seq::ZERO, &[event("a")], &mut |_, _| {
            // While the transaction is open, another connection sees nothing.
            assert_eq!(reader.head("s").expect("head"), Seq::ZERO);
            Err(JournalError::Within("abandon".into()))
        });
        drop(writer);

        let reopened = SqliteJournal::open(&dir.db()).expect("reopen");
        assert_eq!(reopened.head("s").expect("head"), Seq::ZERO);
        assert_eq!(reopened.read("s", Seq::ZERO).expect("read"), Vec::new());
    }

    #[test]
    fn recorded_events_cannot_be_changed_inside_an_append() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        journal
            .append("s", Seq::ZERO, &[event("a")])
            .expect("append");

        for statement in [
            "UPDATE events SET payload = x'00'",
            "DELETE FROM events",
            "INSERT OR REPLACE INTO events \
             VALUES ('s', 1, 'z', 'test.event', 1, 0, x'00')",
        ] {
            let err = journal
                .append_with("s", Seq::new(1), &[event("b")], &mut |tx, _| {
                    tx.execute(statement, [])?;
                    Ok(())
                })
                .expect_err("events are append-only");
            assert!(matches!(err, JournalError::Sqlite(_)), "{statement}: {err}");
        }
        let all = journal.read("s", Seq::ZERO).expect("read");
        assert_eq!(ids(&all), ["a"]);
        assert_eq!(all[0].payload, b"a");
    }

    #[test]
    fn events_survive_reopening_the_file() {
        let dir = TempDir::new();
        {
            let journal = SqliteJournal::open(&dir.db()).expect("open");
            journal
                .append("s", Seq::ZERO, &[event("a"), event("b")])
                .expect("append");
        }
        let journal = SqliteJournal::open(&dir.db()).expect("reopen");
        assert_eq!(journal.head("s").expect("head"), Seq::new(2));
        assert_eq!(
            ids(&journal.read("s", Seq::ZERO).expect("read")),
            ["a", "b"]
        );

        let mode: String = journal
            .conn()
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .expect("journal_mode");
        assert_eq!(mode, "wal");
    }

    /// Runs `rounds` races. In each, every writer reads the same head and then
    /// tries to extend it. Returns how many writers won each round.
    fn race(journals: &[Arc<SqliteJournal>], rounds: u64) -> Vec<usize> {
        let barrier = Arc::new(Barrier::new(journals.len()));
        let handles: Vec<_> = journals
            .iter()
            .enumerate()
            .map(|(writer, journal)| {
                let journal = Arc::clone(journal);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    let mut wins = Vec::new();
                    for round in 0..rounds {
                        let head = Seq::new(round);
                        barrier.wait();
                        let id = format!("round-{round}-writer-{writer}");
                        match journal.append("s", head, &[event(&id)]) {
                            Ok(appended) => {
                                assert_eq!(appended.head, Seq::new(round + 1));
                                wins.push(round);
                            }
                            Err(JournalError::HeadMismatch { actual, .. }) => {
                                assert_eq!(actual, Seq::new(round + 1));
                            }
                            Err(other) => panic!("unexpected error: {other}"),
                        }
                        // Everyone finishes the round before the next starts.
                        barrier.wait();
                    }
                    wins
                })
            })
            .collect();

        let mut winners = vec![0; usize::try_from(rounds).expect("rounds fit usize")];
        for handle in handles {
            for round in handle.join().expect("writer thread") {
                winners[usize::try_from(round).expect("round fits usize")] += 1;
            }
        }
        winners
    }

    #[test]
    fn concurrent_writers_on_one_file_exactly_one_wins() {
        let dir = TempDir::new();
        let journals: Vec<_> = (0..4)
            .map(|_| Arc::new(SqliteJournal::open(&dir.db()).expect("open")))
            .collect();
        let winners = race(&journals, 25);
        assert!(winners.iter().all(|&count| count == 1), "{winners:?}");
        assert_eq!(journals[0].head("s").expect("head"), Seq::new(25));
    }

    #[test]
    fn concurrent_writers_on_one_instance_exactly_one_wins() {
        let journal = Arc::new(SqliteJournal::open_in_memory().expect("open"));
        let journals = vec![Arc::clone(&journal); 4];
        let winners = race(&journals, 25);
        assert!(winners.iter().all(|&count| count == 1), "{winners:?}");
        assert_eq!(journal.head("s").expect("head"), Seq::new(25));
    }

    #[test]
    fn journal_is_object_safe() {
        let journal: Box<dyn Journal> = Box::new(SqliteJournal::open_in_memory().expect("open"));
        journal
            .append("s", Seq::ZERO, &[event("a")])
            .expect("append");
        assert_eq!(journal.head("s").expect("head"), Seq::new(1));
    }

    #[test]
    fn unix_millis_from_system_time() {
        let epoch = UnixMillis::from(UNIX_EPOCH);
        assert_eq!(epoch, UnixMillis(0));
        let later = UnixMillis::from(UNIX_EPOCH + std::time::Duration::from_millis(1_500));
        assert_eq!(later, UnixMillis(1_500));
        let earlier = UnixMillis::from(UNIX_EPOCH - std::time::Duration::from_millis(20));
        assert_eq!(earlier, UnixMillis(-20));
    }
}
