//! The session journal: a durable, ordered, append-only event log per session.
//!
//! SQLite journal with expected-head checks (#70) and bounded reads (#661).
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
//! A row's payload is the whole `RawEvent`, envelope and data, as one JSON
//! object, and the columns are an index copied from it (spec 3.2).
//! [`Journal::append_events`] writes model events in that stored form and
//! [`Journal::read_events`] reads them back, treating a column that
//! disagrees with the stored event as a corrupt row. Wiring the stored form
//! in is from #365.
//!
//! [`Journal`] is the interface. [`SqliteJournal`] keeps sessions in one
//! SQLite database. The project layout (`crate::layout`, #355) gives each
//! session a database of its own and routes the same trait to it.

use std::fmt;
use std::io;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use rusqlite::types::ToSqlOutput;
use rusqlite::{Connection, ErrorCode, ToSql, Transaction, TransactionBehavior};
use verona_model::event::{self as model, EventColumns, EventKind, RawEvent, StoredFormError};
use verona_model::id::{EventId, SessionId};
use verona_model::refs::Timestamp;
use verona_types::error::ForeignError;

use crate::schema::{self, SchemaError, StoreOptions};

/// A position in one session's journal, as `verona-model` defines it.
///
/// The first event of a session has sequence number 1. [`Seq::ZERO`] is the
/// head of a session with no events.
pub use verona_model::id::Seq;

/// An event to append. The journal assigns its sequence number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEvent {
    /// The event's ID, unique within its session.
    pub id: EventId,
    /// The event kind, such as `scope.enter`.
    pub kind: EventKind,
    /// The version of the payload's schema for this kind.
    pub schema_version: u32,
    /// When the harness recorded the event. The `recorded_at` column holds
    /// its milliseconds.
    pub recorded_at: Timestamp,
    /// The encoded event. The journal does not interpret it.
    pub payload: Vec<u8>,
}

/// An event as the journal holds it.
///
/// The session is the one the journal was asked for. The ID and kind are
/// the row's text, as stored: [`StoredEvent::columns`] parses them, and
/// reports a row whose ID does not parse as corrupt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEvent {
    /// The session the event belongs to.
    pub session: SessionId,
    /// The event's position in its session.
    pub seq: Seq,
    /// The event's ID, unique within its session, as the row holds it.
    pub id: String,
    /// The event kind, as the row holds it.
    pub kind: String,
    /// The version of the payload's schema for this kind.
    pub schema_version: u32,
    /// When the harness recorded the event. The `recorded_at` column holds
    /// its milliseconds.
    pub recorded_at: Timestamp,
    /// The encoded event.
    pub payload: Vec<u8>,
}

impl NewEvent {
    /// The event to append for a journal row in the model's stored form
    /// (spec 3.2): the columns become the envelope fields the journal
    /// indexes, and the stored event becomes the payload.
    #[must_use]
    pub fn from_stored(row: &model::StoredEvent) -> Self {
        Self {
            id: row.columns.id,
            kind: row.columns.kind.clone(),
            schema_version: row.columns.schema_version,
            recorded_at: row.columns.recorded_at,
            payload: row.bytes.clone(),
        }
    }
}

impl StoredEvent {
    /// The row's index columns, in the model's types.
    ///
    /// The session is already typed: it is the one the row was read for.
    ///
    /// # Errors
    ///
    /// Returns [`StoredFormError::ColumnMismatch`] if the event ID column is
    /// not a valid ID. No stored event can hold such an ID, so the row is
    /// corrupt.
    pub fn columns(&self) -> Result<EventColumns, StoredFormError> {
        #[expect(
            clippy::map_err_ignore,
            reason = "the id's error repeats the text and the form of an id, and ColumnMismatch has both"
        )]
        let id: EventId = self
            .id
            .parse()
            .map_err(|_| StoredFormError::ColumnMismatch {
                column: model::EventColumn::Id,
                in_column: self.id.clone(),
                in_event: String::from("a valid event ID"),
            })?;
        Ok(EventColumns {
            session_id: self.session,
            seq: self.seq,
            id,
            kind: EventKind::parse(&self.kind),
            schema_version: self.schema_version,
            recorded_at: self.recorded_at,
        })
    }

    /// Reads the row as the model's event (spec 3.2): decodes the stored
    /// event from the payload and checks every column against it.
    ///
    /// # Errors
    ///
    /// Returns a [`StoredFormError`] that is a corrupt row
    /// ([`StoredFormError::is_corrupt_row`]) if the payload is not an event
    /// or a column disagrees with it.
    pub fn to_raw(&self) -> Result<RawEvent, StoredFormError> {
        RawEvent::from_stored(&self.columns()?, &self.payload)
    }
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
pub enum JournalError {
    /// The session's head was not the one the writer expected, so nothing was
    /// appended. Read the events after `expected`, then decide again.
    #[error("session {session}: expected head {expected}, but the head is {actual}")]
    HeadMismatch {
        /// The session.
        session: SessionId,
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
        session: SessionId,
        /// The repeated event ID.
        id: EventId,
    },

