//! Author trace selections against the actual range of a retroactive fold (#113).

use super::lifecycle::{DraftError, ScopeCall};
use super::materialize::StoreMaterializer;
use crate::controls::read_object;
use crate::prepare::{Materialize, ScopeResultRef};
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

impl ScopeCall<'_> {
    pub(super) fn trace(
        &self,
        s: &Session,
        after: EntryId,
        actor: &ActorRef,
        at: EventRef,
    ) -> Result<Projection, DraftError> {
        let range = covered(s.state(), after, None)?;
        let groups = selected_groups(s, &range, &self.call.arguments["trace_calls"])?;
        let mat = StoreMaterializer::new(s.store()).with_state(s.state());
        let mut selected_entries = Vec::new();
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
                    .map_err(|e| DraftError::Refuse(e.to_string()))?
                    .map(|(_, group)| group),
                _ => protocol_group(entry),
            };
            let selected = group.is_some_and(|g| groups.contains(&g));
            if selected {
                selected_entries.push(EntryRef {
                    session_id: s.id(),
                    entry_id: entry.id(),
                });
            }
            if let EntryBody::Content {
                source_refs,
                content_ref,
                ..
            } = &entry.body
            {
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
                if selected {
                    let item: Item = read_object(s, *content_ref)?;
                    render_fallback(&item, &mut text);
                }
            } else if selected
                && let EntryBody::ScopeResult {
                    represented_attempt_id,
                    outcome_id,
                    projection_id,
                } = entry.body
            {
                let result = mat
                    .scope_result(
                        entry,
                        ScopeResultRef {
                            represented_attempt_id,
                            outcome_id,
                            projection_id,
                        },
                    )
                    .map_err(|e| DraftError::Refuse(e.to_string()))?;
                render_fallback(&result.into_item(), &mut text);
            }
        }
        let stated_facts = notes(
            s,
            &self.call.arguments["stated_notes"],
            &operations,
            &mut text,
        )?;
        let elided = Elided {
            entries: (range.len() - selected_entries.len()) as u64,
            failed_operations: omitted_failures.len() as u64,
        };
        text.push(format!(
            "Trace omitted {} entries and {} failed operations.",
            elided.entries, elided.failed_operations
        ));
        Ok(Projection {
            id: s.next_id(),
            rung: Rung::TRACE,
            content_ref: Some(s.put_json(&Item::text(Role::User, text.join("\n")))?),
            selected_entries,
            stated_facts,
            elided,
            authored_by: actor.clone(),
            first_hand: true,
            defined_by: at,
        })
    }
}

fn selected_groups(
    s: &Session,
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
    let rules = StoreMaterializer::new(s.store())
        .with_state(s.state())
        .cut_rules();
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
    text: &mut Vec<String>,
) -> Result<Vec<NoteRef>, DraftError> {
    let mut wanted = BTreeSet::new();
    for value in requested
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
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
            let line: String = read_object(s, note.text_ref)?;
            text.push(format!("Stated fact: {line}"));
            facts.push(NoteRef {
                session_id: s.id(),
                note_id: note.id,
            });
        }
    }
    if let Some(missing) = wanted.first() {
        return Err(DraftError::Refuse(format!(
            "Note {missing} is outside the covered range."
        )));
    }
    Ok(facts)
}
