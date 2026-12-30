//! Full-text archive search across a project's sessions (spec 9.5 and 16.1).
//! Owned by #251. Queries follow recorded attempt relationships, including
//! closed attempts, independently of which entries remain on the current path.

//! The index uses SQLite FTS5. A projected project append updates it in the
//! event's transaction. Search catches up sessions written directly to the
//! journal. Searchable text comes from stored objects and can be rebuilt
//! without rerunning tools or contacting a provider.
//!
//! ```no_run
//! use verona_store::{layout::ProjectStore, search::{ArchiveQuery, SearchError}};
//!
//! fn find_past_work(store: &ProjectStore) -> Result<(), SearchError> {
//!     let query = ArchiveQuery { limit: 10, ..ArchiveQuery::new("migration plan") };
//!     for hit in store.search(&query)?.hits {
//!         println!("{} {}  {}", hit.event.session_id, hit.record_id, hit.snippet);
//!     }
//!     Ok(())
//! }
//! ```

use std::fmt;
use std::str::FromStr;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use verona_model::{
    id::{ProjectId, ScopeId, SessionId},
    refs::{EventRef, Timestamp},
};
use verona_types::error::ForeignError;

use crate::{
    journal::{Journal, JournalError, Seq, SqlText, seq_from_sql},
    layout::{LayoutError, ProjectStore},
    projections::{ProjectionError, Projector, open_if_created},
    schema::StoreOptions,
};

pub(crate) mod index;
mod retrieve;
pub use retrieve::{ArchiveHandle, ArchivePage};

/// A literal full-text phrase and optional filters. Results default to the 50
/// newest matching records in this project. A scope includes descendant attempts.
#[derive(Debug, Clone)]
pub struct ArchiveQuery<'a> {
    /// Words to find as a phrase using SQLite's Unicode tokenizer.
    pub text: &'a str,
    /// Restrict to the session's recorded project assignment.
    pub project: Option<&'a ProjectId>,
    /// Restrict to one session database in this project.
    pub session: Option<SessionId>,
    /// Restrict to work attributed to this scope or its descendants.
    pub scope: Option<ScopeId>,
    /// Maximum number of hits across all selected sessions.
    pub limit: usize,
}

impl<'a> ArchiveQuery<'a> {
    /// Searches all sessions in the opened project.
    #[must_use]
    pub const fn new(text: &'a str) -> Self {
        Self {
            text,
            project: None,
            session: None,
            scope: None,
            limit: 50,
        }
    }
}

/// The kinds of record the archive indexes. The archive's tables and the
/// handles given to the model hold each kind as its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveRecordKind {
    /// A message the session received.
    MessageReceived,
    /// A message the session sent.
    MessageSent,
    /// A content entry in the session's context.
    Content,
    /// A recorded note.
    Note,
    /// An attempt's outcome.
    Outcome,
    /// A recorded export.
    Export,
}

impl ArchiveRecordKind {
    /// Every kind, in a stable order.
    pub const ALL: [Self; 6] = [
        Self::MessageReceived,
        Self::MessageSent,
        Self::Content,
        Self::Note,
        Self::Outcome,
        Self::Export,
    ];

    /// The kind's name, as the archive stores it and handles carry it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MessageReceived => "message_received",
            Self::MessageSent => "message_sent",
            Self::Content => "content",
            Self::Note => "note",
            Self::Outcome => "outcome",
            Self::Export => "export",
        }
    }
}

impl fmt::Display for ArchiveRecordKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The error from parsing an unknown [`ArchiveRecordKind`] name.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown archive record kind {0:?}")]
pub struct UnknownArchiveRecordKind(String);

impl UnknownArchiveRecordKind {
    /// The name as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ArchiveRecordKind {
    type Err = UnknownArchiveRecordKind;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == s)
            .ok_or_else(|| UnknownArchiveRecordKind(s.to_owned()))
    }
}

