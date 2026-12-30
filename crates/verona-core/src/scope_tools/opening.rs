//! What a scope opened with, shown again after its context is rebuilt (#1320).
//!
//! A scope can open with manuals and with the contract that `scope_finish`
//! checks its result against. A retry cuts them away, and a compaction leaves
//! them behind, while both still apply. The model has to see them (spec 6.1),
//! so each adds them again: a retry inside the new attempt, and a compaction
//! in a load of its own after the rebuild. A handoff itself holds only authored
//! context and what retention requires (spec 10.3).
//!
//! The same load states each scope's goal and the handle of its attempt
//! (#1352). A retry says both in the message that opens the new attempt.
//!
//! Grants do not come back. They end with their attempt (spec 12.1).

use super::goals::how_to_read;
use super::materialize::StoreMaterializer;
use super::retry::{handles, opening_handle};
use crate::controls::{SettingsError, read_object};
use crate::r#loop::LoopError;
use crate::prepare::{MaterializeError, PrepareError, RequestCosts, load_item};
use crate::session::{EventDraft, Session};
use serde_json::Value;
use std::cmp::Reverse;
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
use verona_types::{BaselineTokens, MediaType};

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

/// The text of a scope's goal, which `object` holds: the full statement, or
/// what the working context shows, which is the brief if there is one (spec
/// 6.1). The engine stores a goal as a JSON string. A host that commits a scope
/// of its own can have stored plain text, which is shown as it is, also when it
/// reads as a JSON string (#683).
pub(super) fn goal_text(
    s: &Session,
    scope: &Scope,
    object: ObjectRef,
) -> Result<String, LoopError> {
    let stored = s.store().get(object.as_digest());
    let stored = stored.map_err(SettingsError::from)?;
    // The store keeps the media type of the first writer, so the engine's JSON
    // can be marked as plain text.
    let encoded = stored.meta.media_type == MediaType::JSON
        || matches!(
            scope.goal_authority(),
            ActorRef::Model { .. } | ActorRef::Harness | ActorRef::Command { .. }
        );
    if encoded && let Ok(text) = serde_json::from_slice(&stored.bytes) {
        return Ok(text);
    }
    // Bytes that are not text at all give the decoding error.
    String::from_utf8(stored.bytes).or_else(|_| Ok(read_object(s, object)?))
}

/// States the goal of an open attempt with its handle, which the content that
/// opens an attempt shows (spec 4.4). Also returns the notice for a goal that
/// is too large. What does not hold the full goal says how to read it, if the
/// model can (#1363).
fn goal(
    s: &Session,
    attempt: &ScopeAttempt,
    handle: &str,
    readable: bool,
) -> Result<(NewEntry, String), LoopError> {
    let scope = scope_of(s.state(), attempt)?;
    let how = if readable {
        format!(" {}", how_to_read(handle))
    } else {
        String::new()
    };
    let form = match scope.goal_brief_ref() {
        Some(_) => format!("{how} Its goal in brief"),
        None => " Its goal".to_owned(),
    };
    let object = scope.shown_goal_ref();
    let text = format!(
        "Attempt {handle} is still open.{form}:\n{}",
        goal_text(s, scope, object)?
    );
    let notice = format!(
        "Attempt {handle} is still open. Its goal is too large to show again in this context. The handoff may cover only part of it.{how}"
    );
    let entry = statement(s, attempt, object, text)?;
    Ok((entry, notice))
}

pub(super) fn scope_of<'s>(
    state: &'s SessionState,
    attempt: &ScopeAttempt,
) -> Result<&'s Scope, TransitionError> {
    state
        .scopes
        .get(attempt.scope_id)
        .ok_or(TransitionError::UnknownScope(attempt.scope_id))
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
    let scope = scope_of(state, attempt)?;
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
            let text = contract_text("scope", &schema);
            entries.insert(0, statement(s, attempt, object, text)?);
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

/// States the goal or the contract of a scope, which `object` holds. It also
/// names what the message that opened the scope, or revised its goal, came
/// from, such as the model's call. So a rule about untrusted evidence still
/// applies.
fn statement(
    s: &Session,
    attempt: &ScopeAttempt,
    object: ObjectRef,
    text: String,
) -> Result<NewEntry, LoopError> {
    let state = s.state();
    let mut opener = attempt;
    while let Some(earlier) = predecessor(state, opener)
        .filter(|a| a.scope_id == attempt.scope_id && a.opened_by.is_some())
    {
        opener = earlier;
    }
    let mut source_refs = vec![SourceRef::Object { object }];
    // The message comes first, right after the marker.
    source_refs.extend(
        opened_with(state, opener)
            .find_map(|entry| match &entry.body {
                EntryBody::Content { source_refs, .. } => Some(source_refs.clone()),
                EntryBody::Capability { .. }
                | EntryBody::ScopeOpen { .. }
                | EntryBody::ScopeSuccession { .. }
                | EntryBody::ScopeResult { .. } => None,
            })
            .unwrap_or_default(),
    );
    authored(s, &Item::text(Role::User, text), source_refs)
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

/// One thing that an open attempt has to show.
struct Found {
    /// The attempt, which the compaction closes.
    attempt: AttemptId,
    /// What gets room first. Within a kind, the innermost scope does.
    order: (Kind, Reverse<usize>),
    entry: NewEntry,
    /// Says that the entry is too large to show again.
    notice: Item,
}

impl Found {
    /// The notice as an entry. It names the sources of what it stands for.
    fn left_out(&self, s: &Session) -> Result<NewEntry, LoopError> {
        let source_refs = match &self.entry.body {
            EntryBody::Capability { capability_ref, .. } => vec![SourceRef::Object {
                object: *capability_ref,
            }],
            EntryBody::Content { source_refs, .. } => source_refs.clone(),
            #[expect(
                clippy::unreachable,
                reason = "`material` leaves the markers out, and every other entry shown is a manual or a message"
            )]
            EntryBody::ScopeOpen { .. }
            | EntryBody::ScopeSuccession { .. }
            | EntryBody::ScopeResult { .. } => unreachable!("markers are not shown"),
        };
        authored(s, &self.notice, source_refs)
    }
}

