//! Materializing a scope's selected result and checking its placement (#392).
//!
//! The opening acknowledgment records which model call, if any, to answer
//! when the region collapses (spec 13.2). The result's content comes from
//! the selected projection. The engine stores rendered projections as user
//! items containing text, images or documents, the same canonical blocks a
//! tool result can contain. Placement is independent of that rendering.

use std::cell::RefCell;
use std::collections::HashMap;

use verona_content::block::ContentBlock;
use verona_content::item::{Item, Role};
use verona_model::cut::{CutError, ProtocolRules, protocol_group};
use verona_model::entry::{CapabilityAction, ContextEntry, EntryBody};
use verona_model::id::{AttemptId, EntryId, EpochId, InvocationId, ObjectRef, ProtocolGroupId};
use verona_model::invocation::{InvocationInput, WireDialect as RecordedDialect};
use verona_model::outcome::{Outcome, Rung};
use verona_model::proposal::ProposalSurface;
use verona_model::scope::ClosureDisposition;
use verona_model::state::SessionState;
use verona_provider::adapter::WireDialect;
use verona_provider_anthropic::cuts as messages;
use verona_provider_openai::cuts as responses;
use verona_store::objects::ObjectStore;
use verona_types::ToolCallId;
use verona_types::error::ErrorChain;

use crate::prepare::{
    Materialize, MaterializeError, MaterializedItem, ResultLowering, ScopeResultRef, load_item,
    sequence,
};

mod trace;

/// Materializes content from immutable objects and scope results from the
/// selected session state. A request never needs to rerun an operation.
#[derive(Clone, Copy)]
pub struct StoreMaterializer<'a> {
    store: &'a dyn ObjectStore,
    state: Option<&'a SessionState>,
    responses: bool,
}

impl std::fmt::Debug for StoreMaterializer<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreMaterializer").finish_non_exhaustive()
    }
}

/// The dialect an invocation in the journal was lowered in (spec 13.1).
///
/// An input records the dialect its adapter declared when it was prepared.
/// An input recorded before inputs carried it has none, and this falls back
/// to the rule the harness used then: the built-in OpenAI adapter speaks
/// Responses and every other adapter Messages. The adapter id never
/// overrides a recorded dialect, because an id names an adapter instance,
/// not its wire format.
pub(crate) fn recorded_dialect(input: &InvocationInput) -> WireDialect {
    match input.wire_dialect {
        Some(recorded) => from_recorded(recorded),
        None if input.adapter_id == *verona_types::OPENAI_ADAPTER => WireDialect::Responses,
        None => WireDialect::Messages,
    }
}

/// The journal's form of `dialect`, recorded with every invocation input.
pub(crate) const fn to_recorded(dialect: WireDialect) -> RecordedDialect {
    match dialect {
        WireDialect::Messages => RecordedDialect::Messages,
        WireDialect::Responses => RecordedDialect::Responses,
        WireDialect::ChatCompletions => RecordedDialect::ChatCompletions,
        WireDialect::Gemini => RecordedDialect::Gemini,
    }
}

const fn from_recorded(dialect: RecordedDialect) -> WireDialect {
    match dialect {
        RecordedDialect::Messages => WireDialect::Messages,
        RecordedDialect::Responses => WireDialect::Responses,
        RecordedDialect::ChatCompletions => WireDialect::ChatCompletions,
        RecordedDialect::Gemini => WireDialect::Gemini,
    }
}

impl<'a> StoreMaterializer<'a> {
    /// The materializer for ordinary content, which requires only the object store.
    #[must_use]
    pub const fn new(store: &'a dyn ObjectStore) -> Self {
        Self {
            store,
            state: None,
            responses: false,
        }
    }

    /// Includes the session's outcome, attempt and entry projections for
    /// materializing scope results.
    #[must_use]
    pub const fn with_state(mut self, state: &'a SessionState) -> Self {
        self.state = Some(state);
        self
    }

    /// Select the native trace and cut rules of the wire dialect that will
    /// lower this sequence. Responses has rules of its own. Every other
    /// dialect follows the Messages rules. Ask the adapter for its dialect
    /// ([`ProviderAdapter::dialect`]): provider configuration aliases can
    /// name any adapter, and an adapter's id does not name its format.
    ///
    /// [`ProviderAdapter::dialect`]: verona_provider::adapter::ProviderAdapter::dialect
    #[must_use]
    pub const fn with_dialect(mut self, dialect: WireDialect) -> Self {
        self.responses = match dialect {
            WireDialect::Responses => true,
            WireDialect::Messages | WireDialect::ChatCompletions | WireDialect::Gemini => false,
        };
        self
    }