/// One directly indexed record, with a link to the event that recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveHit {
    /// The event to open in history.
    pub event: EventRef,
    /// Its sequence number within the session.
    pub seq: Seq,
    /// Its recorded time, used for ordering hits across sessions.
    pub recorded_at: Timestamp,
    /// What kind of record it is.
    pub kind: ArchiveRecordKind,
    /// The stable ID of the message, entry, note, outcome or export.
    pub record_id: String,
    /// An excerpt of the indexed text around the phrase.
    pub snippet: String,
}

/// Results from the session-local indexes. Referenced objects may arrive after
/// their journal rows, for example during a store restore.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ArchiveResults {
    /// Matching records, newest recorded time first, with stable ties.
    pub hits: Vec<ArchiveHit>,
    /// Events in the selected sessions with at least one missing search object.
    /// A future query retries these objects, even if no events have been added.
    pub incomplete_events: usize,
}

/// Failure to synchronize or query a session archive index.
#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    /// The project's session databases could not be enumerated.
    #[error(transparent)]
    Layout(#[from] LayoutError),
    /// The journal could not be read.
    #[error(transparent)]
    Journal(#[from] JournalError),
    /// The session could not be projected from its events and objects.
    #[error(transparent)]
    Projection(#[from] ProjectionError),
    /// Repeated journal-only appends kept the archive behind during this read.
    #[error("session {0} advanced repeatedly while catching up its archive index")]
    HeadMoved(SessionId),
    /// The byte offset is outside the archived text or splits a UTF-8 scalar.
    #[error("invalid archive page offset")]
    InvalidOffset,
    /// An object used to build this record is currently unavailable.
    #[error("archived source is incomplete; retry after its objects have been restored")]
    Incomplete,
    /// The full-text index could not be queried.
    #[error(transparent)]
    Sqlite(ForeignError<rusqlite::Error>),
}

impl From<rusqlite::Error> for SearchError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error.into())
    }
}

impl ProjectStore {
    /// Searches the project's archived records, catching up journals written
    /// without projections and indexing newly available objects. A session that
    /// does not exist produces no hits.
    ///
    /// # Errors
    ///
    /// Returns an error if a journal or object is corrupt, a session cannot be
    /// projected, or the full-text query fails.
    pub fn search(&self, query: &ArchiveQuery<'_>) -> Result<ArchiveResults, SearchError> {
        let mut result = ArchiveResults::default();
        let text = query.text.trim().replace('\0', " ");
        if text.trim().is_empty() || query.limit == 0 {
            return Ok(result);
        }
        let phrase = format!("\"{}\"", text.replace('"', "\"\""));
        let sessions = match query.session {
            Some(id) if self.head(&id)? == Seq::ZERO => return Ok(result),
            Some(id) => vec![id],
            None => self.session_ids()?,
        };
        let projector = Projector::new();
        for id in sessions {
            let Some(conn) = open_if_created(&self.session_path(&id), &StoreOptions::default())?
            else {
                continue;
            };
            let tx = snapshot(&conn, self, &projector, id)?;
            let project = tx
                .query_row(
                    "SELECT project_id FROM projection_sessions WHERE session_id=?1",
                    [SqlText(id)],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten()
                .map(ProjectId::from);
            if query
                .project
                .is_some_and(|expected| Some(expected) != project.as_ref())
            {
                continue;
            }
            let missing: i64 = tx.query_row(
                "SELECT count(*) FROM archive_pending WHERE session=?1",
                [SqlText(id)],
                |r| r.get(0),
            )?;
            #[expect(
                clippy::map_err_ignore,
                reason = "the conversion error says only that the number does not fit, which OutOfRange says with what it counts"
            )]
            let missing = usize::try_from(missing)
                .map_err(|_| ProjectionError::OutOfRange("pending archive count"))?;
            result.incomplete_events += missing;
            result.hits.extend(query_session(&tx, id, query, &phrase)?);
            // Keep memory bounded by the global limit as well as the per-session limit.
            result.hits.sort_by(|a, b| {
                b.recorded_at
                    .cmp(&a.recorded_at)
                    .then_with(|| a.event.session_id.cmp(&b.event.session_id))
                    .then_with(|| b.seq.cmp(&a.seq))
                    // By name, as each session's query orders them.
                    .then_with(|| a.kind.as_str().cmp(b.kind.as_str()))
                    .then_with(|| a.record_id.cmp(&b.record_id))
            });
            result.hits.truncate(query.limit);
        }
        Ok(result)
    }
}

