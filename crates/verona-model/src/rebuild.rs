//! Starting an epoch from a recorded replacement layout (spec 10.3, #241).
//!
//! The new epoch, its complete sequence and any attempt continuations belong to
//! one context transition. The source epoch remains available for inspection.

use crate::{
    cut::{CutError, ProtocolRules, protocol_group},
    entry::{ContextEntry, EntryBody, Retention},
    epoch::{Epoch, EpochReason},
    id::{EntryId, EpochId, ObjectRef, RevisionId},
    policy::TransitionCost,
    refs::{EntryRef, EventRef},
    revision::{ContextRevision, Trigger},
    scope::{AttemptClosure, ClosureDisposition, ScopeAttempt},
    state::SessionState,
    transition::{
        ContextTransition, LifecycleDecision, NewEntry, TransitionClass, TransitionError,
        TransitionOperation, place, validate_transition,
    },
    tree::{AttemptStack, EntryTree, Path},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
mod derivation;
#[cfg(test)]
mod tests;
use derivation::check_derivation;

const fn invalid(reason: &'static str) -> TransitionError {
    TransitionError::Malformed {
        operation: TransitionOperation::Rebuild,
        reason,
    }
}

/// Whether the open attempts keep their identities or continue in successors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Style {
    /// Reconstruct selected working context, keeping its open attempts.
    Selective,
    /// Replace working detail with authored context under fresh attempts.
    Handoff,
}

/// How a rebuilt entry uses its sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    /// Same material at a fresh position, or a re-emitted live marker.
    Copy,
    /// An existing, less detailed projection of the same outcome.
    CoarserRung,
    /// Content synthesized from several entries.
    Merged,
    /// A shared capability load moved to an enclosing region.
    Hoisted,
    /// Authored context based on the named material.
    Authored,
}

/// Destination and sources for one entry in the replacement layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Derivation {
    /// New entry's identity.
    pub entry: EntryId,
    /// Same-session sources, including archived entries when hoisting guidance.
    pub from: Vec<EntryRef>,
    /// The transformation applied.
    pub how: Method,
}

/// Why a live source has no placement in the new epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// Available in the prior epoch.
    Archived,
    /// Superseded by later information.
    Superseded,
    /// Guidance will be added again when its recorded trigger fires.
    Rederivable,
}

/// Disposition of an old entry absent from the new layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dropped {
    /// Old live entry.
    pub entry: EntryRef,
    /// Reason it could leave.
    pub disposition: Disposition,
}

/// Additional facts on the atomic transition. The revision's added entries are the complete
/// ordered layout. Its previous head is also the epoch's recorded rebuild source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// New immutable preamble and its originating revision.
    pub epoch: Epoch,
    /// Selected rebuild strategy.
    pub style: Style,
    /// One item for every new entry in layout order.
    pub derivation: Vec<Derivation>,
    /// Exactly the old live entries that did not supply an entry.
    pub dropped: Vec<Dropped>,
    /// Optional focus supplied by the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_ref: Option<ObjectRef>,
}

/// Host-selected replacement context. No policy or I/O runs inside the reducer.
#[derive(Debug, Clone)]
pub struct Rebuild {
    /// Compare-and-swap source revision.
    pub from_revision: RevisionId,
    /// Fresh epoch.
    pub to_epoch: EpochId,
    /// Fresh revision.
    pub revision_id: RevisionId,
    /// Frozen preamble to use for the new epoch.
    pub preamble_ref: ObjectRef,
    /// A context rebuild or a change to a frozen preamble component.
    pub reason: EpochReason,
    /// Selective or handoff.
    pub style: Style,
    /// Complete ordered layout, with each entry's derivation method and sources.
    pub layout: Vec<(NewEntry, Method)>,
    /// Prior live entries omitted from the derivation.
    pub dropped: Vec<Dropped>,
    /// Successor attempts for a handoff.
    pub opened: Vec<ScopeAttempt>,
    /// Continued predecessors with outstanding operation dispositions.
    pub closed: Vec<AttemptClosure>,
    /// Accepted decision for changes to the attempt stack.
    pub decision: Option<LifecycleDecision>,
    /// Why to pay for a complete replacement now.
    pub trigger: Trigger,
    /// Optional focus for the rebuilt context.
    pub focus_ref: Option<ObjectRef>,
    /// Estimated rebill and bound content no longer replayed.
    pub cost: TransitionCost,
    /// Commit event.
    pub defined_by: EventRef,
}