    pub(crate) fn for_invocation(
        store: &'a dyn ObjectStore,
        state: &'a SessionState,
        invocation: Option<InvocationId>,
    ) -> Self {
        let materializer = Self::new(store).with_state(state);
        match invocation.and_then(|id| state.invocations.get(id)) {
            Some(record) => materializer.with_dialect(recorded_dialect(&record.input)),
            None => materializer,
        }
    }

    fn state(&self) -> Result<&'a SessionState, MaterializeError> {
        self.state.ok_or(MaterializeError::NoState)
    }

    fn render(
        self,
        entry: &ContextEntry,
        result: ScopeResultRef,
        outcome: &Outcome,
        disposition: ClosureDisposition,
        prospective_fold: bool,
    ) -> Result<ResultLowering, MaterializeError> {
        if outcome.id != result.outcome_id || outcome.attempt_id != result.represented_attempt_id {
            return Err(MaterializeError::ForeignOutcome);
        }
        let projection = outcome
            .projections
            .iter()
            .find(|p| p.id == result.projection_id)
            .ok_or(MaterializeError::MissingProjection {
                outcome: outcome.id,
                projection: result.projection_id,
            })?;
        let answer = if prospective_fold {
            None
        } else {
            self.opening_answer(result.represented_attempt_id)?
                .map(|(id, _)| id)
        };
        if projection.rung == Rung::TRACE {
            return self.trace(entry, outcome, projection, answer.as_ref(), disposition);
        }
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
            None => return Err(MaterializeError::NoRendering(projection.id)),
        };
        if item.role != Role::User
            || !item.content.iter().all(|block| {
                matches!(
                    block,
                    ContentBlock::Text(_) | ContentBlock::Image(_) | ContentBlock::Document(_)
                )
            })
        {
            return Err(MaterializeError::UnsupportedRendering(projection.id));
        }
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
    pub(crate) fn opening_answer(
        self,
        mut id: AttemptId,
    ) -> Result<Option<(ToolCallId, ProtocolGroupId)>, MaterializeError> {
        let state = self.state()?;
        loop {
            let attempt = state
                .attempts
                .get(id)
                .ok_or(MaterializeError::MissingAttempt(id))?;
            let Some(opened_by) = attempt.opened_by else {
                return Ok(None);
            };
            let tree = state
                .context
                .tree_containing(opened_by.entry_id)
                .ok_or(MaterializeError::MissingOpeningTree(id))?;
            let marker = tree
                .get(opened_by.entry_id)
                .ok_or(MaterializeError::MissingOpeningMarker(id))?;
            if let EntryBody::ScopeSuccession {
                from_attempt_id, ..
            } = marker.body
            {
                id = from_attempt_id;
                continue;
            }
            // A handoff's Finish proposal may itself come from a tool call.
            // Its continued attempts have fresh markers and no opening call.
            let is_enter_call = attempt.retry_of.is_none()
                && state
                    .context
                    .proposal_committed_at(attempt.defined_by)
                    .is_some_and(|proposal| {
                        proposal.kind == verona_model::proposal::ProposalKind::Enter
                            && proposal.surface == ProposalSurface::ToolCall
                    });
            if !is_enter_call && attempt.retry_of.is_none() {
                return Ok(None);
            }

            let revision = state
                .context
                .revision(attempt.started_revision_id)
                .ok_or(MaterializeError::MissingOpeningRevision(id))?;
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
                        .ok_or(MaterializeError::MissingOpeningPrefix)?;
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
                    return Err(MaterializeError::UnknownCall(id));
                }
            }
            if is_enter_call {
                return Err(MaterializeError::MissingAcknowledgment(id));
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
    fn capability(
        &self,
        entry: &ContextEntry,
        action: CapabilityAction,
        capability_ref: &ObjectRef,
    ) -> Result<Option<Item>, MaterializeError> {
        Ok(self
            .capability_item(entry, action, capability_ref)?
            .map(|request| request.item))
    }

    fn capability_item(
        &self,
        entry: &ContextEntry,
        action: CapabilityAction,
        reference: &ObjectRef,
    ) -> Result<Option<verona_provider::request::RequestItem>, MaterializeError> {
        Ok(self
            .capability_placement(entry, action, reference)?
            .map(|(item, _)| item))
    }

    fn capability_placement(
        &self,
        entry: &ContextEntry,
        action: CapabilityAction,
        reference: &ObjectRef,
    ) -> Result<Option<(verona_provider::request::RequestItem, ObjectRef)>, MaterializeError> {
        crate::capabilities::placement(self.store, entry.id(), action, *reference).map(Some)
    }

    fn delivered_manuals(
        &self,
        epoch: EpochId,
    ) -> Result<std::collections::BTreeSet<EntryId>, MaterializeError> {
        let Some(state) = self.state else {
            return Ok(std::collections::BTreeSet::new());
        };
        let (Some(session), Some(input)) = (
            state.session_id,
            crate::prepare::last_conversation_input(state, epoch),
        ) else {
            return Ok(std::collections::BTreeSet::new());
        };
        crate::capabilities::delivered_manuals(self.store, session, input)
            .map_err(|e| MaterializeError::Host(Box::new(e)))
    }

    fn content(
        &self,
        _entry: &ContextEntry,
        content_ref: &ObjectRef,
    ) -> Result<Item, MaterializeError> {
        load_item(self.store, content_ref)
    }

    fn scope_result(
        &self,
        entry: &ContextEntry,
        result: ScopeResultRef,
    ) -> Result<ResultLowering, MaterializeError> {
        let state = self.state()?;
        let closure = state
            .context
            .closure(result.represented_attempt_id)
            .filter(|c| c.outcome_id == Some(result.outcome_id))
            .ok_or(MaterializeError::MissingClosure(
                result.represented_attempt_id,
            ))?;
        let outcome = state
            .context
            .outcome(result.outcome_id)
            .ok_or(MaterializeError::MissingOutcome(result.outcome_id))?;
        self.render(entry, result, outcome, closure.disposition, false)
    }
}

