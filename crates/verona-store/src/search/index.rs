//! Rebuildable session-local SQLite FTS5 projection for #251.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use verona_content::{block::ContentBlock, item::Item};
use verona_model::{
    apply::{AnyEvent, Event, Payload},
    entry::{ContextEntry, EntryBody},
    event::JournalEvent,
    id::{AttemptId, Id, ObjectRef, Seq, SessionId},
    refs::{ExportRef, SourceRef},
    state::InboxProjection,
};

use crate::{
    objects::{Digest, Object, ObjectError, ObjectStore},
    projections::{ProjectionError, from_sql_seq, read_events, to_sql_seq},
};

const SCHEMA: &str = include_str!("schema.sql");

pub(crate) fn reset_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS archive_text;
        DROP TABLE IF EXISTS archive_records;
        DROP TABLE IF EXISTS archive_owners;
        DROP TABLE IF EXISTS archive_pending;
        DROP TABLE IF EXISTS archive_frontiers;",
    )?;
    conn.execute_batch(SCHEMA)
}

pub(super) fn current(
    conn: &Connection,
    session: &str,
    retried_objects: bool,
) -> Result<bool, ProjectionError> {
    if crate::projections::projection_version(conn)?
        != Some(i64::from(crate::projections::PROJECTION_VERSION))
    {
        return Ok(false);
    }
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM archive_frontiers WHERE session=?1 AND seq=
        (SELECT COALESCE(MAX(seq),0) FROM events WHERE session_id=?1))
        AND (?2 OR NOT EXISTS(SELECT 1 FROM archive_pending WHERE session=?1))",
        params![session, retried_objects],
        |r| r.get(0),
    )?)
}

pub(crate) fn update(
    conn: &Connection,
    objects: &dyn ObjectStore,
    session: SessionId,
    previous_head: Seq,
    fresh: &[AnyEvent],
    rebuild: bool,
    inbox: &InboxProjection,
) -> Result<(), ProjectionError> {
    let key = session.to_string();
    if rebuild {
        conn.execute(
            "DELETE FROM archive_text WHERE rowid IN (SELECT rowid FROM archive_records WHERE session=?1)",
            [&key],
        )?;
        for table in [
            "archive_records",
            "archive_owners",
            "archive_pending",
            "archive_frontiers",
        ] {
            conn.execute(&format!("DELETE FROM {table} WHERE session=?1"), [&key])?;
        }
    }
    let after = conn
        .query_row(
            "SELECT seq FROM archive_frontiers WHERE session=?1",
            [&key],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0);
    if fresh.is_empty() {
        let mut query =
            conn.prepare_cached("SELECT seq FROM archive_pending WHERE session=?1 ORDER BY seq")?;
        let pending = query
            .query_map([&key], |r| r.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        for seq in pending {
            let after = from_sql_seq(seq - 1, "pending archive sequence")?;
            for event in read_events(conn, &key, after, seq)? {
                index_event(conn, objects, &key, &event, inbox)?;
            }
        }
    }
    let after = from_sql_seq(after, "archive frontier")?;
    if after < previous_head {
        for event in read_events(conn, &key, after, to_sql_seq(previous_head)?)? {
            index_event(conn, objects, &key, &event, inbox)?;
        }
    }
    for event in fresh {
        index_event(conn, objects, &key, event, inbox)?;
    }
    let head = to_sql_seq(fresh.last().map_or(previous_head, |e| match e {
        JournalEvent::Raw(e) => e.seq,
        JournalEvent::Known(e) => e.seq,
    }))?;
    conn.execute(
        "INSERT INTO archive_frontiers(session,seq) VALUES (?1,?2)
        ON CONFLICT(session) DO UPDATE SET seq=excluded.seq",
        params![key, head],
    )?;
    Ok(())
}

#[derive(Copy, Clone)]
enum Format {
    Message,
    Text,
}

struct Record {
    kind: &'static str,
    id: String,
    attempt: Option<AttemptId>,
    label: String,
    parts: Vec<(ObjectRef, Format)>,
}

impl Record {
    fn new(kind: &'static str, id: impl Id, attempt: Option<AttemptId>) -> Self {
        Self {
            kind,
            id: id.to_string(),
            attempt,
            label: String::new(),
            parts: Vec::new(),
        }
    }

    fn content(
        entry: &ContextEntry,
        inbox: &InboxProjection,
        seq: Seq,
        attributed: Option<AttemptId>,
    ) -> Option<Self> {
        let EntryBody::Content {
            content_ref,
            source_refs,
            origin_attempt_id,
            ..
        } = &entry.body
        else {
            return None;
        };
        // A normal user submission records the same bytes twice. Only suppress
        // that exact mirror. A reference can also accompany new or edited text.
        let mirrors_message = source_refs.iter().any(|source| match source {
            SourceRef::Message { message_id } => inbox
                .get(*message_id)
                .is_some_and(|m| m.received_seq <= seq && m.received.content_ref == *content_ref),
            _ => false,
        });
        (!entry.base.is_copy() && !mirrors_message).then(|| {
            Self::message(
                "content",
                entry.id(),
                origin_attempt_id.or(attributed),
                *content_ref,
            )
        })
    }

    fn export(export: &ExportRef, attempt: Option<AttemptId>) -> Self {
        let mut record = Self::new("export", export.id, attempt);
        record.label.clone_from(&export.kind);
        record.parts.push((export.descriptor_ref, Format::Text));
        record
    }

    fn message(
        kind: &'static str,
        id: impl Id,
        attempt: Option<AttemptId>,
        reference: ObjectRef,
    ) -> Self {
        let mut record = Self::new(kind, id, attempt);
        record.parts.push((reference, Format::Message));
        record
    }

    fn save(
        &self,
        conn: &Connection,
        objects: &dyn ObjectStore,
        key: &str,
        event: &Event,
    ) -> Result<bool, ProjectionError> {
        let mut text = self.label.clone();
        let mut complete = true;
        let mut seen = BTreeSet::new();
        for (reference, format) in &self.parts {
            if !seen.insert(reference) {
                continue;
            }
            let digest = Digest::from_bytes(*reference.digest());
            match objects.get(&digest) {
                Ok(obj) => {
                    if let Some(part) = extract(&obj, *format)
                        && !part.is_empty()
                    {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(&part);
                    }
                }
                Err(ObjectError::NotFound(_)) => complete = false,
                Err(error) => return Err(error.into()),
            }
        }
        conn.execute(
            "INSERT OR IGNORE INTO archive_records(session,kind,id,event,seq,recorded_at)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                key,
                self.kind,
                self.id,
                event.id.to_string(),
                to_sql_seq(event.seq)?,
                event.recorded_at.as_millis()
            ],
        )?;
        let rowid: i64 = conn.query_row(
            "SELECT rowid FROM archive_records WHERE session=?1 AND kind=?2 AND id=?3",
            params![key, self.kind, self.id],
            |r| r.get(0),
        )?;
        conn.execute("DELETE FROM archive_text WHERE rowid=?1", [rowid])?;
        conn.execute(
            "INSERT INTO archive_text(rowid,body) VALUES (?1,?2)",
            params![rowid, text],
        )?;
        if let Some(attempt) = self.attempt {
            owner(conn, key, self.kind, &self.id, attempt)?;
        }
        Ok(complete)
    }
}

