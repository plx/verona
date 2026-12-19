//! Rebuildable session-local SQLite FTS5 projection for #251.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use verona_content::{block::ContentBlock, item::Item};
use verona_model::{
    apply::{AnyEvent, Event, Payload},
    event::JournalEvent,
    id::{AttemptId, Id, ObjectRef, Seq, SessionId},
    refs::ExportRef,
    state::InboxProjection,
};
use verona_types::MediaType;

use super::ArchiveRecordKind;
use crate::{
    journal::{SqlText, seq_from_sql, seq_to_sql},
    objects::{Object, ObjectError, ObjectStore},
    projections::{ProjectionError, read_events},
};

mod lineage;

const SCHEMA: &str = include_str!("schema.sql");

pub(crate) fn reset_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "DROP TABLE IF EXISTS archive_text;
        DROP TABLE IF EXISTS archive_records;
        DROP TABLE IF EXISTS archive_owners;
        DROP TABLE IF EXISTS archive_pending;
        DROP TABLE IF EXISTS archive_entries;
        DROP TABLE IF EXISTS archive_entry_records;
        DROP TABLE IF EXISTS archive_frontiers;",
    )?;
    conn.execute_batch(SCHEMA)
}

pub(super) fn current(
    conn: &Connection,
    session: &SessionId,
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
        params![SqlText(session), retried_objects],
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
            "archive_entries",
            "archive_entry_records",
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
            let seq = seq_from_sql(seq, "pending archive sequence")?;
            let after = seq
                .get()
                .checked_sub(1)
                .map(Seq::new)
                .ok_or(ProjectionError::OutOfRange("pending archive sequence"))?;
            for event in read_events(conn, &session, after, Some(seq))? {
                index_event(conn, objects, &key, &event, inbox)?;
            }
        }
    }
    let after = seq_from_sql(after, "archive frontier")?;
    if after < previous_head {
        for event in read_events(conn, &session, after, Some(previous_head))? {
            index_event(conn, objects, &key, &event, inbox)?;
        }
    }
    for event in fresh {
        index_event(conn, objects, &key, event, inbox)?;
    }
    let head = seq_to_sql(fresh.last().map_or(previous_head, |e| match e {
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
    kind: ArchiveRecordKind,
    id: String,
    attempt: Option<AttemptId>,
    label: String,
    parts: Vec<(ObjectRef, Format)>,
}

impl Record {
    fn new(kind: ArchiveRecordKind, id: impl Id, attempt: Option<AttemptId>) -> Self {
        Self {
            kind,
            id: id.to_string(),
            attempt,
            label: String::new(),
            parts: Vec::new(),
        }
    }

    fn export(export: &ExportRef, attempt: Option<AttemptId>) -> Self {
        let mut record = Self::new(ArchiveRecordKind::Export, export.id, attempt);
        record.label.clone_from(&export.kind);
        record.parts.push((export.descriptor_ref, Format::Text));
        record
    }

    fn message(
        kind: ArchiveRecordKind,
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
            match objects.get(reference.as_digest()) {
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
                self.kind.as_str(),
                self.id,
                event.id.to_string(),
                seq_to_sql(event.seq)?,
                event.recorded_at.as_millis()
            ],
        )?;
        let rowid: i64 = conn.query_row(
            "SELECT rowid FROM archive_records WHERE session=?1 AND kind=?2 AND id=?3",
            params![key, self.kind.as_str(), self.id],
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
    kind: ArchiveRecordKind,
    id: &str,
    attempt: AttemptId,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO archive_owners(session,kind,id,attempt) VALUES (?1,?2,?3,?4)",
        params![key, kind.as_str(), id, attempt.to_string()],
    )?;
    Ok(())
}

#[expect(
    clippy::match_same_arms,
    clippy::too_many_lines,
    reason = "the match lists every kind, with one commented arm per family that adds no record"
)]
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
            ArchiveRecordKind::MessageReceived,
            message.message_id,
            message.target_attempt_id.or(attributed),
            message.content_ref,
        )),
        Payload::MessageSent(message) => records.push(Record::message(
            ArchiveRecordKind::MessageSent,
            message.message_id,
            attributed,
            message.content_ref,
        )),
        Payload::NoteRecorded(note) => {
            let mut rec = Record::new(ArchiveRecordKind::Note, note.id, attributed);
            rec.parts.push((note.text_ref, Format::Text));
            if let Some(metadata) = &note.metadata {
                rec.label = Value::Object(metadata.clone()).to_string();
            }
            records.push(rec);
        }
        // Candidate predictions and their private inputs must never surface
        // through an archive tool or influence a later model prompt (#255).
        Payload::ExportRecorded(export)
            if event.actor == verona_model::refs::ActorRef::Harness
                && export.kind == ExportRef::DECISION_DATASET => {}
        Payload::ExportRecorded(export) => records.push(Record::export(export, attributed)),
        Payload::ContextTransitionCommitted(transition) => {
            for entry in &transition.entries {
                if let Some(record) = lineage::record(conn, key, event, entry, inbox, attributed)? {
                    records.push(record);
                }
            }
            for attempt in &transition.opened {
                if let Some(range) = &attempt.covers {
                    lineage::cover(conn, key, attempt.id, range)?;
                }
            }
            for outcome in &transition.outcomes {
                let mut record = Record::new(
                    ArchiveRecordKind::Outcome,
                    outcome.id,
                    Some(outcome.attempt_id),
                );
                record.parts.extend(
                    outcome
                        .narrative_ref
                        .into_iter()
                        .chain(outcome.structured_ref)
                        .map(|r| (r, Format::Text)),
                );
                record.parts.extend(
                    outcome
                        .projections
                        .iter()
                        .filter_map(|p| p.content_ref)
                        .map(|r| (r, Format::Message)),
                );
                records.push(record);
                for note in &outcome.notes {
                    if note.session_id == event.session_id {
                        owner(
                            conn,
                            key,
                            ArchiveRecordKind::Note,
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
        // Every other kind is listed, so a new kind does not compile until
        // it is placed. None of them adds an archive record.
        //
        // Session lifecycle and links are catalog facts, shown by
        // `verona sessions`, not records of the work.
        Payload::SessionCreated(_)
        | Payload::SessionChildStarted(_)
        | Payload::SessionChildOf(_)
        | Payload::SessionProjectAssigned(_)
        | Payload::SessionRenamed(_)
        | Payload::SessionResumed(_)
        | Payload::SessionSealed(_)
        | Payload::SessionContinuedFrom(_) => return Ok(()),
        // Configuration, policy and live controls are settings, not work.
        Payload::ConfigApplied(_)
        | Payload::PolicySelected(_)
        | Payload::ControlChanged(_)
        | Payload::GrantGiven(_)
        | Payload::GrantRevoked(_)
        | Payload::CancellationRequested(_) => return Ok(()),
        // The message itself is indexed from `message.received`.
        Payload::MessageDispositionRecorded(_) => return Ok(()),
        // Epochs, snapshots, workspace references and pressure measurements
        // are bookkeeping and hold no model-visible text.
        Payload::EpochStarted(_)
        | Payload::SnapshotRecorded(_)
        | Payload::WorkspaceRefRecorded(_)
        | Payload::PressureMeasured(_) => return Ok(()),
        // Model calls and tool work add no record of their own: what the
        // model wrote and what a tool returned enter the archive as the
        // content entries a context transition commits.
        Payload::InvocationPrepared(_)
        | Payload::InvocationDispatched(_)
        | Payload::InvocationCompleted(_)
        | Payload::InvocationFailed(_)
        | Payload::OperationRequested(_)
        | Payload::OperationStarted(_)
        | Payload::OperationCompleted(_)
        | Payload::OperationFailed(_)
        | Payload::OperationCancellationRequested(_)
        | Payload::OperationCancelled(_)
        | Payload::OperationOutcomeUnknown(_)
        | Payload::OperationTransferred(_)
        | Payload::OperationAdopted(_) => return Ok(()),
        // Proposals, verdicts and signals decide what happens to a scope.
        // The outcomes and entries that follow are indexed from the
        // transition that commits them.
        Payload::ProposalRecorded(_)
        | Payload::VerdictRecorded(_)
        | Payload::SignalRaised(_)
        | Payload::SignalResolved(_) => return Ok(()),
        // A learned rule reaches later work through promotion, not search:
        // the candidate status is the gate (spec 11.3).
        Payload::RuleCandidateRecorded(_) | Payload::RulePromoted(_) => return Ok(()),
    }
    let mut complete = true;
    for record in records {
        complete &= record.save(conn, objects, key, event)?;
    }
    if complete {
        conn.execute(
            "DELETE FROM archive_pending WHERE session=?1 AND seq=?2",
            params![key, seq_to_sql(event.seq)?],
        )?;
    } else {
        conn.execute(
            "INSERT OR IGNORE INTO archive_pending(session,seq) VALUES (?1,?2)",
            params![key, seq_to_sql(event.seq)?],
        )?;
    }
    Ok(())
}

// Index visible message text, including textual tool results.
#[expect(
    clippy::match_same_arms,
    reason = "each arm's comment says why its blocks are not message text"
)]
fn visible(blocks: &[ContentBlock], text: &mut Vec<String>) {
    for block in blocks {
        match block {
            ContentBlock::Text(block) => text.push(block.text.clone()),
            ContentBlock::ToolResult(result) => visible(&result.content, text),
            // Reasoning is the model's working, which providers may sign,
            // encrypt or hide.
            ContentBlock::Reasoning(_) => {}
            // Call arguments are tool input and may hold credentials.
            ContentBlock::ToolCall(_) | ContentBlock::ServerToolCall(_) => {}
            // Images and documents are media, which the archive does not
            // decode.
            ContentBlock::Image(_) | ContentBlock::Document(_) => {}
            // Provider-native payloads stay as the provider sent them, and
            // some, such as web search results, are encrypted.
            ContentBlock::ServerToolResult(_) | ContentBlock::Opaque(_) => {}
        }
    }
}

fn extract(object: &Object, format: Format) -> Option<String> {
    let raw = std::str::from_utf8(&object.bytes).ok()?;
    let media_type = &object.meta.media_type;
    if media_type
        .type_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("text"))
    {
        return Some(raw.to_owned());
    }
    // A `+json` structured syntax suffix (RFC 6839), as in `application/ld+json`.
    let json_suffix = media_type
        .subtype_name()
        .and_then(|name| name.rsplit_once('+'))
        .is_some_and(|(_, suffix)| suffix.eq_ignore_ascii_case("json"));
    if !media_type.is(&MediaType::JSON) && !json_suffix {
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
