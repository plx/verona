//! Select archived native items and visible trace facts. Owned by #403.

use verona_content::block::{ContentBlock, ToolResultBlock};
use verona_content::item::{Item, Role};
use verona_model::entry::ContextEntry;
use verona_model::id::{AttemptId, EntryId};
use verona_model::outcome::{Outcome, Projection};
use verona_model::refs::{EntryRef, SourceRef};
use verona_model::scope::ClosureDisposition;
use verona_provider::request::{Provenance, RequestItem};

use verona_types::error::ErrorChain;
use verona_types::{MediaType, ToolCallId};

use super::StoreMaterializer;
use crate::prepare::{MaterializeError, MaterializedItem, ResultLowering, load_item, sequence};

impl StoreMaterializer<'_> {
    pub(super) fn trace(
        self,
        entry: &ContextEntry,
        outcome: &Outcome,
        projection: &Projection,
        answer: Option<&ToolCallId>,
        disposition: ClosureDisposition,
    ) -> Result<ResultLowering, MaterializeError> {
        let archived = self.archived_items(outcome.attempt_id, &projection.selected_entries)?;
        let facts = self.facts(&projection.stated_facts)?;
        let seam = format!(
            "Trace of scope {}. Elided {} entries and {} failed operations.",
            outcome.attempt_id, projection.elided.entries, projection.elided.failed_operations
        );
        let place = |content: Vec<ContentBlock>| {
            let item = if let Some(call) = answer {
                let mut block = ToolResultBlock::new(call.clone(), content);
                block.is_error = disposition != ClosureDisposition::Completed;
                Item::user(vec![block.into()])
            } else {
                Item::user(content)
            };
            MaterializedItem::entry(
                entry,
                item,
                vec![SourceRef::Event {
                    event: projection.defined_by,
                }],
            )
        };
        let cached = projection
            .content_ref
            .map(|reference| {
                let mut item = load_item(self.store, &reference)?;
                if item.role != Role::User
                    || !item.content.iter().all(|block| {
                        matches!(
                            block,
                            ContentBlock::Text(_)
                                | ContentBlock::Image(_)
                                | ContentBlock::Document(_)
                        )
                    })
                {
                    return Err(MaterializeError(
                        "cached trace must contain user text, images or documents".into(),
                    ));
                }
                // The scope tool records its facts and elision as a complete
                // footer. Preserve it verbatim when consuming its own rendering.
                let includes_metadata = cached_metadata(&item, &facts, projection.elided);
                if !includes_metadata {
                    item.content.push(ContentBlock::text(&seam));
                }
                let mut placed = place(item.content);
                placed.sources.push(SourceRef::Object { object: reference });
                if includes_metadata {
                    placed
                        .sources
                        .extend(facts.iter().flat_map(|fact| fact.sources.iter().cloned()));
                    return Ok(vec![placed]);
                }
                let mut cached = vec![placed];
                cached.extend(facts.clone());
                Ok(cached)
            })
            .transpose()?;
        let items: Vec<_> = archived.iter().map(|i| &i.request.item).collect();
        let complete = if self.responses {
            verona_provider_openai::cuts::trace_rounds_complete(&items)
        } else {
            verona_provider_anthropic::cuts::trace_rounds_complete(&items)
        };
        if !complete || (archived.is_empty() && cached.is_some()) {
            let native = cached.ok_or_else(|| {
                MaterializeError(
                    "selected trace has an incomplete tool round and no cached rendering".into(),
                )
            })?;
            return Ok(ResultLowering::Trace {
                native,
                cached: None,
            });
        }
        let mut native = Vec::new();
        if answer.is_some() && !archived.is_empty() {
            native.push(place(vec![ContentBlock::text(format!(
                "Scope {} closed ({disposition:?}).",
                outcome.attempt_id
            ))]));
        }
        let trailing = if archived.is_empty() {
            place(vec![ContentBlock::text(seam)])
        } else {
            MaterializedItem::entry(
                entry,
                Item::text(Role::User, seam),
                vec![SourceRef::Event {
                    event: projection.defined_by,
                }],
            )
        };
        native.extend(archived);
        native.push(trailing);
        native.extend(facts);
        Ok(ResultLowering::Trace { native, cached })
    }

    fn archived_items(
        self,
        attempt: AttemptId,
        entries: &[EntryRef],
    ) -> Result<Vec<MaterializedItem>, MaterializeError> {
        let state = self.state()?;
        let tree = state
            .context
            .tree()
            .ok_or_else(|| MaterializeError("missing archive tree".into()))?;
        let selected = self.selected(attempt, entries)?;
        let expanded = sequence::materialize(&selected, tree.epoch_id(), &self)
            .map_err(|(id, error)| MaterializeError(format!("trace entry {id}: {error}")))?;
        let mut archived = Vec::new();
        for (reference, items) in entries.iter().zip(expanded) {
            for mut item in items {
                item.request.provenance = Provenance::Copy;
                item.sources
                    .insert(0, SourceRef::Entry { entry: *reference });
                archived.push(item);
            }
        }

        Ok(archived)
    }

    fn facts(
        self,
        notes: &[verona_model::refs::NoteRef],
    ) -> Result<Vec<MaterializedItem>, MaterializeError> {
        let state = self.state()?;
        let mut facts = Vec::new();
        for reference in notes {
            let note = state
                .notes
                .get(&reference.note_id)
                .filter(|_| Some(reference.session_id) == state.session_id)
                .ok_or_else(|| {
                    MaterializeError(format!("missing trace note {}", reference.note_id))
                })?;
            let object = self
                .store
                .get(note.text_ref.as_digest())
                .map_err(|e| MaterializeError(ErrorChain::new(&e).to_string()))?;
            let text = if object.meta.media_type == MediaType::JSON {
                serde_json::from_slice::<String>(&object.bytes)
                    .map_err(|e| MaterializeError(format!("trace note {}: {e}", note.id)))?
            } else {
                String::from_utf8(object.bytes)
                    .map_err(|e| MaterializeError(format!("trace note {}: {e}", note.id)))?
            };
            let mut sources = vec![
                SourceRef::Event {
                    event: note.defined_by,
                },
                SourceRef::Object {
                    object: note.text_ref,
                },
            ];
            sources.extend(note.source_refs.clone());
            facts.push(MaterializedItem {
                request: RequestItem::copy(
                    format!("note/{}", note.id),
                    Item::text(Role::User, text),
                ),
                sources,
                group: None,
            });
        }
        Ok(facts)
    }

    /// Obtain the actual ordered region immediately before this attempt's
    /// closure. For a prospective fold the model's fold validator additionally
    /// restricts the selected entries to the candidate's precise covered range.
    fn selected<'a>(
        &'a self,
        id: AttemptId,
        refs: &[EntryRef],
    ) -> Result<Vec<&'a ContextEntry>, MaterializeError> {
        if refs.is_empty() {
            return Ok(Vec::new());
        }
        let state = self.state()?;
        let tree = state
            .context
            .tree_containing(refs[0].entry_id)
            .ok_or_else(|| MaterializeError("missing archive tree".into()))?;
        let attempt = state.attempts.get(id);
        let (after, through) = if let Some(range) = attempt.and_then(|a| a.covers.as_ref()) {
            (Some(range.after.entry_id), Some(range.through.entry_id))
        } else {
            let head = if let Some(closure) = state.context.closure(id) {
                let previous = state
                    .context
                    .revisions()
                    .find(|r| r.defined_by == closure.defined_by)
                    .and_then(|r| r.previous_head)
                    .and_then(|r| state.context.revision(r))
                    .ok_or_else(|| {
                        MaterializeError(format!("missing covered revision for {id}"))
                    })?;
                previous.head
            } else {
                state
                    .context
                    .head()
                    .and_then(verona_model::tree::Path::head_id)
            };
            let after = if attempt.is_some() {
                // Succession replaces the active marker but retains the original
                // resume point. Replay the stack on the path before the closure.
                let path = tree
                    .path_to(head)
                    .ok_or_else(|| MaterializeError(format!("missing covered path for {id}")))?;
                let stack = path
                    .stack()
                    .map_err(|error| MaterializeError(error.to_string()))?;
                stack
                    .find(id)
                    .ok_or_else(|| MaterializeError(format!("missing covered attempt {id}")))?
                    .resume_point
            } else {
                None
            };
            (after, head)
        };
        let path = tree
            .path_to(through)
            .ok_or_else(|| MaterializeError(format!("missing covered path for {id}")))?;
        let entries = path.entries();
        let mut region = entries.into_iter();
        if let Some(marker) = after
            && !region.any(|entry| entry.id() == marker)
        {
            return Err(MaterializeError(format!("missing covered region for {id}")));
        }
        let ids: Vec<EntryId> = refs
            .iter()
            .map(|r| {
                if state.session_id != Some(r.session_id)
                    || !region.any(|entry| entry.id() == r.entry_id)
                {
                    return Err(MaterializeError(format!(
                        "entry {} is outside the ordered trace region for {id}",
                        r.entry_id
                    )));
                }
                Ok(r.entry_id)
            })
            .collect::<Result<_, _>>()?;
        ids.into_iter()
            .map(|id| {
                tree.get(id)
                    .ok_or_else(|| MaterializeError(format!("entry {id} is not in the entry tree")))
            })
            .collect()
    }
}

fn cached_metadata(
    item: &Item,
    facts: &[MaterializedItem],
    elided: verona_model::outcome::Elided,
) -> bool {
    let Some(ContentBlock::Text(last)) = item.content.last() else {
        return false;
    };
    let mut lines: Vec<_> = facts
        .iter()
        .filter_map(|fact| match &fact.request.item.content[..] {
            [ContentBlock::Text(text)] => Some(format!("Stated fact: {}", text.text)),
            _ => None,
        })
        .collect();
    lines.push(crate::scope_tools::trace::elision_text(elided));
    let footer = lines.join("\n");
    last.text
        .strip_suffix(&footer)
        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('\n'))
}