    /// A sequence number or schema version does not fit the journal's
    /// storage, or a stored value is outside its range.
    #[error("{0} is out of range")]
    OutOfRange(&'static str),

    /// A model event to append names another session, or a sequence number
    /// other than the one the append gives it. The writer knows the sequence
    /// number before the append, because the append names the head it
    /// expects (spec 3.2). Nothing was appended.
    #[error(
        "session {session}: event {id} is stamped {stamped}, but the append would make it {expected}"
    )]
    Misstamped {
        /// The session appended to.
        session: SessionId,
        /// The event's ID.
        id: EventId,
        /// What the append would record, as `<session> #<seq>`.
        expected: String,
        /// What the event says, as `<session> #<seq>`.
        stamped: String,
    },

    /// A model event to append could not be encoded. Nothing was appended.
    #[error("an event could not be encoded")]
    Encode(#[source] serde_json::Error),

    /// A stored row does not read as the model event it should hold: the
    /// payload is not an event, or a column disagrees with it (spec 3.2).
    #[error("session {session}, event {seq}")]
    CorruptRow {
        /// The session.
        session: SessionId,
        /// The row's sequence number.
        seq: Seq,
        /// What is wrong with the row.
        #[source]
        source: StoredFormError,
    },

    /// Statements run inside an append failed for a reason of the caller's.
    #[error("statements inside the append failed")]
    Within(#[source] Box<dyn std::error::Error + Send + Sync>),

    /// The system could not say whether the session has a file. If the file
    /// does not exist, the session was never created, and that is no error.
    #[error("cannot check whether the session's file exists")]
    Check(#[source] io::Error),

    /// The database could not be opened, configured, or migrated.
    #[error(transparent)]
    Schema(#[from] SchemaError),

    /// SQLite reported an error.
    #[error("SQLite error in the journal")]
    Sqlite(#[source] ForeignError<rusqlite::Error>),
}

impl From<rusqlite::Error> for JournalError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error.into())
    }
}

/// A durable, ordered, append-only event log per session.
///
/// Implementations must make each append atomic: either every event in it,
/// together with any statements run inside it, is recorded, or none is.
pub trait Journal: Send + Sync {
    /// The project object store used to materialize full-text archive records.
    /// A journal may hold only the event envelopes.
    fn archive_objects(&self) -> Option<&dyn crate::objects::ObjectStore> {
        None
    }

    /// The session's head: the sequence number of its last event, or
    /// [`Seq::ZERO`] if it has none.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if the journal cannot be read.
    fn head(&self, session: &SessionId) -> Result<Seq, JournalError>;

    /// The session's events after `after`, in sequence order.
    ///
    /// Pass [`Seq::ZERO`] to read the whole session, or a previously seen
    /// head to read only what came since.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] if the journal cannot be read.
    fn read(&self, session: &SessionId, after: Seq) -> Result<Vec<StoredEvent>, JournalError>;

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
        session: &SessionId,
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
        session: &SessionId,
        expected_head: Seq,
        events: &[NewEvent],
        within: &mut WithinAppend<'_>,
    ) -> Result<Appended, JournalError>;

    /// Appends model events in their stored form (spec 3.2): each row's
    /// payload is the whole event, and its columns are copied from it.
    ///
    /// Each event must already carry `session` and the sequence number the
    /// append gives it: `expected_head + 1` for the first, and so on.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::Misstamped`] if an event names another
    /// session or sequence number, [`JournalError::Encode`] if one does not
    /// encode, and otherwise as for [`Journal::append`]. In every case
    /// nothing is appended.
    fn append_events(
        &self,
        session: &SessionId,
        expected_head: Seq,
        events: &[RawEvent],
    ) -> Result<Appended, JournalError> {
        let rows = encode_batch(session, expected_head, events)?;
        self.append(session, expected_head, &rows)
    }

    /// The session's events after `after`, in sequence order, read as model
    /// events from their stored form (spec 3.2).
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::CorruptRow`] if a row's payload is not an
    /// event or a column disagrees with it, and otherwise as for
    /// [`Journal::read`].
    fn read_events(&self, session: &SessionId, after: Seq) -> Result<Vec<RawEvent>, JournalError> {
        decode_rows(self.read(session, after)?)
    }

    /// Reads the stored envelopes in `(after, through]` (spec 16, #661).
    /// Only selected payloads are decoded. The default filters the rows from
    /// [`Self::read`]. SQLite applies both bounds in the query.
    ///
    /// # Errors
    ///
    /// As for [`Self::read_events`], limited to the selected envelopes.
    fn read_events_through(
        &self,
        session: &SessionId,
        after: Seq,
        through: Seq,
    ) -> Result<Vec<RawEvent>, JournalError> {
        let rows = self.read(session, after)?;
        decode_rows(rows.into_iter().take_while(|row| row.seq <= through))
    }
}

/// Check and encode every envelope before either append path opens its
/// transaction. The stamps must match the positions the journal will assign.
pub(crate) fn encode_batch(
    session: &SessionId,
    expected_head: Seq,
    events: &[RawEvent],
) -> Result<Vec<NewEvent>, JournalError> {
    let mut seq = expected_head;
    let mut rows = Vec::with_capacity(events.len());
    for event in events {
        seq = seq
            .next()
            .ok_or(JournalError::OutOfRange("sequence number"))?;
        if event.session_id != *session || event.seq != seq {
            return Err(JournalError::Misstamped {
                session: *session,
                id: event.id,
                expected: format!("{session} #{seq}"),
                stamped: format!("{} #{}", event.session_id, event.seq),
            });
        }
        let row = event.to_stored().map_err(JournalError::Encode)?;
        rows.push(NewEvent::from_stored(&row));
    }
    Ok(rows)
}

fn decode_rows(rows: impl IntoIterator<Item = StoredEvent>) -> Result<Vec<RawEvent>, JournalError> {
    rows.into_iter()
        .map(|row| {
            row.to_raw().map_err(|source| JournalError::CorruptRow {
                session: row.session,
                seq: row.seq,
                source,
            })
        })
        .collect()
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

    /// Reads an existing journal without creating or migrating it. Writes
    /// through this handle are rejected by SQLite.
    ///
    /// # Errors
    ///
    /// Returns an error if the database cannot be opened for reading.
    pub fn open_read_only(path: &Path, options: &StoreOptions) -> Result<Self, JournalError> {
        Ok(Self::from_prepared(schema::open_read_only(path, options)?))
    }

    /// As [`Self::open_read_only`], for a session database that a scan of the
    /// project found. Returns `None` if no session was ever created in it,
    /// for example because the process that was creating one was killed (see
    /// [`crate::schema`]).
    ///
    /// # Errors
    ///
    /// Returns an error if the database cannot be opened for reading or its
    /// schema version cannot be read.
    pub fn open_if_created(
        path: &Path,
        options: &StoreOptions,
    ) -> Result<Option<Self>, JournalError> {
        Ok(schema::open_if_created(path, options)?.map(Self::from_prepared))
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

    /// The session's rows in `(after, through]`, or after `after` when
    /// `through` is `None`.
    fn read_rows(
        &self,
        session: &SessionId,
        after: Seq,
        through: Option<Seq>,
    ) -> Result<Vec<StoredEvent>, JournalError> {
        map_event_rows(
            &self.conn(),
            session,
            after,
            through,
            JournalError::OutOfRange,
            Ok,
        )
    }
}

/// Map the rows in `(after, through]` on the caller's connection. The
/// projector decodes one row at a time inside its transaction while the
/// journal keeps payloads opaque.
pub(crate) fn map_event_rows<T, E>(
    conn: &Connection,
    session: &SessionId,
    after: Seq,
    through: Option<Seq>,
    out_of_range: fn(&'static str) -> E,
    map: impl Fn(StoredEvent) -> Result<T, E>,
) -> Result<Vec<T>, E>
where
    E: From<rusqlite::Error> + From<UnstorableSeq> + From<NegativeSeq>,
{
    let mut stmt = conn.prepare_cached(
        "SELECT seq, event_id, kind, schema_version, recorded_at, payload
         FROM events
         WHERE session_id = ?1 AND seq > ?2 AND seq <= ?3
         ORDER BY seq",
    )?;
    let bounds = (SqlText(session), seq_to_sql(after)?, seq_bound(through));
    let rows = stmt.query_and_then(bounds, |row| {
        let seq = row.get(0)?;
        let id = row.get(1)?;
        let kind = row.get(2)?;
        let schema_version: i64 = row.get(3)?;
        let recorded_at = row.get(4)?;
        let payload = row.get(5)?;
        map(StoredEvent {
            session: *session,
            seq: seq_from_sql(seq, STORED_SEQ)?,
            id,
            kind,
            #[expect(
                clippy::map_err_ignore,
                reason = "the conversion error says only that the number does not fit, which the caller's error says with what it is"
            )]
            schema_version: u32::try_from(schema_version)
                .map_err(|_| out_of_range("stored schema version"))?,
            recorded_at: Timestamp::from_millis(recorded_at),
            payload,
        })
    })?;
    rows.collect()
}

impl Journal for SqliteJournal {
    fn head(&self, session: &SessionId) -> Result<Seq, JournalError> {
        head_of(&self.conn(), session)
    }

    fn read(&self, session: &SessionId, after: Seq) -> Result<Vec<StoredEvent>, JournalError> {
        self.read_rows(session, after, None)
    }

    fn read_events_through(
        &self,
        session: &SessionId,
        after: Seq,
        through: Seq,
    ) -> Result<Vec<RawEvent>, JournalError> {
        decode_rows(self.read_rows(session, after, Some(through))?)
    }

    fn append_with(
        &self,
        session: &SessionId,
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
                session: *session,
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
                    SqlText(session),
                    seq_to_sql(head)?,
                    SqlText(&event.id),
                    event.kind.as_str(),
                    i64::from(event.schema_version),
                    event.recorded_at.as_millis(),
                    &event.payload,
                ));
                match inserted {
                    Ok(_) => {}
                    Err(err) if is_constraint_violation(&err) => {
                        // The head check rules out a clash on (session, seq),
                        // so the clash is on the event ID.
                        return Err(JournalError::DuplicateEventId {
                            session: *session,
                            id: event.id,
                        });
                    }
                    Err(err) => return Err(err.into()),
                }
                stored.push(StoredEvent {
                    session: *session,
                    seq: head,
                    id: event.id.to_string(),
                    kind: event.kind.as_str().to_owned(),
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
fn head_of(conn: &Connection, session: &SessionId) -> Result<Seq, JournalError> {
    let max: Option<i64> = conn
        .prepare_cached("SELECT MAX(seq) FROM events WHERE session_id = ?1")?
        .query_row([SqlText(session)], |row| row.get(0))?;
    max.map_or(Ok(Seq::ZERO), |seq| Ok(seq_from_sql(seq, STORED_SEQ)?))
}

/// What the journal calls a sequence number it reads back.
const STORED_SEQ: &str = "stored sequence number";

fn is_constraint_violation(err: &rusqlite::Error) -> bool {
    err.sqlite_error_code() == Some(ErrorCode::ConstraintViolation)
}

/// A [`Seq`] above `i64::MAX`, which SQLite's signed 64-bit integers cannot
/// hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UnstorableSeq;

/// A stored integer that is no [`Seq`] because it is negative.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NegativeSeq {
    /// Which number the caller read, for its error, such as
    /// `"stored sequence number"`.
    pub(crate) what: &'static str,
    /// The value as stored.
    pub(crate) value: i64,
}

/// The integer SQLite stores for `seq`.
///
/// The store keeps sequence numbers in `INTEGER` columns, and every
/// conversion between the two goes through this function, [`seq_from_sql`]
/// or [`seq_bound`]. The store's error types implement `From` for
/// [`UnstorableSeq`] and [`NegativeSeq`], so each caller keeps its own error
/// variant and message.
pub(crate) fn seq_to_sql(seq: Seq) -> Result<i64, UnstorableSeq> {
    #[expect(
        clippy::map_err_ignore,
        reason = "the conversion error says only that the number does not fit, as UnstorableSeq does"
    )]
    i64::try_from(seq.get()).map_err(|_| UnstorableSeq)
}

/// The [`Seq`] a stored integer holds. `what` names the number in the error.
pub(crate) fn seq_from_sql(value: i64, what: &'static str) -> Result<Seq, NegativeSeq> {
    #[expect(
        clippy::map_err_ignore,
        reason = "the conversion error says only that the number does not fit, which NegativeSeq says with the number and its name"
    )]
    u64::try_from(value)
        .map(Seq::new)
        .map_err(|_| NegativeSeq { what, value })
}

/// The bound for a `seq <= ?` condition: `through`, or every row when it is
/// `None`. SQLite stores no sequence number above `i64::MAX`, so a larger
/// bound selects every row as well.
pub(crate) fn seq_bound(through: Option<Seq>) -> i64 {
    through.map_or(i64::MAX, |seq| seq_to_sql(seq).unwrap_or(i64::MAX))
}

impl From<UnstorableSeq> for JournalError {
    fn from(_: UnstorableSeq) -> Self {
        Self::OutOfRange("sequence number")
    }
}

impl From<NegativeSeq> for JournalError {
    fn from(err: NegativeSeq) -> Self {
        Self::OutOfRange(err.what)
    }
}

/// Binds a value to SQL as its `Display` text.
///
/// The store keeps the model's IDs, such as a [`SessionId`] or an
/// [`EventId`], in `TEXT` columns, in the form they print as. The orphan rule
/// keeps this crate from implementing [`ToSql`] for those types, so every
/// bind of one goes through this wrapper, and the form is chosen here alone.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SqlText<T>(pub(crate) T);

impl<T: fmt::Display> ToSql for SqlText<T> {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.0.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Barrier};
    use std::thread;

    use super::*;

    /// The journal database in `dir`.
    fn db(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("journal.sqlite")
    }

    /// The test session numbered `n`.
    fn session(n: u64) -> SessionId {
        format!("ses_{n:032x}").parse().expect("session ID")
    }

    /// The test event ID numbered `n`.
    fn evt(n: u64) -> EventId {
        format!("evt_{n:032x}").parse().expect("event ID")
    }

    /// An event whose ID is `evt(n)` and whose payload is that ID's text.
    fn event(n: u64) -> NewEvent {
        NewEvent {
            id: evt(n),
            kind: EventKind::parse("test.event"),
            schema_version: 1,
            recorded_at: Timestamp::from_millis(1_765_000_000_000),
            payload: evt(n).to_string().into_bytes(),
        }
    }

    fn ids(events: &[StoredEvent]) -> Vec<EventId> {
        events
            .iter()
            .map(|event| event.id.parse().expect("stored event ID"))
            .collect()
    }

    #[test]
    fn empty_session_has_zero_head_and_no_events() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        let s = session(1);
        assert_eq!(journal.head(&s).expect("head"), Seq::ZERO);
        assert_eq!(journal.read(&s, Seq::ZERO).expect("read"), Vec::new());
    }

    #[test]
    fn append_assigns_consecutive_seqs_and_reads_in_order() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        let s = session(1);
        let first = journal
            .append(&s, Seq::ZERO, &[event(1), event(2)])
            .expect("first append");
        assert_eq!(
            first,
            Appended {
                previous_head: Seq::ZERO,
                head: Seq::new(2),
            }
        );
        let second = journal
            .append(&s, Seq::new(2), &[event(3)])
            .expect("second append");
        assert_eq!(second.head, Seq::new(3));
        assert_eq!(journal.head(&s).expect("head"), Seq::new(3));

        let all = journal.read(&s, Seq::ZERO).expect("read");
        assert_eq!(ids(&all), [evt(1), evt(2), evt(3)]);
        let seqs: Vec<u64> = all.iter().map(|event| event.seq.get()).collect();
        assert_eq!(seqs, [1, 2, 3]);
        assert_eq!(
            all[0],
            StoredEvent {
                session: s,
                seq: Seq::new(1),
                id: "evt_00000000000000000000000000000001".to_owned(),
                kind: "test.event".to_owned(),
                schema_version: 1,
                recorded_at: Timestamp::from_millis(1_765_000_000_000),
                payload: b"evt_00000000000000000000000000000001".to_vec(),
            }
        );

        let tail = journal.read(&s, Seq::new(1)).expect("read tail");
        assert_eq!(ids(&tail), [evt(2), evt(3)]);
        assert_eq!(
            journal.read(&s, Seq::new(3)).expect("read past head"),
            Vec::new()
        );
    }

    #[test]
    fn ids_are_stored_as_their_text() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        let s = session(1);
        journal.append(&s, Seq::ZERO, &[event(1)]).expect("append");
        let row: (String, String, String) = journal
            .conn()
            .query_row("SELECT session_id, event_id, kind FROM events", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .expect("row");
        assert_eq!(
            row,
            (
                "ses_00000000000000000000000000000001".to_owned(),
                "evt_00000000000000000000000000000001".to_owned(),
                "test.event".to_owned(),
            )
        );
    }

    #[test]
    fn sessions_are_independent() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        let (s1, s2) = (session(1), session(2));
        journal.append(&s1, Seq::ZERO, &[event(1)]).expect("s1");
        journal.append(&s2, Seq::ZERO, &[event(1)]).expect("s2");
        journal
            .append(&s2, Seq::new(1), &[event(2)])
            .expect("s2 again");
        assert_eq!(journal.head(&s1).expect("head"), Seq::new(1));
        assert_eq!(journal.head(&s2).expect("head"), Seq::new(2));
        assert_eq!(ids(&journal.read(&s1, Seq::ZERO).expect("read")), [evt(1)]);
    }

    #[test]
    fn head_mismatch_is_rejected_and_appends_nothing() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        let s = session(1);
        journal.append(&s, Seq::ZERO, &[event(1)]).expect("append");

        for stale in [Seq::ZERO, Seq::new(2)] {
            let err = journal
                .append(&s, stale, &[event(2)])
                .expect_err("stale head");
            assert_eq!(
                err.to_string(),
                format!("session {s}: expected head {stale}, but the head is 1")
            );
            match err {
                JournalError::HeadMismatch {
                    session,
                    expected,
                    actual,
                } => {
                    assert_eq!(session, s);
                    assert_eq!(expected, stale);
                    assert_eq!(actual, Seq::new(1));
                }
                other => panic!("expected a head mismatch, got {other}"),
            }
        }
        assert_eq!(ids(&journal.read(&s, Seq::ZERO).expect("read")), [evt(1)]);
    }

    #[test]
    fn empty_append_checks_the_head() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        let s = session(1);
        let appended = journal.append(&s, Seq::ZERO, &[]).expect("empty append");
        assert_eq!(appended.previous_head, appended.head);
        assert!(matches!(
            journal.append(&s, Seq::new(1), &[]),
            Err(JournalError::HeadMismatch { .. })
        ));
    }

    #[test]
    fn duplicate_event_id_rolls_back_the_whole_append() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        let s = session(1);
        journal.append(&s, Seq::ZERO, &[event(1)]).expect("append");

        let err = journal
            .append(&s, Seq::new(1), &[event(2), event(1)])
            .expect_err("duplicate across appends");
        assert_eq!(
            err.to_string(),
            format!("session {s}: event ID {} is already in the journal", evt(1))
        );
        assert!(
            matches!(err, JournalError::DuplicateEventId { session, id } if session == s && id == evt(1))
        );

        let err = journal
            .append(&s, Seq::new(1), &[event(3), event(3)])
            .expect_err("duplicate within an append");
        assert!(matches!(err, JournalError::DuplicateEventId { id, .. } if id == evt(3)));

        assert_eq!(journal.head(&s).expect("head"), Seq::new(1));
        assert_eq!(ids(&journal.read(&s, Seq::ZERO).expect("read")), [evt(1)]);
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
                (seq_to_sql(event.seq)?, &event.id),
            )?;
        }
        Ok(())
    }

    #[test]
    fn append_with_commits_statements_with_the_events() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        with_projection_table(&journal);
        let s = session(1);

        let mut seen = Vec::new();
        journal
            .append_with(&s, Seq::ZERO, &[event(1), event(2)], &mut |tx, stored| {
                seen.extend(stored.iter().map(|event| (event.session, event.seq)));
                project(tx, stored)
            })
            .expect("append_with");

        assert_eq!(seen, [(s, Seq::new(1)), (s, Seq::new(2))]);
        assert_eq!(projection_rows(&journal), 2);
        assert_eq!(journal.head(&s).expect("head"), Seq::new(2));
    }

    #[test]
    fn failed_statements_leave_nothing_behind() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        with_projection_table(&journal);
        let s = session(1);

        let err = journal
            .append_with(&s, Seq::ZERO, &[event(1)], &mut |tx, stored| {
                project(tx, stored)?;
                Err(JournalError::Within("projection rejected the event".into()))
            })
            .expect_err("caller error");
        assert!(matches!(err, JournalError::Within(_)));

        assert_eq!(journal.head(&s).expect("head"), Seq::ZERO);
        assert_eq!(journal.read(&s, Seq::ZERO).expect("read"), Vec::new());
        assert_eq!(projection_rows(&journal), 0);
    }

    #[test]
    fn a_panic_inside_the_append_leaves_nothing_behind() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        with_projection_table(&journal);
        let s = session(1);

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            journal.append_with(&s, Seq::ZERO, &[event(1)], &mut |tx, stored| {
                project(tx, stored)?;
                panic!("projection code panicked");
            })
        }));
        assert!(unwound.is_err());

        // The lock is poisoned, but the transaction was rolled back on drop,
        // so the journal is consistent and still usable.
        assert_eq!(journal.head(&s).expect("head"), Seq::ZERO);
        assert_eq!(projection_rows(&journal), 0);
        journal
            .append(&s, Seq::ZERO, &[event(1)])
            .expect("append after the panic");
        assert_eq!(journal.head(&s).expect("head"), Seq::new(1));
    }

    #[test]
    fn dropped_transaction_on_a_shared_file_leaves_nothing_behind() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let writer = SqliteJournal::open(&db(&dir)).expect("open writer");
        let reader = SqliteJournal::open(&db(&dir)).expect("open reader");
        let s = session(1);

        let abandoned = writer.append_with(&s, Seq::ZERO, &[event(1)], &mut |_, _| {
            // While the transaction is open, another connection sees nothing.
            assert_eq!(reader.head(&s).expect("head"), Seq::ZERO);
            Err(JournalError::Within("abandon".into()))
        });
        assert!(
            matches!(abandoned, Err(JournalError::Within(_))),
            "{abandoned:?}"
        );
        drop(writer);

        let reopened = SqliteJournal::open(&db(&dir)).expect("reopen");
        assert_eq!(reopened.head(&s).expect("head"), Seq::ZERO);
        assert_eq!(reopened.read(&s, Seq::ZERO).expect("read"), Vec::new());
    }

    #[test]
    fn recorded_events_cannot_be_changed_inside_an_append() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        let s = session(1);
        journal.append(&s, Seq::ZERO, &[event(1)]).expect("append");

        for statement in [
            "UPDATE events SET payload = x'00'".to_owned(),
            "DELETE FROM events".to_owned(),
            format!(
                "INSERT OR REPLACE INTO events \
                 VALUES ('{s}', 1, '{}', 'test.event', 1, 0, x'00')",
                evt(26)
            ),
        ] {
            let err = journal
                .append_with(&s, Seq::new(1), &[event(2)], &mut |tx, _| {
                    tx.execute(&statement, [])?;
                    Ok(())
                })
                .expect_err("events are append-only");
            assert!(matches!(err, JournalError::Sqlite(_)), "{statement}: {err}");
        }
        let all = journal.read(&s, Seq::ZERO).expect("read");
        assert_eq!(ids(&all), [evt(1)]);
        assert_eq!(all[0].payload, evt(1).to_string().as_bytes());
    }

    #[test]
    fn events_survive_reopening_the_file() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let s = session(1);
        {
            let journal = SqliteJournal::open(&db(&dir)).expect("open");
            journal
                .append(&s, Seq::ZERO, &[event(1), event(2)])
                .expect("append");
        }
        let journal = SqliteJournal::open(&db(&dir)).expect("reopen");
        assert_eq!(journal.head(&s).expect("head"), Seq::new(2));
        assert_eq!(
            ids(&journal.read(&s, Seq::ZERO).expect("read")),
            [evt(1), evt(2)]
        );

        let mode: String = journal
            .conn()
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .expect("journal_mode");
        assert_eq!(mode, "wal");
    }

    /// Runs `rounds` races. In each, every writer reads the same head and then
    /// tries to extend it. Returns how many writers won each round.
    #[expect(clippy::disallowed_methods, reason = "the function joins every writer")]
    fn race(journals: &[Arc<SqliteJournal>], rounds: u64) -> Vec<usize> {
        let barrier = Arc::new(Barrier::new(journals.len()));
        let writers = u64::try_from(journals.len()).expect("writers fit u64");
        let handles: Vec<_> = journals
            .iter()
            .zip(0..)
            .map(|(journal, writer)| {
                let journal = Arc::clone(journal);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    let mut wins = Vec::new();
                    for round in 0..rounds {
                        let head = Seq::new(round);
                        barrier.wait();
                        let id = round * writers + writer;
                        match journal.append(&session(1), head, &[event(id)]) {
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
        let dir = tempfile::tempdir().expect("create temp dir");
        let journals: Vec<_> = (0..4)
            .map(|_| Arc::new(SqliteJournal::open(&db(&dir)).expect("open")))
            .collect();
        let winners = race(&journals, 25);
        assert!(winners.iter().all(|&count| count == 1), "{winners:?}");
        assert_eq!(journals[0].head(&session(1)).expect("head"), Seq::new(25));
    }

    #[test]
    fn concurrent_writers_on_one_instance_exactly_one_wins() {
        let journal = Arc::new(SqliteJournal::open_in_memory().expect("open"));
        let journals = vec![Arc::clone(&journal); 4];
        let winners = race(&journals, 25);
        assert!(winners.iter().all(|&count| count == 1), "{winners:?}");
        assert_eq!(journal.head(&session(1)).expect("head"), Seq::new(25));
    }

    #[test]
    fn sequence_numbers_convert_to_sqlite_integers_and_back() {
        assert_eq!(seq_to_sql(Seq::new(7)), Ok(7));
        assert_eq!(seq_to_sql(Seq::new(i64::MAX.unsigned_abs())), Ok(i64::MAX));
        assert_eq!(seq_to_sql(Seq::new(u64::MAX)), Err(UnstorableSeq));
        assert_eq!(seq_from_sql(0, "n"), Ok(Seq::ZERO));
        assert_eq!(
            seq_from_sql(i64::MAX, "n"),
            Ok(Seq::new(i64::MAX.unsigned_abs()))
        );
        assert_eq!(
            seq_from_sql(-1, "n"),
            Err(NegativeSeq {
                what: "n",
                value: -1
            })
        );
        assert_eq!(seq_bound(Some(Seq::new(3))), 3);
        assert_eq!(seq_bound(Some(Seq::new(u64::MAX))), i64::MAX);
        assert_eq!(seq_bound(None), i64::MAX);
        assert_eq!(
            JournalError::from(UnstorableSeq).to_string(),
            "sequence number is out of range"
        );
    }

    #[test]
    fn a_negative_stored_sequence_number_is_out_of_range() {
        let journal = SqliteJournal::open_in_memory().expect("open");
        let s = session(1);
        {
            // The table's CHECK rules the value out, so only a damaged
            // database can hold it.
            let conn = journal.conn();
            conn.pragma_update(None, "ignore_check_constraints", true)
                .expect("pragma");
            conn.execute(
                "INSERT INTO events
                     (session_id, seq, event_id, kind, schema_version, recorded_at, payload)
                 VALUES (?1, -1, ?2, 'k', 1, 0, x'')",
                (SqlText(&s), SqlText(evt(1))),
            )
            .expect("insert a negative sequence number");
        }
        let err = journal.head(&s).expect_err("a negative head");
        assert!(
            matches!(err, JournalError::OutOfRange("stored sequence number")),
            "{err:?}"
        );
        assert_eq!(err.to_string(), "stored sequence number is out of range");
    }

    #[test]
    fn journal_is_object_safe() {
        let journal: Box<dyn Journal> = Box::new(SqliteJournal::open_in_memory().expect("open"));
        let s = session(1);
        journal.append(&s, Seq::ZERO, &[event(1)]).expect("append");
        assert_eq!(journal.head(&s).expect("head"), Seq::new(1));
    }

    mod stored_form {
        use serde_json::json;
        use verona_model::id::{IdGen, SequentialIdGen};

        use super::*;

        fn raw(session: SessionId, seq: u64, id: EventId) -> RawEvent {
            serde_json::from_value(json!({
                "id": id,
                "session_id": session,
                "seq": seq,
                "recorded_at": 1_700_000_000_000_i64 + i64::try_from(seq).expect("seq"),
                "kind": "session.renamed",
                "schema_version": 1,
                "actor": { "type": "user" },
                "caused_by": [],
                "data": { "title": format!("title {seq}") },
                "added_later": { "kept": true },
            }))
            .expect("event")
        }

        #[test]
        fn model_events_round_trip_through_the_stored_form() {
            let ids = SequentialIdGen::new();
            let session: SessionId = ids.next_id();
            let journal = SqliteJournal::open_in_memory().expect("journal");
            let events = vec![
                raw(session, 1, ids.next_id()),
                raw(session, 2, ids.next_id()),
            ];
            journal
                .append_events(&session, Seq::ZERO, &events)
                .expect("append");
            assert_eq!(
                journal.read_events(&session, Seq::ZERO).expect("read"),
                events
            );
            // The row's columns are copied from the stored event.
            let rows = journal.read(&session, Seq::new(1)).expect("rows");
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].session, session);
            assert_eq!(rows[0].id, events[1].id.to_string());
            assert_eq!(rows[0].kind, "session.renamed");
            assert_eq!(
                rows[0].recorded_at,
                Timestamp::from_millis(1_700_000_000_002)
            );
            let stored: serde_json::Value =
                serde_json::from_slice(&rows[0].payload).expect("payload is JSON");
            assert_eq!(stored["data"]["title"], "title 2");
            assert_eq!(stored["seq"], 2);
        }

        #[test]
        fn a_range_selects_only_the_requested_session_and_envelopes() {
            let ids = SequentialIdGen::new();
            let journal = SqliteJournal::open_in_memory().expect("journal");
            let id: SessionId = ids.next_id();
            let other: SessionId = ids.next_id();
            let selected = raw(id, 2, ids.next_id());
            let second = NewEvent::from_stored(&selected.to_stored().expect("encode"));
            // The first and last rows' payloads are not events.
            journal
                .append(&id, Seq::ZERO, &[event(1), second, event(3)])
                .expect("three events");
            journal
                .append(&other, Seq::ZERO, &[event(1), event(2)])
                .expect("another session");

            let read = |lo, hi| journal.read_events_through(&id, Seq::new(lo), Seq::new(hi));
            assert_eq!(read(1, 2).expect("middle"), [selected]);
            assert_eq!(read(1, 1).expect("empty"), []);
            assert!(
                matches!(read(0, 2), Err(JournalError::CorruptRow { seq, .. }) if seq == Seq::new(1))
            );
            assert!(
                matches!(read(1, u64::MAX), Err(JournalError::CorruptRow { seq, .. }) if seq == Seq::new(3))
            );
        }

        #[test]
        fn a_misstamped_event_appends_nothing() {
            let ids = SequentialIdGen::new();
            let (session, other): (SessionId, SessionId) = (ids.next_id(), ids.next_id());
            let journal = SqliteJournal::open_in_memory().expect("journal");
            for events in [
                vec![raw(session, 2, ids.next_id())],
                vec![
                    raw(session, 1, ids.next_id()),
                    raw(session, 3, ids.next_id()),
                ],
                vec![raw(other, 1, ids.next_id())],
            ] {
                let err = journal
                    .append_events(&session, Seq::ZERO, &events)
                    .expect_err("misstamped");
                assert!(
                    matches!(err, JournalError::Misstamped { session: s, id, .. } if s == session && id == events.last().expect("an event").id),
                    "{err}"
                );
            }
            assert_eq!(journal.head(&session).expect("head"), Seq::ZERO);
        }

        #[test]
        fn a_column_that_disagrees_is_a_corrupt_row() {
            let ids = SequentialIdGen::new();
            let session: SessionId = ids.next_id();
            let journal = SqliteJournal::open_in_memory().expect("journal");
            let row = raw(session, 1, ids.next_id()).to_stored().expect("row");
            let mut event = NewEvent::from_stored(&row);
            event.kind = EventKind::SessionCreated;
            journal
                .append(&session, Seq::ZERO, &[event])
                .expect("append");
            let err = journal
                .read_events(&session, Seq::ZERO)
                .expect_err("corrupt");
            match err {
                JournalError::CorruptRow {
                    session: s,
                    seq,
                    source,
                } => {
                    assert_eq!(s, session);
                    assert_eq!(seq, Seq::new(1));
                    assert!(source.is_corrupt_row());
                }
                other => panic!("unexpected error: {other}"),
            }
        }

        #[test]
        fn an_event_id_column_that_does_not_parse_is_a_corrupt_row() {
            let ids = SequentialIdGen::new();
            let session: SessionId = ids.next_id();
            let row = raw(session, 1, ids.next_id()).to_stored().expect("row");
            let journal = SqliteJournal::open_in_memory().expect("journal");
            journal
                .append(&session, Seq::ZERO, &[NewEvent::from_stored(&row)])
                .expect("append");
            let mut stored = journal.read(&session, Seq::ZERO).expect("read");
            assert_eq!(stored[0].columns().expect("columns"), row.columns);

            stored[0].id = "not an event ID".to_owned();
            match stored[0].columns() {
                Err(StoredFormError::ColumnMismatch {
                    column, in_column, ..
                }) => {
                    assert_eq!(column, model::EventColumn::Id);
                    assert_eq!(in_column, "not an event ID");
                }
                other => panic!("unexpected columns: {other:?}"),
            }
            assert!(stored[0].to_raw().expect_err("corrupt").is_corrupt_row());
        }
    }
}