/// Derive and validate one complete replacement without changing the selected head.
///
/// # Errors
/// Returns a transition error for a stale source, unsafe protocol group, invalid
/// derivation, missing retained material, or inconsistent attempt lifecycle.
pub fn rebuild<R: ProtocolRules + ?Sized>(
    state: &SessionState,
    command: Rebuild,
    rules: &R,
) -> Result<ContextTransition, TransitionError> {
    let (added, derivation): (Vec<_>, Vec<_>) = command
        .layout
        .into_iter()
        .map(|(entry, how)| {
            let d = Derivation {
                entry: entry.id,
                from: entry.derived_from.clone(),
                how,
            };
            (entry, d)
        })
        .unzip();
    let entries = place(command.to_epoch, None, command.defined_by, added);
    let epoch = Epoch {
        id: command.to_epoch,
        session_id: command.defined_by.session_id,
        preamble_ref: command.preamble_ref,
        reason: command.reason,
        rebuilt_from: Some(command.from_revision),
        defined_by: command.defined_by,
    };
    let revision = ContextRevision {
        id: command.revision_id,
        epoch_id: command.to_epoch,
        head: entries.last().map(ContextEntry::id),
        previous_head: Some(command.from_revision),
        basis: None,
        added: entries.iter().map(ContextEntry::id).collect(),
        defined_by: command.defined_by,
    };
    let t = ContextTransition {
        operation: TransitionOperation::Rebuild,
        class: TransitionClass::Rebuild,
        revision,
        entries,
        rebuild: Some(Box::new(Record {
            epoch,
            style: command.style,
            derivation,
            dropped: command.dropped,
            focus_ref: command.focus_ref,
        })),
        scopes: Vec::new(),
        opened: command.opened,
        closed: command.closed,
        outcomes: Vec::new(),
        decision: command.decision,
        trigger: Some(command.trigger),
        checkpoint: None,
        cost: Some(command.cost),
        unwind_steps: Vec::new(),
    };
    validate_transition(state, &t, rules)?;
    Ok(t)
}

pub(crate) fn validate<R: ProtocolRules + ?Sized>(
    state: &SessionState,
    t: &ContextTransition,
    before: &AttemptStack,
    rules: &R,
) -> Result<(EntryTree, Path), TransitionError> {
    let rec = t
        .rebuild
        .as_ref()
        .ok_or_else(|| invalid("missing rebuild record"))?;
    let epoch = &rec.epoch;
    if state.context.epoch_tree(epoch.id).is_some()
        || epoch.id != t.revision.epoch_id
        || epoch.rebuilt_from.is_none()
        || epoch.rebuilt_from != t.revision.previous_head
        || epoch.defined_by != t.revision.defined_by
        || Some(epoch.session_id) != state.session_id
        || !matches!(
            epoch.reason,
            EpochReason::Rebuild | EpochReason::PreambleChange
        )
        || t.revision.basis.is_some()
        || t.trigger.is_none()
        || t.cost.is_none()
        || t.checkpoint.is_some()
        || !t.scopes.is_empty()
        || !t.outcomes.is_empty()
    {
        return Err(invalid("inconsistent epoch, revision, trigger or cost"));
    }
    let mut tree = EntryTree::new(epoch.id);
    let mut head = Path::empty(epoch.id);
    if !t.entries.is_empty() {
        head = tree.extend(&head, t.entries.clone())?;
    }
    let after = head.stack()?;
    check_stack(state, t, rec, before, &after)?;
    check_derivation(state, t, rec, &after)?;
    let sequence = head.entries();
    rules.check_rebuild(&sequence)?;
    let mut checked = BTreeSet::new();
    for entry in sequence.iter().copied() {
        if let Some(group) = protocol_group(entry)
            && checked.insert(group)
            && !rules.group_complete(group, &sequence)
        {
            return Err(CutError::CopyInOpenGroup {
                entry: entry.id(),
                group,
            }
            .into());
        }
    }
    Ok((tree, head))
}

fn check_stack(
    state: &SessionState,
    t: &ContextTransition,
    rec: &Record,
    before: &AttemptStack,
    after: &AttemptStack,
) -> Result<(), TransitionError> {
    if before.len() != after.len()
        || t.entries
            .iter()
            .any(|e| matches!(e.body, EntryBody::ScopeSuccession { .. }))
    {
        return Err(invalid(
            "must re-emit exactly one opening marker per live stack level",
        ));
    }
    match rec.style {
        Style::Selective
            if before.attempt_ids() != after.attempt_ids() || t.changes_lifecycle() =>
        {
            return Err(invalid("selective rebuild changes attempt identities"));
        }
        Style::Handoff => {
            if !before.is_empty()
                && let Some(proposal) = crate::rewind::proposal_of(state, t)
                && proposal.kind != crate::proposal::ProposalKind::Finish
            {
                return Err(invalid(
                    "continuing attempts requires their accepted finishing decision",
                ));
            }
            if !rec.derivation.iter().any(|d| d.how == Method::Authored) {
                return Err(invalid("handoff must include authored context"));
            }
            for (old, new) in before.frames().iter().zip(after.frames()) {
                let predecessor = state
                    .attempts
                    .get(old.attempt_id)
                    .ok_or_else(|| invalid("missing predecessor attempt"))?;
                if !t.opened.iter().any(|a| {
                    a.id == new.attempt_id
                        && a.continues == Some(old.attempt_id)
                        && a.scope_id == predecessor.scope_id
                        && a.defined_by == t.revision.defined_by
                }) || !t.closed.iter().any(|c| {
                    c.attempt_id == old.attempt_id
                        && c.disposition == ClosureDisposition::Continued
                        && c.outcome_id.is_none()
                        && c.defined_by == t.revision.defined_by
                }) {
                    return Err(invalid(
                        "handoff requires an ordered same-scope continuation at each level",
                    ));
                }
            }
        }
        Style::Selective => {}
    }
    let session_id = rec.epoch.session_id;
    for (old, new) in before.frames().iter().zip(after.frames()) {
        let source = EntryRef {
            session_id,
            entry_id: old.marker,
        };
        if !rec
            .derivation
            .iter()
            .any(|d| d.entry == new.marker && d.from == [source] && d.how == Method::Copy)
        {
            return Err(invalid(
                "opening marker must derive from its live predecessor marker",
            ));
        }
    }
    Ok(())
}
