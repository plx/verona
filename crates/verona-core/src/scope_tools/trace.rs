//! Author trace selections against the actual range of a retroactive fold (#113).

use super::lifecycle::{DraftError, ScopeCall};
use super::materialize::StoreMaterializer;
use crate::controls::read_object;
use crate::prepare::sequence;
use crate::session::{Session, SessionError};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use verona_content::block::ContentBlock;
use verona_content::item::{Item, Role};
use verona_model::apply::{AnyEvent, Payload};
use verona_model::cut::{ProtocolRules, protocol_group};
use verona_model::entry::{ContextEntry, EntryBody};
use verona_model::event::EventKind;
use verona_model::fold::covered;
use verona_model::id::{EntryId, NoteId, OperationId, ProtocolGroupId, Seq};
use verona_model::operation::OperationState;
use verona_model::outcome::{Elided, Projection, Rung};
use verona_model::refs::{ActorRef, EntryRef, EventRef, NoteRef, SourceRef};
use verona_types::error::ErrorChain;

impl ScopeCall<'_> {
    pub(super) fn trace(
        &self,
        s: &Session,
        after: EntryId,
        actor: &ActorRef,
        at: EventRef,
    ) -> Result<Projection, DraftError> {
        let range = covered(s.state(), after, None)?;

        let mat = StoreMaterializer::for_invocation(s.store(), s.state(), Some(self.invocation));
        let groups = selected_groups(s, mat, &range, &self.call.arguments["trace_calls"])?;
        let mut chosen = Vec::new();
        let mut operations = BTreeSet::new();
        let mut omitted_failures = BTreeSet::new();
        let mut text = Vec::new();
        for entry in &range {
            let group = match entry.body {
                EntryBody::ScopeResult {
                    represented_attempt_id,
                    ..
                } if !groups.is_empty() => mat
                    .opening_answer(represented_attempt_id)
                    .map_err(|e| DraftError::Refuse(ErrorChain::new(&e).to_string()))?
                    .map(|(_, group)| group),
                _ => protocol_group(entry),
            };
            let selected = group.is_some_and(|g| groups.contains(&g));
            if selected {
                chosen.push(*entry);
            }
            if let EntryBody::Content { source_refs, .. } = &entry.body {
                for source in source_refs {
                    if let SourceRef::Operation { operation_id } = source {
                        operations.insert(*operation_id);
                        if !selected
                            && s.state()
                                .operations
                                .get(*operation_id)
                                .is_some_and(|o| o.state == OperationState::Failed)
                        {
                            omitted_failures.insert(*operation_id);
                        }
                    }
                }
            }
        }
        let selected_entries: Vec<_> = chosen
            .iter()
            .map(|entry| EntryRef {
                session_id: s.id(),
                entry_id: entry.id(),
            })
            .collect();
        if let Some(first) = chosen.first() {
            let items = sequence::materialize(&chosen, first.base.epoch_id, &mat).map_err(
                |(entry, error)| {
                    let error = ErrorChain::new(&error);
                    DraftError::Refuse(format!("trace entry {entry}: {error}"))
                },
            )?;
            for item in items.into_iter().flatten() {
                render_fallback(&item.request.item, &mut text);
            }
        }
        let facts = notes(s, &self.call.arguments["stated_notes"], &operations)?;
        let elided = Elided {
            entries: (range.len() - selected_entries.len()) as u64,
            failed_operations: omitted_failures.len() as u64,
        };
        text.push(footer(facts.iter().map(|(_, line)| line.as_str()), elided));
        Ok(Projection {
            id: s.next_id(),
            rung: Rung::TRACE,
            content_ref: Some(s.put_json(&Item::text(Role::User, text.join("\n")))?),
            selected_entries,
            stated_facts: facts.into_iter().map(|(reference, _)| reference).collect(),
            elided,
            authored_by: actor.clone(),
            first_hand: true,
            defined_by: at,
        })
    }
}

pub(super) fn footer<'a>(facts: impl IntoIterator<Item = &'a str>, elided: Elided) -> String {
    let mut lines: Vec<_> = facts
        .into_iter()
        .map(|text| format!("Stated fact: {text}"))
        .collect();
    lines.push(format!(
        "Trace omitted {} entries and {} failed operations.",
        elided.entries, elided.failed_operations
    ));
    lines.join("\n")
}

