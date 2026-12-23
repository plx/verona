//! What a scope opened with, shown again after its context is rebuilt (#1320).
//!
//! A scope can open with manuals and with the contract that `scope_finish`
//! checks its result against. A retry cuts them away, and a compaction leaves
//! them behind, while both still apply. The model has to see them (spec 6.1),
//! so each adds them again: a retry inside the new attempt, and a compaction
//! in a load of its own after the rebuild. A handoff itself holds only authored
//! context and what retention requires (spec 10.3).
//!
//! Grants do not come back. They end with their attempt (spec 12.1).

use super::materialize::StoreMaterializer;
use crate::controls::read_object;
use crate::r#loop::LoopError;
use crate::prepare::{MaterializeError, PrepareError, RequestCosts, load_item};
use crate::session::{EventDraft, Session};
use serde_json::Value;
use std::collections::BTreeSet;
use verona_content::item::{Item, Role};
use verona_context::compaction::is_carried;
use verona_model::apply::Payload;
use verona_model::capability::{self, Manual};
use verona_model::cut::protocol_group;
use verona_model::entry::{Anchor, CapabilityAction, ContextEntry, EntryBody, Retention};
use verona_model::id::{AttemptId, EntryId, ObjectRef};
use verona_model::refs::{ActorRef, SourceRef};
use verona_model::rewind::copy_of;
use verona_model::scope::{Scope, ScopeAttempt};
use verona_model::state::SessionState;
use verona_model::transition::{Append, ContextTransition, NewEntry, TransitionError, append};
use verona_model::tree::Path;
use verona_tokens::estimator::TokenEstimator;
use verona_types::BaselineTokens;

/// How the model is told of a result contract. `opened` names what it closes.
pub(crate) fn contract_text(opened: &str, contract: &Value) -> String {
    format!(
        "Complete this {opened} with scope_finish. Its structured result must match this JSON Schema:\n{contract}"
    )
}

/// The attempt whose place `attempt` took: by a retry, by a handoff, or by
/// revising its goal, which only its opening marker records.
fn predecessor<'s>(state: &'s SessionState, attempt: &ScopeAttempt) -> Option<&'s ScopeAttempt> {
    let revised = || {
        let marker = attempt.opened_by?.entry_id;
        let marker = state.context.tree_containing(marker)?.get(marker)?;
        let EntryBody::ScopeSuccession {
            from_attempt_id, ..
        } = marker.body
        else {
            return None;
        };
        Some(from_attempt_id)
    };
    let id = attempt.retry_of.or(attempt.continues).or_else(revised)?;
    state.attempts.get(id)
}

/// The entries that `attempt` started with.
fn opened_with<'s>(
    state: &'s SessionState,
    attempt: &ScopeAttempt,
) -> impl Iterator<Item = &'s ContextEntry> {
    state
        .context
        .revision(attempt.started_revision_id)
        .into_iter()
        .flat_map(|opening| &opening.added)
        .filter_map(|id| state.context.tree_containing(*id)?.get(*id))
}

/// What `attempt` has to show besides its goal: the contract that applies now
/// and the manuals its scope opened with. `view` holds the entries that stay in
/// view. A manual in `loaded` is not repeated, and each one added joins it.
///
/// What the scope opened with lies in the region of its first attempt, which
/// has left the context or leaves with this change. The copies derive from it.
fn material(
    s: &Session,
    attempt: &ScopeAttempt,
    view: &[&ContextEntry],
    loaded: &mut BTreeSet<ObjectRef>,
) -> Result<Vec<NewEntry>, LoopError> {
    let state = s.state();
    let mut first = attempt;
    while let Some(earlier) = predecessor(state, first) {
        first = earlier;
    }
    // A fold's attempt never opened, and what it adds belongs to the parent.
    if first.opened_by.is_none() {
        return Ok(Vec::new());
    }
    let scope = state
        .scopes
        .get(attempt.scope_id)
        .ok_or(TransitionError::UnknownScope(attempt.scope_id))?;
    let contract = scope.outcome_contract_ref();
    let mut entries: Vec<_> = opened_with(state, first)
        .filter(|entry| match &entry.body {
            EntryBody::Capability { capability_ref, .. } => loaded.insert(*capability_ref),
            EntryBody::Content { source_refs, .. } => {
                contract.is_some_and(|object| source_refs.contains(&SourceRef::Object { object }))
            }
            EntryBody::ScopeOpen { .. }
            | EntryBody::ScopeSuccession { .. }
            | EntryBody::ScopeResult { .. } => false,
        })
        .map(|entry| copy_of(s.id(), entry, s.next_id()))
        .collect();
    // A command opens with a message that states its contract. The model states
    // one only in its own call to scope_enter or scope_succeed.
    if matches!(scope.goal_authority(), ActorRef::Model { .. })
        && let Some(object) = contract
    {
        let schema = read_object(s, object)?;
        if !call_states(s, first, &schema, view)? {
            entries.insert(0, statement(s, attempt, scope, object, &schema)?);
        }
    }
    Ok(entries)
}