fn owner(
    conn: &Connection,
    key: &str,
    kind: &str,
    id: &str,
    attempt: AttemptId,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO archive_owners(session,kind,id,attempt) VALUES (?1,?2,?3,?4)",
        params![key, kind, id, attempt.to_string()],
    )?;
    Ok(())
}

fn index_event(
    conn: &Connection,
    objects: &dyn ObjectStore,
    key: &str,
    event: &AnyEvent,
    inbox: &InboxProjection,
) -> Result<(), ProjectionError> {
    let JournalEvent::Known(event) = event else {
        return Ok(());
    };
    let attributed = event.attribution.as_ref().and_then(|a| a.attempt_id);
    let mut records = Vec::new();
    match &event.data {
        Payload::MessageReceived(message) => records.push(Record::message(
            "message_received",
            message.message_id,
            message.target_attempt_id.or(attributed),
            message.content_ref,
        )),
        Payload::MessageSent(message) => records.push(Record::message(
            "message_sent",
            message.message_id,
            attributed,
            message.content_ref,
        )),
        Payload::NoteRecorded(note) => {
            let mut rec = Record::new("note", note.id, attributed);
            rec.parts.push((note.text_ref, Format::Text));
            if let Some(metadata) = &note.metadata {
                rec.label = Value::Object(metadata.clone()).to_string();
            }
            records.push(rec);
        }
        Payload::ExportRecorded(export) => records.push(Record::export(export, attributed)),
        Payload::ContextTransitionCommitted(transition) => {
            records.extend(
                transition
                    .entries
                    .iter()
                    .filter_map(|entry| Record::content(entry, inbox, event.seq, attributed)),
            );
            for outcome in &transition.outcomes {
                let mut record = Record::new("outcome", outcome.id, Some(outcome.attempt_id));
                record.parts.extend(
                    outcome
                        .narrative_ref
                        .into_iter()
                        .chain(outcome.structured_ref)
                        .chain(outcome.projections.iter().filter_map(|p| p.content_ref))
                        .map(|r| (r, Format::Text)),
                );
                records.push(record);
                for note in &outcome.notes {
                    if note.session_id == event.session_id {
                        owner(
                            conn,
                            key,
                            "note",
                            &note.note_id.to_string(),
                            outcome.attempt_id,
                        )?;
                    }
                }
                records.extend(
                    outcome
                        .exports
                        .iter()
                        .map(|e| Record::export(e, Some(outcome.attempt_id))),
                );
            }
        }
        _ => return Ok(()),
    }
    let mut complete = true;
    for record in records {
        complete &= record.save(conn, objects, key, event)?;
    }
    if complete {
        conn.execute(
            "DELETE FROM archive_pending WHERE session=?1 AND seq=?2",
            params![key, to_sql_seq(event.seq)?],
        )?;
    } else {
        conn.execute(
            "INSERT OR IGNORE INTO archive_pending(session,seq) VALUES (?1,?2)",
            params![key, to_sql_seq(event.seq)?],
        )?;
    }
    Ok(())
}

// Index visible message text, including textual tool results. Opaque provider
// payloads, encrypted reasoning, image bytes and credentials are not message text.
fn visible(blocks: &[ContentBlock], text: &mut Vec<String>) {
    for block in blocks {
        match block {
            ContentBlock::Text(block) => text.push(block.text.clone()),
            ContentBlock::ToolResult(result) => visible(&result.content, text),
            _ => {}
        }
    }
}

fn extract(object: &Object, format: Format) -> Option<String> {
    let raw = std::str::from_utf8(&object.bytes).ok()?;
    let mime = object.meta.media_type.as_str().split(';').next()?;
    if mime.starts_with("text/") {
        return Some(raw.to_owned());
    }
    if mime != "application/json" && !mime.ends_with("+json") {
        return None;
    }
    match format {
        Format::Message => {
            if let Ok(item) = serde_json::from_str::<Item>(raw) {
                let mut text = Vec::new();
                visible(&item.content, &mut text);
                Some(text.join("\n"))
            } else {
                serde_json::from_str::<String>(raw).ok()
            }
        }
        Format::Text => {
            Some(serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw.to_owned()))
        }
    }
}
