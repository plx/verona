//! Materializing a scope's selected result and checking its placement (#392).
//!
//! The opening acknowledgment records which model call, if any, to answer
//! when the region collapses (spec 13.2). The result's content comes from
//! the selected projection. The engine stores rendered projections as user
//! items containing text, images or documents, the same canonical blocks a
//! tool result can contain. Placement is independent of that rendering.

use std::cell::RefCell;
use std::collections::{HashMap, hash_map::Entry};

use verona_content::block::ContentBlock;
use verona_content::item::{Item, Role};
use verona_model::cut::{CutError, ProtocolRules, protocol_group};
use verona_model::entry::{ContextEntry, EntryBody};
use verona_model::id::{AttemptId, EntryId, ObjectRef, ProtocolGroupId};
use verona_model::outcome::Outcome;
use verona_model::proposal::ProposalSurface;
use verona_model::scope::ClosureDisposition;
use verona_model::state::SessionState;
use verona_provider_anthropic::cuts::MessagesRules;
use verona_store::objects::ObjectStore;

use crate::prepare::{Materialize, MaterializeError, ResultLowering, ScopeResultRef, load_item};

/// Materializes content from immutable objects and scope results from the
/// selected session state. A request never needs to rerun an operation.
#[derive(Clone, Copy)]
pub struct StoreMaterializer<'a> {
    store: &'a dyn ObjectStore,
    state: Option<&'a SessionState>,
}

impl std::fmt::Debug for StoreMaterializer<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreMaterializer").finish_non_exhaustive()
    }
}

impl<'a> StoreMaterializer<'a> {
    /// The materializer for ordinary content, which requires only the object store.
    #[must_use]
    pub const fn new(store: &'a dyn ObjectStore) -> Self {
        Self { store, state: None }
    }

    /// Includes the session's outcome, attempt and entry projections for
    /// materializing scope results.
    #[must_use]
    pub const fn with_state(mut self, state: &'a SessionState) -> Self {
        self.state = Some(state);
        self
    }

    fn state(&self) -> Result<&'a SessionState, MaterializeError> {
        self.state
            .ok_or_else(|| MaterializeError("scope results require session state".into()))
    }

    fn render(
        self,
        result: ScopeResultRef,
        outcome: &Outcome,
        disposition: ClosureDisposition,
        prospective_fold: bool,
    ) -> Result<ResultLowering, MaterializeError> {
        if outcome.id != result.outcome_id || outcome.attempt_id != result.represented_attempt_id {
            return Err(MaterializeError(
                "scope result belongs to a different outcome or attempt".into(),
            ));
        }
        let projection = outcome
            .projections
            .iter()
            .find(|p| p.id == result.projection_id)
            .ok_or_else(|| {
                MaterializeError(format!(
                    "outcome {} has no projection {}",
                    outcome.id, result.projection_id
                ))
            })?;
        let item = match projection.content_ref {
            Some(reference) => load_item(self.store, &reference)?,
            None if projection.selected_entries.is_empty()
                && projection.stated_facts.is_empty()
                && projection.elided == verona_model::outcome::Elided::default() =>
            {
                Item::text(
                    Role::User,
                    format!(
                        "Scope {} closed ({disposition:?}). Archived outcome {}.",
                        outcome.attempt_id, outcome.id
                    ),
                )
            }
            None => {
                return Err(MaterializeError(format!(
                    "projection {} requires a trace rendering",
                    projection.id
                )));
            }
        };
        if item.role != Role::User
            || !item.content.iter().all(|block| {
                matches!(
                    block,
                    ContentBlock::Text(_) | ContentBlock::Image(_) | ContentBlock::Document(_)
                )
            })
        {
            return Err(MaterializeError(format!(
                "projection {} must render user text, images or documents",
                projection.id
            )));
        }
        let answer = if prospective_fold {
            None
        } else {
            self.opening_answer(result.represented_attempt_id)?
                .map(|(id, _)| id)
        };
        Ok(match answer {
            Some(call_id) => ResultLowering::AnswersCall {
                call_id,
                content: item.content,
                is_error: disposition != ClosureDisposition::Completed,
            },
            None => ResultLowering::Placed(item),
        })
    }

    /// Follows successions back to the marker that owns their shared resume
    /// point. A retroactive scope has no opening call. A retry takes its own
    /// acknowledgment: its relationship to the old attempt does not select
    /// the earlier attempt's call.
    pub(super) fn opening_answer(
        self,
        mut id: AttemptId,
    ) -> Result<Option<(String, ProtocolGroupId)>, MaterializeError> {
        let state = self.state()?;
        let tree = state
            .context
            .tree()
            .ok_or_else(|| MaterializeError("missing entry tree".into()))?;
        loop {
            let attempt = state
                .attempts
                .get(id)
                .ok_or_else(|| MaterializeError(format!("missing attempt {id}")))?;
            let Some(opened_by) = attempt.opened_by else {
                return Ok(None);
            };
            let marker = tree
                .get(opened_by.entry_id)
                .ok_or_else(|| MaterializeError(format!("missing opening marker for {id}")))?;
            if let EntryBody::ScopeSuccession {
                from_attempt_id, ..
            } = marker.body
            {
                id = from_attempt_id;
                continue;
            }
            let is_enter_call = attempt.retry_of.is_none()
                && state
                    .context
                    .proposal_committed_at(attempt.defined_by)
                    .is_some_and(|proposal| proposal.surface == ProposalSurface::ToolCall);
            if !is_enter_call && attempt.retry_of.is_none() {
                return Ok(None);
            }

            let revision = state
                .context
                .revision(attempt.started_revision_id)
                .ok_or_else(|| MaterializeError(format!("missing opening revision for {id}")))?;
            let acknowledgment = revision
                .added
                .windows(2)
                .find(|ids| ids[0] == marker.id())
                .and_then(|ids| tree.get(ids[1]));
            if let Some(entry) = acknowledgment
                && let EntryBody::Content {
                    content_ref,
                    protocol_group_id: Some(group),
                    ..
                } = entry.body
            {
                let ack = load_item(self.store, &content_ref)?;
                if let [ContentBlock::ToolResult(answer)] = ack.content.as_slice()
                    && ack.role == Role::User
                {
                    // Sibling results may separate the call and the marker.
                    // The group and the recorded answer together identify the
                    // call without using its name or guessing the last call.
                    let prefix = tree
                        .path_to(marker.base.parent)
                        .ok_or_else(|| MaterializeError("missing opening prefix".into()))?;
                    for member in prefix
                        .iter_rev()
                        .filter(|e| protocol_group(e) == Some(group))
                    {
                        if let EntryBody::Content { content_ref, .. } = member.body {
                            let item = load_item(self.store, &content_ref)?;
                            if item.role == Role::Assistant
                                && item.tool_calls().any(|call| call.id == answer.call_id)
                            {
                                return Ok(Some((answer.call_id.clone(), group)));
                            }
                        }
                    }
                    return Err(MaterializeError(format!(
                        "opening acknowledgment for {id} answers an unknown call"
                    )));
                }
            }
            if is_enter_call {
                return Err(MaterializeError(format!(
                    "missing opening acknowledgment for {id}"
                )));
            }
            return Ok(None);
        }
    }

    /// The Anthropic legal-cut rules with the same materialization the next
    /// request uses. Missing required content makes the group fail validation.
    #[must_use]
    pub fn cut_rules(self) -> ScopeCutRules<'a> {
        ScopeCutRules {
            materializer: self,
            pending: None,
            items: RefCell::new(HashMap::new()),
        }
    }
}