/// Whether `view` holds the call that entered the scope, with this contract.
fn call_states(
    s: &Session,
    first: &ScopeAttempt,
    contract: &Value,
    view: &[&ContextEntry],
) -> Result<bool, LoopError> {
    let failed =
        |entry: EntryId| move |error: MaterializeError| PrepareError::Materialize { entry, error };
    let Some(marker) = first.opened_by else {
        return Ok(false);
    };
    let Some((id, group)) = StoreMaterializer::new(s.store())
        .with_state(s.state())
        .opening_answer(first.id)
        .map_err(failed(marker.entry_id))?
    else {
        return Ok(false);
    };
    for entry in view.iter().filter(|e| protocol_group(e) == Some(group)) {
        let EntryBody::Content { content_ref, .. } = &entry.body else {
            continue;
        };
        let item = load_item(s.store(), content_ref).map_err(failed(entry.id()))?;
        if item
            .tool_calls()
            .any(|call| call.id == id && call.arguments.get("outcome_contract") == Some(contract))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// States a contract that the model set. It names the call that set it, so a
/// rule about untrusted evidence still applies.
fn statement(
    s: &Session,
    attempt: &ScopeAttempt,
    scope: &Scope,
    object: ObjectRef,
    contract: &Value,
) -> Result<NewEntry, LoopError> {
    let state = s.state();
    let mut opener = attempt;
    while let Some(earlier) = predecessor(state, opener).filter(|a| a.scope_id == scope.id()) {
        opener = earlier;
    }
    let call = opened_with(state, opener).find_map(|entry| match &entry.body {
        EntryBody::Content { source_refs, .. } => source_refs
            .iter()
            .find(|source| matches!(source, SourceRef::Operation { .. }))
            .cloned(),
        EntryBody::Capability { .. }
        | EntryBody::ScopeOpen { .. }
        | EntryBody::ScopeSuccession { .. }
        | EntryBody::ScopeResult { .. } => None,
    });
    let mut source_refs = vec![SourceRef::Object { object }];
    source_refs.extend(call);
    let item = Item::text(Role::User, contract_text("scope", contract));
    authored(s, &item, source_refs)
}

/// An item that the harness writes for an attempt. [`added_by`] names the
/// attempt once its id is known.
fn authored(s: &Session, item: &Item, source_refs: Vec<SourceRef>) -> Result<NewEntry, LoopError> {
    Ok(NewEntry::new(
        s.next_id(),
        EntryBody::Content {
            content_ref: s.put_json(item)?,
            source_refs,
            origin_attempt_id: None,
            protocol_group_id: None,
        },
    ))
}

/// `entry` as `attempt` adds it. A message that the harness wrote names the
/// attempt as its origin, and a copied message keeps its own.
fn added_by(attempt: AttemptId, mut entry: NewEntry) -> NewEntry {
    if let EntryBody::Content {
        origin_attempt_id, ..
    } = &mut entry.body
    {
        origin_attempt_id.get_or_insert(attempt);
    }
    entry
}

/// What `successor`, a retry of `attempt`, adds to `bare`, the same retry
/// without it. The lost entries lie in the region that the retry replaces, or
/// in an earlier one. What stays in view, or is carried, is not repeated.
pub(super) fn for_retry(
    s: &Session,
    attempt: &ScopeAttempt,
    successor: AttemptId,
    bare: &ContextTransition,
) -> Result<Vec<NewEntry>, LoopError> {
    let retained = s
        .state()
        .context
        .head()
        .and_then(|path| path.prefix_through(bare.revision.basis))
        .ok_or(LoopError::NoEpoch)?;
    let view: Vec<_> = retained
        .entries()
        .into_iter()
        .chain(&bare.entries)
        .collect();
    let mut loaded = capability::active_among(view.iter().copied());
    let entries = material(s, attempt, &view, &mut loaded)?;
    Ok(entries
        .into_iter()
        .map(|entry| added_by(successor, entry))
        .collect())
}

/// Whether the host removed a manual since the scope last started afresh. A
/// compaction leaves the removal behind, so this looks at each context that
/// the attempt has worked in, newest first.
fn removed(state: &SessionState, attempt: &ScopeAttempt, manual: ObjectRef) -> bool {
    let mut attempt = attempt;
    let mut head = state.head_revision_id;
    loop {
        let path = head
            .and_then(|id| state.context.revision(id))
            .and_then(|r| state.context.epoch_tree(r.epoch_id)?.path_to(r.head));
        let last = path.iter().flat_map(Path::iter_rev).find_map(|e| {
            let EntryBody::Capability {
                action,
                capability_ref,
            } = e.body
            else {
                return None;
            };
            (capability_ref == manual).then_some(action)
        });
        if let Some(action) = last {
            return action == CapabilityAction::Remove;
        }
        // A retry starts with everything that the scope opened with.
        let earlier = predecessor(state, attempt).filter(|_| attempt.retry_of.is_none());
        let Some(earlier) = earlier else {
            return false;
        };
        if attempt.continues.is_some() {
            head = state
                .context
                .revision(attempt.started_revision_id)
                .and_then(|rebuild| rebuild.previous_head);
        }
        attempt = earlier;
    }
}

/// What the open attempts show again after a compaction, outermost first, and
/// what it adds to the size of the rebuilt context.
#[derive(Debug)]
pub(crate) struct Openings {
    /// Each entry with its attempt, which the compaction closes.
    pub(super) entries: Vec<(AttemptId, NewEntry)>,
    pub(crate) tokens: BaselineTokens,
}

impl Openings {
    /// Chooses what fits in `limit`: the contracts first, then the manuals from
    /// the innermost scope outwards. An entry that is too large is left out
    /// whole, because half of a manual can mislead, and a notice says so. An
    /// entry also counts as too large when it leaves no room for the notices
    /// of those that come after it.
    pub(crate) fn fitting(
        s: &Session,
        limit: BaselineTokens,
        estimator: &dyn TokenEstimator,
    ) -> Result<Self, LoopError> {
        let found = Self::all(s)?;
        let mut order: Vec<_> = (0..found.len()).collect();
        order.sort_by_key(|&i| {
            let (depth, _, entry) = &found[i];
            let manual = matches!(entry.body, EntryBody::Capability { .. });
            (manual, std::cmp::Reverse(*depth))
        });
        let cost = |item: &Item| RequestCosts::item_tokens(item, estimator);
        let mut sizes = Vec::with_capacity(found.len());
        for (_, _, entry) in &found {
            let (notice, _) = left_out(s, entry)?;
            sizes.push((cost(&shown(s, entry)?), cost(&notice)));
        }
        let mut later: BaselineTokens =
            sizes.iter().map(|(whole, notice)| *whole.min(notice)).sum();
        let mut tokens = BaselineTokens::ZERO;
        let mut chosen = vec![None; found.len()];
        for i in order {
            let entry = &found[i].2;
            let (whole, notice) = sizes[i];
            later = later.saturating_sub(whole.min(notice));
            let room = limit.saturating_sub(tokens);
            let (size, added) = if whole.saturating_add(later) <= room {
                (whole, entry.clone())
            } else if notice <= room {
                let (item, source_refs) = left_out(s, entry)?;
                (notice, authored(s, &item, source_refs)?)
            } else {
                continue;
            };
            tokens = tokens.saturating_add(size);
            chosen[i] = Some(added);
        }
        let entries = found
            .iter()
            .zip(chosen)
            .filter_map(|((_, attempt, _), entry)| Some((*attempt, entry?)))
            .collect();
        Ok(Self { entries, tokens })
    }

    /// Everything that the open attempts have to show, each with the depth of
    /// its attempt.
    fn all(s: &Session) -> Result<Vec<(usize, AttemptId, NewEntry)>, LoopError> {
        let state = s.state();
        let path = state.context.head().ok_or(LoopError::NoEpoch)?;
        let entries = path.entries();
        let active = capability::active(path);
        let carried: Vec<_> = entries.iter().copied().filter(|e| is_carried(e)).collect();
        let mut loaded = capability::active_among(carried.iter().copied());
        let mut found = Vec::new();
        for (depth, id) in state.context.stack()?.attempt_ids().into_iter().enumerate() {
            let attempt = state
                .attempts
                .get(id)
                .ok_or(TransitionError::MalformedAttempt(id))?;
            let mut own = material(s, attempt, &carried, &mut loaded)?;
            own.retain(|entry| {
                !matches!(entry.body, EntryBody::Capability { capability_ref, .. }
                    if removed(state, attempt, capability_ref))
            });
            // A manual that the host anchored to the attempt goes on with it.
            let anchor = Some(Anchor::Attempt(id));
            for entry in entries
                .iter()
                .filter(|e| e.base.retention.anchor() == anchor)
            {
                if let EntryBody::Capability { capability_ref, .. } = entry.body
                    && active.contains(&capability_ref)
                    && loaded.insert(capability_ref)
                {
                    own.push(copy_of(s.id(), entry, s.next_id()));
                }
            }
            found.extend(own.into_iter().map(|entry| (depth, id, entry)));
        }
        Ok(found)
    }

    /// The load to commit with the rebuild. `rebuilt` is the state after it.
    ///
    /// All entries land in the innermost region, so each is anchored to its own
    /// attempt (spec 4.6): it is carried when an inner scope closes, and leaves
    /// when its own does. `None` when there is nothing to show.
    pub(crate) fn draft(
        &self,
        s: &Session,
        rebuilt: &SessionState,
    ) -> Result<Option<EventDraft>, LoopError> {
        if self.entries.is_empty() {
            return Ok(None);
        }
        let added = self
            .entries
            .iter()
            .map(|(closed, entry)| {
                let successor = rebuilt
                    .attempts
                    .attempts()
                    .find(|attempt| attempt.continues == Some(*closed))
                    .ok_or(TransitionError::MalformedAttempt(*closed))?;
                let entry = added_by(successor.id, entry.clone());
                Ok(entry.with_retention(Retention::anchored_to(successor.id)))
            })
            .collect::<Result<_, TransitionError>>()?;
        let id = s.next_id();
        let load = append(
            rebuilt,
            Append {
                expected_head: rebuilt.head_revision_id,
                revision_id: s.next_id(),
                added,
                defined_by: s.event_ref(id),
            },
        )?;
        Ok(Some(EventDraft::new(
            id,
            ActorRef::Harness,
            Payload::ContextTransitionCommitted(Box::new(load)),
        )))
    }
}

/// The item that a request will hold for `entry`.
fn shown(s: &Session, entry: &NewEntry) -> Result<Item, LoopError> {
    let item = match &entry.body {
        EntryBody::Capability {
            action,
            capability_ref,
        } => crate::capabilities::materialize(s.store(), entry.id, *action, *capability_ref)
            .map(|request| request.item),
        EntryBody::Content { content_ref, .. } => load_item(s.store(), content_ref),
        EntryBody::ScopeOpen { .. }
        | EntryBody::ScopeSuccession { .. }
        | EntryBody::ScopeResult { .. } => unreachable!("an opening is a contract and manuals"),
    };
    Ok(item.map_err(|error| PrepareError::Materialize {
        entry: entry.id,
        error,
    })?)
}

/// Says that a manual or a contract is too large to show again. Returns the
/// message and its sources.
fn left_out(s: &Session, entry: &NewEntry) -> Result<(Item, Vec<SourceRef>), LoopError> {
    let (text, source_refs) = match &entry.body {
        EntryBody::Capability { capability_ref, .. } => {
            let manual: Manual = read_object(s, *capability_ref)?;
            (
                format!(
                    "Capability {} still applies to this work, but its instructions are too large to show again in this context. The handoff may cover only part of them.",
                    manual.name
                ),
                vec![SourceRef::Object {
                    object: *capability_ref,
                }],
            )
        }
        EntryBody::Content { source_refs, .. } => (
            "The JSON Schema for the structured result of an open scope is too large to show again in this context. scope_finish still checks the result against it.".to_owned(),
            source_refs.clone(),
        ),
        EntryBody::ScopeOpen { .. }
        | EntryBody::ScopeSuccession { .. }
        | EntryBody::ScopeResult { .. } => unreachable!("an opening is a contract and manuals"),
    };
    Ok((Item::text(Role::User, text), source_refs))
}