fn selected_groups(
    s: &Session,
    mat: StoreMaterializer<'_>,
    range: &[&ContextEntry],
    calls: &Value,
) -> Result<BTreeSet<ProtocolGroupId>, DraftError> {
    let requested: BTreeSet<_> = calls
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if requested.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut found = BTreeMap::new();
    for entry in range {
        let EntryBody::Content {
            content_ref,
            protocol_group_id: Some(group),
            ..
        } = entry.body
        else {
            continue;
        };
        let item: Item = read_object(s, content_ref)?;
        for call in item
            .tool_calls()
            .filter(|c| requested.contains(c.id.as_str()))
        {
            if found.insert(call.id.clone(), group).is_some() {
                return Err(DraftError::Refuse(format!(
                    "Ambiguous trace call {}.",
                    call.id
                )));
            }
        }
    }
    let rules = mat.cut_rules();
    let groups = requested
        .into_iter()
        .map(|id| {
            found.get(id).copied().ok_or_else(|| {
                DraftError::Refuse(format!("Call {id} is outside the covered range."))
            })
        })
        .collect::<Result<BTreeSet<_>, _>>()?;
    for &group in &groups {
        if !rules.group_complete(group, range) {
            return Err(DraftError::Refuse(
                "A selected trace call has no complete tool round in the covered range.".into(),
            ));
        }
    }
    Ok(groups)
}

/// Keep provider-bound reasoning and private block data out of a text fallback.
fn render_fallback(item: &Item, text: &mut Vec<String>) {
    for block in &item.content {
        match block {
            ContentBlock::Text(block) => text.push(block.text.clone()),
            ContentBlock::ToolCall(call) => {
                text.push(format!("{} {} {}", call.id, call.name, call.arguments));
            }
            ContentBlock::ToolResult(result) => {
                text.push(format!("Result for {}:", result.call_id));
                text.push(verona_permissions::provenance::TOOL_NOTICE.into());
                for part in &result.content {
                    match part {
                        ContentBlock::Text(t) => text.push(t.text.clone()),
                        ContentBlock::Image(_) => text.push("[image in archive]".into()),
                        ContentBlock::Document(_) => text.push("[document in archive]".into()),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

fn notes(
    s: &Session,
    requested: &Value,
    operations: &BTreeSet<OperationId>,
) -> Result<Vec<(NoteRef, String)>, DraftError> {
    let mut wanted = BTreeSet::new();
    for value in requested
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        #[expect(
            clippy::map_err_ignore,
            reason = "the id's error repeats the text, which the message has"
        )]
        wanted.insert(
            value
                .parse::<NoteId>()
                .map_err(|_| DraftError::Refuse(format!("Unknown note {value}.")))?,
        );
    }
    let mut facts = Vec::new();
    if wanted.is_empty() {
        return Ok(facts);
    }
    for row in s
        .env()
        .journal
        .read_events(&s.id(), Seq::ZERO)
        .map_err(SessionError::Journal)?
    {
        if row.kind != EventKind::NoteRecorded
            || !row
                .attribution
                .as_ref()
                .and_then(|a| a.operation_id)
                .is_some_and(|id| operations.contains(&id))
        {
            continue;
        }
        let seq = row.seq;
        if let AnyEvent::Known(event) =
            AnyEvent::from_raw(row).map_err(|source| SessionError::Decode { seq, source })?
            && let Payload::NoteRecorded(note) = event.data
            && wanted.remove(&note.id)
        {
            let line =
                super::records::note_text(s.store(), s.state(), &note).map_err(|source| {
                    DraftError::Engine(Box::new(crate::r#loop::LoopError::TraceNote {
                        note: note.id,
                        source,
                    }))
                })?;
            let reference = NoteRef {
                session_id: s.id(),
                note_id: note.id,
            };
            facts.push((reference, line));
        }
    }
    if let Some(missing) = wanted.first() {
        return Err(DraftError::Refuse(format!(
            "Note {missing} is outside the covered range."
        )));
    }
    Ok(facts)
}