/// Checks groups using their materialized contents, including a result
/// that a proposed transition is about to add.
#[derive(Debug)]
pub struct ScopeCutRules<'a> {
    materializer: StoreMaterializer<'a>,
    pending: Option<(&'a Outcome, ClosureDisposition)>,
    // The validator asks about many groups on the same before/after paths.
    items: RefCell<HashMap<Vec<EntryId>, CutSequence>>,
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
}

impl Materialize for ScopeCutRules<'_> {
    fn capability_placement(
        &self,
        entry: &ContextEntry,
        action: CapabilityAction,
        reference: &ObjectRef,
    ) -> Result<Option<(verona_provider::request::RequestItem, ObjectRef)>, MaterializeError> {
        self.materializer
            .capability_placement(entry, action, reference)
    }

    fn delivered_manuals(
        &self,
        epoch: EpochId,
    ) -> Result<std::collections::BTreeSet<EntryId>, MaterializeError> {
        self.materializer.delivered_manuals(epoch)
    }

    fn capability_item(
        &self,
        entry: &ContextEntry,
        action: CapabilityAction,
        reference: &ObjectRef,
    ) -> Result<Option<verona_provider::request::RequestItem>, MaterializeError> {
        self.materializer.capability_item(entry, action, reference)
    }

    fn capability(
        &self,
        entry: &ContextEntry,
        action: CapabilityAction,
        capability_ref: &ObjectRef,
    ) -> Result<Option<Item>, MaterializeError> {
        self.materializer.capability(entry, action, capability_ref)
    }

    fn content(
        &self,
        entry: &ContextEntry,
        content_ref: &ObjectRef,
    ) -> Result<Item, MaterializeError> {
        self.materializer.content(entry, content_ref)
    }

    fn scope_result(
        &self,
        entry: &ContextEntry,
        result: ScopeResultRef,
    ) -> Result<ResultLowering, MaterializeError> {
        if let Some((outcome, disposition)) =
            self.pending.filter(|(o, _)| o.id == result.outcome_id)
        {
            let prospective_fold = self
                .materializer
                .state()?
                .attempts
                .get(result.represented_attempt_id)
                .is_none();
            self.materializer
                .render(entry, result, outcome, disposition, prospective_fold)
        } else {
            self.materializer.scope_result(entry, result)
        }
    }
}

#[derive(Debug)]
struct CutSequence {
    items: Vec<MaterializedItem>,
    invalid_output: Option<EntryId>,
}