impl Materialize for StoreMaterializer<'_> {
    fn content(
        &self,
        _entry: &ContextEntry,
        reference: &ObjectRef,
    ) -> Result<Item, MaterializeError> {
        load_item(self.store, reference)
    }

    fn scope_result(
        &self,
        _entry: &ContextEntry,
        result: ScopeResultRef,
    ) -> Result<ResultLowering, MaterializeError> {
        let state = self.state()?;
        let closure = state
            .context
            .closure(result.represented_attempt_id)
            .filter(|c| c.outcome_id == Some(result.outcome_id))
            .ok_or_else(|| {
                MaterializeError(format!(
                    "missing matching closure for {}",
                    result.represented_attempt_id
                ))
            })?;
        let outcome = state
            .context
            .outcome(result.outcome_id)
            .ok_or_else(|| MaterializeError(format!("missing outcome {}", result.outcome_id)))?;
        self.render(result, outcome, closure.disposition, false)
    }
}

/// Checks groups using their materialized contents, including a result
/// that a proposed transition is about to add.
#[derive(Debug)]
pub struct ScopeCutRules<'a> {
    materializer: StoreMaterializer<'a>,
    pending: Option<(&'a Outcome, ClosureDisposition)>,
    // The validator asks about many groups on the same before/after paths.
    items: RefCell<HashMap<EntryId, Item>>,
}

impl<'a> ScopeCutRules<'a> {
    /// Supplies the outcome before its closure has entered the journal.
    /// Retroactive folds can introduce and close the attempt at once.
    #[must_use]
    pub const fn with_outcome(
        mut self,
        outcome: &'a Outcome,
        disposition: ClosureDisposition,
    ) -> Self {
        self.pending = Some((outcome, disposition));
        self
    }

    fn item(&self, entry: &ContextEntry) -> Result<Option<Item>, MaterializeError> {
        match entry.body {
            EntryBody::Content { content_ref, .. } => {
                self.materializer.content(entry, &content_ref).map(Some)
            }
            EntryBody::ScopeResult {
                represented_attempt_id,
                outcome_id,
                projection_id,
            } => {
                let result = ScopeResultRef {
                    represented_attempt_id,
                    outcome_id,
                    projection_id,
                };
                let placement = if let Some((outcome, disposition)) =
                    self.pending.filter(|(o, _)| o.id == outcome_id)
                {
                    let new_attempt = self
                        .materializer
                        .state()?
                        .attempts
                        .get(represented_attempt_id)
                        .is_none();
                    self.materializer
                        .render(result, outcome, disposition, new_attempt)?
                } else {
                    self.materializer.scope_result(entry, result)?
                };
                Ok(Some(placement.into_item()))
            }
            EntryBody::ScopeOpen { .. }
            | EntryBody::ScopeSuccession { .. }
            | EntryBody::Capability { .. } => Ok(None),
        }
    }
}

impl ProtocolRules for ScopeCutRules<'_> {
    fn check_sequence(&self, sequence: &[&ContextEntry]) -> Result<(), CutError> {
        let mut items = self.items.borrow_mut();
        for &entry in sequence {
            if let Entry::Vacant(slot) = items.entry(entry.id())
                && let Some(item) = self.item(entry).map_err(|error| CutError::ProtocolInput {
                    entry: entry.id(),
                    reason: error.to_string(),
                })?
            {
                slot.insert(item);
            }
        }
        Ok(())
    }

    fn group_complete(&self, group: ProtocolGroupId, sequence: &[&ContextEntry]) -> bool {
        // LegalCut has resolved both complete sequences. The direct query
        // also works for callers testing a standalone, readable group.
        self.check_sequence(sequence).is_ok()
            && MessagesRules::new(&*self.items.borrow()).group_complete(group, sequence)
    }
}

#[cfg(test)]
mod tests;