// Check the frontier and query records in the same read transaction. A
// journal-only append racing catch-up cannot mix new scope metadata with older hits.
fn snapshot<'a>(
    conn: &'a Connection,
    project: &ProjectStore,
    projector: &Projector,
    session: SessionId,
) -> Result<rusqlite::Transaction<'a>, SearchError> {
    for attempt in 0..=8 {
        let tx = conn.unchecked_transaction()?;
        if index::current(&tx, &session, attempt > 0)? {
            return Ok(tx);
        }
        drop(tx);
        if attempt < 8 {
            projector.catch_up(project, &session)?;
        }
    }
    Err(SearchError::HeadMoved(session))
}

fn query_session(
    conn: &Connection,
    session: SessionId,
    query: &ArchiveQuery<'_>,
    phrase: &str,
) -> Result<Vec<ArchiveHit>, SearchError> {
    let mut stmt = conn.prepare_cached(
        "WITH RECURSIVE subtree(id) AS (
            SELECT attempt_id FROM projection_attempts WHERE session_id=?1 AND scope_id=?2
            UNION SELECT a.attempt_id FROM projection_attempts a JOIN subtree s
                ON a.parent_attempt_id=s.id WHERE a.session_id=?1
        )
        SELECT r.event,r.seq,r.recorded_at,r.kind,r.id,snippet(archive_text,0,'','',' … ',20)
        FROM archive_text JOIN archive_records r ON r.rowid=archive_text.rowid
        WHERE archive_text MATCH ?3 AND r.session=?1 AND (?2 IS NULL OR EXISTS (
            SELECT 1 FROM archive_owners o JOIN subtree s ON s.id=o.attempt
            WHERE o.session=r.session AND o.kind=r.kind AND o.id=r.id
        ))
        ORDER BY r.recorded_at DESC,r.seq DESC,r.kind,r.id LIMIT ?4",
    )?;
    let rows = stmt.query_map(
        params![
            SqlText(session),
            query.scope.map(SqlText),
            phrase,
            i64::try_from(query.limit).unwrap_or(i64::MAX)
        ],
        |r| {
            let id: String = r.get(0)?;
            let event_id = id.parse().map_err(|e| text_conversion(0, e))?;
            let sequence: i64 = r.get(1)?;
            let seq = seq_from_sql(sequence, "archive sequence")
                .map_err(|err| rusqlite::Error::IntegralValueOutOfRange(1, err.value))?;
            let kind: String = r.get(3)?;
            Ok(ArchiveHit {
                event: EventRef {
                    session_id: session,
                    event_id,
                },
                seq,
                recorded_at: Timestamp::from_millis(r.get(2)?),
                kind: kind.parse().map_err(|e| text_conversion(3, e))?,
                record_id: r.get(4)?,
                snippet: r.get(5)?,
            })
        },
    )?;
    rows.collect::<Result<_, _>>().map_err(Into::into)
}

/// A `TEXT` column, at `index`, that does not parse as its type.
fn text_conversion(
    index: usize,
    err: impl std::error::Error + Send + Sync + 'static,
) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(err))
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[test]
    fn archive_record_kinds_read_back_as_written() {
        let names: Vec<&str> = ArchiveRecordKind::ALL
            .iter()
            .map(|kind| kind.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "message_received",
                "message_sent",
                "content",
                "note",
                "outcome",
                "export"
            ]
        );
        for kind in ArchiveRecordKind::ALL {
            assert_eq!(kind.to_string(), kind.as_str());
            assert_eq!(kind.as_str().parse::<ArchiveRecordKind>(), Ok(kind));
            let json = serde_json::to_value(kind).expect("serialize");
            assert_eq!(json, Value::from(kind.as_str()));
            assert_eq!(
                serde_json::from_value::<ArchiveRecordKind>(json).expect("deserialize"),
                kind
            );
        }
        assert_eq!(
            "notes".parse::<ArchiveRecordKind>(),
            Err(UnknownArchiveRecordKind("notes".to_owned()))
        );
    }
}