impl ScopeCutRules<'_> {
    fn materialized(
        &self,
        entries: &[&ContextEntry],
    ) -> Result<std::cell::Ref<'_, CutSequence>, CutError> {
        let key: Vec<_> = entries.iter().map(|e| e.id()).collect();
        let mut cache = self.items.borrow_mut();
        if let std::collections::hash_map::Entry::Vacant(slot) = cache.entry(key.clone()) {
            let segments = match entries.first() {
                Some(first) => sequence::materialize(entries, first.base.epoch_id, self).map_err(
                    |(entry, error)| CutError::ProtocolInput {
                        entry,
                        reason: ErrorChain::new(&error).to_string(),
                    },
                )?,
                None => Vec::new(),
            };
            let invalid_output = if self.materializer.responses {
                responses::invalid_prefix_item(
                    segments
                        .iter()
                        .flatten()
                        .map(|it| (it.group, &it.request.item)),
                )
                .and_then(|n| {
                    entries
                        .iter()
                        .zip(&segments)
                        .flat_map(|(e, items)| std::iter::repeat_n(e.id(), items.len()))
                        .nth(n)
                })
            } else {
                None
            };
            slot.insert(CutSequence {
                items: segments.into_iter().flatten().collect(),
                invalid_output,
            });
        }
        drop(cache);
        Ok(std::cell::Ref::map(self.items.borrow(), |cache| {
            &cache[&key]
        }))
    }
}

impl ProtocolRules for ScopeCutRules<'_> {
    fn check_rebuild(&self, sequence: &[&ContextEntry]) -> Result<(), CutError> {
        let Some(first) = sequence.first() else {
            return Ok(());
        };
        self.check_sequence(sequence)?;
        {
            let all = self.materialized(sequence)?;
            let items: Vec<_> = all.items.iter().map(|it| &it.request.item).collect();
            let complete = if self.materializer.responses {
                responses::trace_rounds_complete(&items)
            } else {
                messages::trace_rounds_complete(&items)
            };
            if !complete {
                return Err(CutError::ProtocolInput {
                    entry: first.id(),
                    reason: "incomplete native round in replacement epoch".into(),
                });
            }
        }
        // A selective rebuild must retain both sides of each live entering call,
        // positioned so that a later finish replaces only its own acknowledgment.
        for (i, entry) in sequence.iter().enumerate() {
            let EntryBody::ScopeOpen { attempt_id } = entry.body else {
                continue;
            };
            if self
                .materializer
                .state
                .is_none_or(|s| s.attempts.get(attempt_id).is_none())
            {
                continue;
            }
            let invalid = |reason: String| CutError::ProtocolInput {
                entry: entry.id(),
                reason,
            };
            let Some((call_id, group)) = self
                .materializer
                .opening_answer(attempt_id)
                .map_err(|e| invalid(ErrorChain::new(&e).to_string()))?
            else {
                continue;
            };
            let prefix = self.materialized(&sequence[..i])?;
            let mut unanswered = std::collections::BTreeSet::new();
            for it in prefix.items.iter().filter(|it| it.group == Some(group)) {
                let item = &it.request.item;
                unanswered.extend(item.tool_calls().map(|call| &call.id));
                for answer in item.tool_results() {
                    unanswered.remove(&answer.call_id);
                }
            }
            if unanswered != std::collections::BTreeSet::from([&call_id]) {
                return Err(invalid(
                    "the entering call and its sibling results must precede the rebuilt marker"
                        .into(),
                ));
            }
            drop(prefix);
            let ack = sequence
                .get(i + 1)
                .filter(|e| protocol_group(e) == Some(group));
            let answered = if let Some(ack) = ack {
                self.materialized(&[ack])?
                    .items
                    .iter()
                    .any(|it| it.request.item.tool_results().any(|r| r.call_id == call_id))
            } else {
                false
            };
            if !answered {
                return Err(invalid(
                    "the entering acknowledgment must follow the rebuilt marker".into(),
                ));
            }
        }
        Ok(())
    }

    fn check_sequence(&self, entries: &[&ContextEntry]) -> Result<(), CutError> {
        if let Some(entry) = self.materialized(entries)?.invalid_output {
            return Err(CutError::ProtocolInput {
                entry,
                reason: "invalid Responses function call or output".into(),
            });
        }
        Ok(())
    }

    fn group_complete(&self, group: ProtocolGroupId, sequence: &[&ContextEntry]) -> bool {
        let Ok(materialized) = self.materialized(sequence) else {
            return false;
        };
        let items = materialized
            .items
            .iter()
            .map(|item| (item.group, &item.request.item));
        if self.materializer.responses {
            responses::group_complete_in(group, items)
        } else {
            messages::group_complete_in(group, items)
        }
    }
}

#[cfg(test)]
mod tests;
