//! Select archived native items and visible trace facts. Owned by #403.
//!
//! Replay resolves each note through its defining operation (spec 3.2, 12.2).
//! The cached fallback already includes the facts only when its last text
//! block ends with the complete ordered footer at a line boundary. Keep
//! that block intact and attach the same sources as the native facts.

use verona_content::block::{ContentBlock, ToolResultBlock};
use verona_content::item::{Item, Role};
use verona_model::entry::ContextEntry;
use verona_model::id::{AttemptId, EntryId};
use verona_model::outcome::{Outcome, Projection};
use verona_model::refs::{EntryRef, SourceRef};
use verona_model::scope::ClosureDisposition;
use verona_model::transition::region::{CoveredRegion, RegionError};
use verona_provider::request::{Provenance, RequestItem};

use verona_types::ToolCallId;
use verona_types::error::ErrorChain;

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
            let text =
                crate::scope_tools::records::note_text(self.store, state, note).map_err(|e| {
                    MaterializeError(format!("trace note {}: {}", note.id, ErrorChain::new(&e)))
                })?;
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
        let region = if state.context.is_closed(id) {
            let entries = match state
                .covered_region(id)
                .map_err(|error| region_error(id, error))?
            {
                CoveredRegion::Fold(entries) | CoveredRegion::Scope(entries) => entries,
            };
            // The first reference must lead to the tree covering the
            // original endpoint, even after a rebuild.
            if entries.last().is_some_and(|end| !tree.contains(*end)) {
                return Err(MaterializeError(format!("missing covered path for {id}")));
            }
            entries
        } else {
            // A candidate fold has no attempt yet. Its validator checks the
            // precise bounds. An open attempt still owns its live suffix.
            let head = state
                .context
                .head()
                .and_then(verona_model::tree::Path::head_id);
            let path = tree
                .path_to(head)
                .ok_or_else(|| MaterializeError(format!("missing covered path for {id}")))?;
            let mut entries = path.entries().into_iter();
            if state.attempts.get(id).is_some() {
                let after = path
                    .stack()
                    .map_err(|error| MaterializeError(error.to_string()))?
                    .find(id)
                    .ok_or_else(|| MaterializeError(format!("missing covered attempt {id}")))?
                    .resume_point;
                if let Some(marker) = after
                    && !entries.any(|entry| entry.id() == marker)
                {
                    return Err(MaterializeError(format!("missing covered region for {id}")));
                }
            }
            entries.map(ContextEntry::id).collect()
        };
        let mut region = region.into_iter();
        let ids: Vec<EntryId> = refs
            .iter()
            .map(|r| {
                if state.session_id != Some(r.session_id)
                    || !region.any(|entry| entry == r.entry_id)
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

fn region_error(id: AttemptId, error: RegionError) -> MaterializeError {
    MaterializeError(match error {
        RegionError::MissingTree => "missing archive tree".into(),
        RegionError::MissingClosure | RegionError::MissingRevision => {
            format!("missing covered revision for {id}")
        }
        RegionError::MissingFoldEnd | RegionError::MissingPath => {
            format!("missing covered path for {id}")
        }
        RegionError::MissingAttempt | RegionError::MissingMarker => {
            format!("missing covered attempt {id}")
        }
        RegionError::MissingStart | RegionError::OutsidePath => {
            format!("missing covered region for {id}")
        }
        RegionError::Stack(error) => error.to_string(),
    })
}

fn cached_metadata(
    item: &Item,
    facts: &[MaterializedItem],
    elided: verona_model::outcome::Elided,
) -> bool {
    let Some(ContentBlock::Text(last)) = item.content.last() else {
        return false;
    };
    let mut lines = Vec::with_capacity(facts.len());
    for fact in facts {
        let [ContentBlock::Text(text)] = fact.request.item.content.as_slice() else {
            return false;
        };
        lines.push(text.text.as_str());
    }
    let footer = crate::scope_tools::trace::footer(lines, elided);
    last.text
        .strip_suffix(&footer)
        .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('\n'))
}
