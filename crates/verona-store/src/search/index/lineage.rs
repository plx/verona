//! Associate an archive record with its context positions and retroactive folds (#251).

use rusqlite::{Connection, params};
use verona_model::{
    apply::Event,
    entry::{ContextEntry, EntryBody},
    id::AttemptId,
    refs::SourceRef,
    scope::CoveredRange,
    state::InboxProjection,
};

use super::{ArchiveRecordKind, Record};

/// Save parent links for every entry, including markers. Copied entries and
/// message mirrors point to the original archive record instead of indexing its text twice.
pub(super) fn record(
    conn: &Connection,
    key: &str,
    event: &Event,
    entry: &ContextEntry,
    inbox: &InboxProjection,
    attributed: Option<AttemptId>,
) -> rusqlite::Result<Option<Record>> {
    let id = entry.id().to_string();
    let represented = match entry.body {
        EntryBody::ScopeResult {
            represented_attempt_id,
            ..
        } => Some(represented_attempt_id.to_string()),
        _ => None,
    };
    conn.execute(
        "INSERT OR IGNORE INTO archive_entries(session,entry,parent,represented_attempt)
         VALUES (?1,?2,?3,?4)",
        params![
            key,
            id,
            entry.base.parent.map(|p| p.to_string()),
            represented
        ],
    )?;
    if entry.base.is_copy() {
        for source in &entry.base.derived_from {
            if source.session_id == event.session_id {
                conn.execute(
                    "INSERT OR IGNORE INTO archive_entry_records(session,entry,kind,id)
                     SELECT session,?2,kind,id FROM archive_entry_records WHERE session=?1 AND entry=?3",
                    params![key,id,source.entry_id.to_string()],
                )?;
            }
        }
        return Ok(None);
    }
    let EntryBody::Content {
        content_ref,
        source_refs,
        origin_attempt_id,
        ..
    } = &entry.body
    else {
        return Ok(None);
    };
    let mut mirrored = false;
    let attempt = origin_attempt_id.or(attributed);
    let mut link = conn.prepare_cached(
        "INSERT OR IGNORE INTO archive_entry_records(session,entry,kind,id) VALUES (?1,?2,?3,?4)",
    )?;
    for source in source_refs {
        if let SourceRef::Message { message_id } = source
            && inbox.get(*message_id).is_some_and(|m| {
                m.received_seq <= event.seq && m.received.content_ref == *content_ref
            })
        {
            let message = message_id.to_string();
            let kind = ArchiveRecordKind::MessageReceived;
            link.execute(params![key, id, kind.as_str(), message])?;
            if let Some(attempt) = attempt {
                super::owner(conn, key, kind, &message, attempt)?;
            }
            mirrored = true;
        }
    }
    if mirrored {
        return Ok(None);
    }
    let kind = ArchiveRecordKind::Content;
    link.execute(params![key, id, kind.as_str(), id])?;
    Ok(Some(Record::message(
        kind,
        entry.id(),
        attempt,
        *content_ref,
    )))
}

/// Walk the original path from its inclusive end to its exclusive cut. A
/// closed scope result on that path also stands for its archived descendants.
pub(super) fn cover(
    conn: &Connection,
    key: &str,
    attempt: AttemptId,
    range: &CoveredRange,
) -> rusqlite::Result<()> {
    conn.execute(
        "WITH RECURSIVE covered(entry,parent,represented) AS (
            SELECT entry,parent,represented_attempt FROM archive_entries WHERE session=?1 AND entry=?2
            UNION ALL
            SELECT e.entry,e.parent,e.represented_attempt FROM archive_entries e
            JOIN covered c ON c.parent=e.entry WHERE e.session=?1 AND e.entry<>?3
        ), represented(id) AS (
            SELECT represented FROM covered WHERE represented IS NOT NULL
            UNION SELECT a.attempt_id FROM projection_attempts a JOIN represented r
                ON a.parent_attempt_id=r.id WHERE a.session_id=?1
        )
        INSERT OR IGNORE INTO archive_owners(session,kind,id,attempt)
        SELECT ?1,r.kind,r.id,?4 FROM archive_entry_records r JOIN covered c
            ON r.entry=c.entry WHERE r.session=?1
        UNION SELECT ?1,o.kind,o.id,?4 FROM archive_owners o JOIN represented r
            ON o.attempt=r.id WHERE o.session=?1",
        params![key,range.through.entry_id.to_string(),range.after.entry_id.to_string(),attempt.to_string()],
    )?;
    Ok(())
}