/// In the order in which they get room.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Goal,
    Contract,
    Manual,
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
    /// Chooses what fits in `limit`: the goals first, then the contracts, then
    /// the manuals, and each from the innermost scope outwards. An entry that is
    /// too large is left out whole, because half of a manual can mislead, and a
    /// notice says so. An entry also counts as too large when it leaves no room
    /// for the notices of those that come after it. `goals_readable` says
    /// whether the model is told how to read a full goal.
    pub(crate) fn fitting(
        s: &Session,
        limit: BaselineTokens,
        estimator: &dyn TokenEstimator,
        goals_readable: bool,
    ) -> Result<Self, LoopError> {
        let found = Self::all(s, goals_readable)?;
        let mut order: Vec<_> = (0..found.len()).collect();
        order.sort_by_key(|&i| found[i].order);
        let cost = |item: &Item| RequestCosts::item_tokens(item, estimator);
        let mut sizes = Vec::with_capacity(found.len());
        for one in &found {
            sizes.push((cost(&shown(s, &one.entry)?), cost(&one.notice)));
        }
        let mut later: BaselineTokens =
            sizes.iter().map(|(whole, notice)| *whole.min(notice)).sum();
        let mut tokens = BaselineTokens::ZERO;
        let mut chosen = vec![None; found.len()];
        for i in order {
            let (whole, notice) = sizes[i];
            later = later.saturating_sub(whole.min(notice));
            let room = limit.saturating_sub(tokens);
            let (size, added) = if whole.saturating_add(later) <= room {
                (whole, found[i].entry.clone())
            } else if notice <= room {
                (notice, found[i].left_out(s)?)
            } else {
                continue;
            };
            tokens = tokens.saturating_add(size);
            chosen[i] = Some(added);
        }
        let entries = found
            .iter()
            .zip(chosen)
            .filter_map(|(one, entry)| Some((one.attempt, entry?)))
            .collect();
        Ok(Self { entries, tokens })
    }

    /// Everything that the open attempts have to show.
    fn all(s: &Session, goals_readable: bool) -> Result<Vec<Found>, LoopError> {
        let state = s.state();
        let path = state.context.head().ok_or(LoopError::NoEpoch)?;
        let entries = path.entries();
        let active = capability::active(path);
        let carried: Vec<_> = entries.iter().copied().filter(|e| is_carried(e)).collect();
        let mut loaded = capability::active_among(carried.iter().copied());
        let handles = handles(s);
        let mut found = Vec::new();
        for (depth, id) in state.context.stack()?.attempt_ids().into_iter().enumerate() {
            let attempt = state
                .attempts
                .get(id)
                .ok_or(TransitionError::MalformedAttempt(id))?;
            let handle =
                opening_handle(&handles, id).ok_or(TransitionError::MalformedAttempt(id))?;
            let mut add = |kind, entry, notice| {
                found.push(Found {
                    attempt: id,
                    order: (kind, Reverse(depth)),
                    entry,
                    notice: Item::text(Role::User, notice),
                });
            };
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
            let (entry, notice) = goal(s, attempt, handle, goals_readable)?;
            add(Kind::Goal, entry, notice);
            for entry in own {
                let (kind, notice) = too_large(s, &entry)?;
                add(kind, entry, notice);
            }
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
        #[expect(
            clippy::unreachable,
            reason = "`material` leaves the markers out, and every other entry shown is a manual or a message"
        )]
        EntryBody::ScopeOpen { .. }
        | EntryBody::ScopeSuccession { .. }
        | EntryBody::ScopeResult { .. } => unreachable!("markers are not shown"),
    };
    Ok(item.map_err(|error| PrepareError::Materialize {
        entry: entry.id,
        error,
    })?)
}

/// Whether `entry` is a contract or a manual, and what tells the model that it
/// is too large to show again. [`goal`] does this for a goal.
fn too_large(s: &Session, entry: &NewEntry) -> Result<(Kind, String), LoopError> {
    Ok(match &entry.body {
        EntryBody::Capability { capability_ref, .. } => {
            let manual: Manual = read_object(s, *capability_ref)?;
            (
                Kind::Manual,
                format!(
                    "Capability {} still applies to this work, but its instructions are too large to show again in this context. The handoff may cover only part of them.",
                    manual.name
                ),
            )
        }
        EntryBody::Content { .. } => (
            Kind::Contract,
            "The JSON Schema for the structured result of an open scope is too large to show again in this context. scope_finish still checks the result against it.".to_owned(),
        ),
        #[expect(
            clippy::unreachable,
            reason = "`material` leaves the markers out, and every other entry shown is a manual or a message"
        )]
        EntryBody::ScopeOpen { .. }
        | EntryBody::ScopeSuccession { .. }
        | EntryBody::ScopeResult { .. } => unreachable!("markers are not shown"),
    })
}
