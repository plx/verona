//! Retroactive fold, and golden-path traces (spec 6.4, 8.2, 8.6, 9.3,
//! 15.5). Owned by #103.
//!
//! A fold cuts back to a legal earlier point inside the attempt it runs in
//! and treats the removed range as finished work to settle. One transition
//! creates a scope and attempt declared `retroactive`, records the range the
//! attempt covers, records an outcome with projections, closes the attempt,
//! and leaves a `scope_result` entry. From then on the folded work is
//! indistinguishable from a scope that was planned.
//!
//! ```text
//! before: P, open(A3), w, call_1 (fails), call_2 (succeeds)
//! after:  P, open(A3), w, result(F)
//! ```
//!
//! A fold is a proposal of kind `fold`, decided under the session's approval
//! mode (spec 7), and records the [`Trigger`] that prompted it, such as a
//! corrected call or context pressure (spec 8.6).
//!
//! # A fold in the middle
//!
//! The covered range may end before the head. The entries after it are not
//! part of the folded work, so the fold copies them after the result, in
//! order: a change in the middle of the sequence is a cut at that point
//! followed by copies of what came after (spec 4.5). A copy never replays
//! provider-bound content, and the validator refuses a copy that would stand
//! in an open tool round. What that costs, the cache re-bill from the cut
//! and the bound reasoning in the copies, goes in the transition's `cost`
//! (spec 17).
//!
//! Anchored entries inside the covered range are carried after the result
//! like any other carry (spec 4.6), ahead of the copies of what came after.
//!
//! ```text
//! before: P, open(A3), w, x1, x2, y
//! after:  P, open(A3), w, result(F covers x1..x2), y'
//! ```
//!
//! # Traces
//!
//! A trace projection selects and does not synthesize (spec 9.3, invariant
//! 20). Its `selected_entries` are entries of the covered range that really
//! occurred, which the validator checks, and the adapter expands them as
//! copies when it lowers the result. Its `stated_facts` say what did not work
//! and why. Its `elided` count reports exactly the covered entries it left
//! out, so the lowered result can show a visible seam. [`covered`] gives the
//! range a fold would cover, for building the trace.

use crate::cut::{LegalCut, ProtocolRules};
use crate::entry::{ContextEntry, EntryBody};
use crate::id::{AttemptId, CheckpointId, EntryId, IdGen, ObjectRef, ProjectionId, RevisionId};
use crate::outcome::{ContractResult, Outcome, Projection, Rung};
use crate::policy::TransitionCost;
use crate::refs::{EntryRef, EventRef};
use crate::revision::Trigger;
use crate::rewind::{basis_of, carry_set, check_target, copy_of, malformed, run_in};
use crate::scope::{
    AttemptClosure, ClosureDisposition, CoveredRange, Declaration, Execution, Scope, ScopeAttempt,
};
use crate::state::SessionState;
use crate::transition::{
    ContextTransition, LifecycleDecision, NewEntry, TransitionDraft, TransitionError,
    TransitionOperation, derive_context,
};

/// A request to fold a range of the live context into a retroactive scope's
/// result (spec 8.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fold {
    /// The revision the caller believes is selected.
    pub expected_head: Option<RevisionId>,
    /// The new revision's id.
    pub revision_id: RevisionId,
    /// The chosen cut: the last entry kept before the covered range.
    pub after: EntryId,
    /// The last entry the fold covers. `None` covers through the head.
    pub through: Option<EntryId>,
    /// The checkpoint the cut was chosen by, if it was one.
    pub checkpoint: Option<CheckpointId>,
    /// The retroactive scope. Its `declared` must be
    /// [`Declaration::Retroactive`].
    pub scope: Scope,
    /// The retroactive attempt's id.
    pub attempt_id: AttemptId,
    /// How the folded work ended: completed, failed, or abandoned.
    pub disposition: ClosureDisposition,
    /// Why, if there is more to say.
    pub reason_ref: Option<ObjectRef>,
    /// The retroactive attempt's outcome. No field is mandatory (spec 9.1).
    pub outcome: Outcome,
    /// The projection of the outcome the result entry shows.
    pub projection_id: ProjectionId,
    /// The result entry's id.
    pub result_entry_id: EntryId,
    /// The accepted `fold` proposal and its verdict.
    pub decision: LifecycleDecision,
    /// What prompted the fold (spec 8.6).
    pub trigger: Trigger,
    /// What the cut costs, if the caller estimated it (spec 17).
    pub cost: Option<TransitionCost>,
    /// The event the transition will be committed as.
    pub defined_by: EventRef,
}

/// The entries a fold after `after` through `through` would cover, in
/// order. `None` covers through the head.
///
/// # Errors
///
/// Fails when no epoch has started, when `after` is not on the live path, or
/// when `through` is not on the live path after it.
pub fn covered(
    state: &SessionState,
    after: EntryId,
    through: Option<EntryId>,
) -> Result<Vec<&ContextEntry>, TransitionError> {
    let live = state.context.head().ok_or(TransitionError::NoEpoch)?;
    let basis = basis_of(live, Some(after))?;
    let removed = live.after(&basis).unwrap_or_default();
    let (covered, _) = split(&removed, through.or_else(|| live.head_id()))?;
    Ok(covered.to_vec())
}

/// Splits the removed entries into the covered range and what came after.
fn split<'a, 'b>(
    removed: &'b [&'a ContextEntry],
    through: Option<EntryId>,
) -> Result<(&'b [&'a ContextEntry], &'b [&'a ContextEntry]), TransitionError> {
    let position = removed
        .iter()
        .position(|entry| Some(entry.id()) == through)
        .ok_or_else(|| {
            malformed(
                TransitionOperation::Fold,
                "must cover at least one entry, ending on the live path after the cut",
            )
        })?;
    Ok(removed.split_at(position + 1))
}

/// Folds: a cut back to `command.after`, then the result entry for the
/// retroactive attempt, the carry set from the covered range, and copies of
/// the entries after the covered range (spec 8.2, 8.6).
///
/// The retroactive attempt is nested in the attempt the fold runs in. Copies
/// take their ids from `ids`.
///
/// # Errors
///
/// See [`derive_context`]. The cut must fall inside the attempt the fold runs
/// in, so that it removes no open marker, and the trace projections must
/// select only covered entries and report what they elided.
pub fn fold<R: ProtocolRules + ?Sized, G: IdGen>(
    state: &SessionState,
    command: Fold,
    rules: &R,
    ids: &G,
) -> Result<ContextTransition, TransitionError> {
    let session_id = state.session_id.ok_or(TransitionError::NoSession)?;
    let live = state.context.head().ok_or(TransitionError::NoEpoch)?;
    let basis = basis_of(live, Some(command.after))?;
    let removed = live.after(&basis).unwrap_or_default();
    let through = command.through.or_else(|| live.head_id());
    let (covered, tail) = split(&removed, through)?;
    let open_after = basis.stack()?;

    let mut added = vec![NewEntry::new(
        command.result_entry_id,
        EntryBody::ScopeResult {
            represented_attempt_id: command.attempt_id,
            outcome_id: command.outcome.id,
            projection_id: command.projection_id,
        },
    )];
    added.extend(carry_set(session_id, covered, &open_after, ids));
    added.extend(
        tail.iter()
            .map(|entry| copy_of(session_id, entry, ids.next_id())),
    );

    let entry_ref = |entry_id| EntryRef {
        session_id,
        entry_id,
    };
    let attempt = ScopeAttempt {
        id: command.attempt_id,
        scope_id: command.scope.id(),
        parent_attempt_id: open_after.top().map(|frame| frame.attempt_id),
        retry_of: None,
        continues: None,
        execution: Execution::Inline,
        opened_by: None,
        covers: Some(CoveredRange {
            after: entry_ref(command.after),
            through: entry_ref(covered[covered.len() - 1].id()),
        }),
        child_session_id: None,
        started_revision_id: command.revision_id,
        defined_by: command.defined_by,
    };
    let closure = AttemptClosure {
        attempt_id: command.attempt_id,
        disposition: command.disposition,
        reason_ref: command.reason_ref,
        outcome_id: Some(command.outcome.id),
        operations: Vec::new(),
        defined_by: command.defined_by,
    };
    let mut transition = derive_context(
        state,
        TransitionDraft {
            expected_head: command.expected_head,
            revision_id: command.revision_id,
            operation: TransitionOperation::Fold,
            basis: Some(command.after),
            added,
            scopes: vec![command.scope],
            opened: vec![attempt],
            closed: vec![closure],
            outcomes: vec![command.outcome],
            decision: Some(command.decision),
            trigger: Some(command.trigger),
            defined_by: command.defined_by,
        },
        rules,
    )?;
    transition.checkpoint = command.checkpoint;
    transition.cost = command.cost;
    Ok(transition)
}

/// The shape a fold must have, judged against its cut (spec 8.2, 8.6, 9.3).
/// Called by the transition validator.
#[expect(
    clippy::too_many_lines,
    reason = "one check per spec rule, in spec order"
)]
pub(crate) fn check(
    state: &SessionState,
    transition: &ContextTransition,
    cut: &LegalCut,
) -> Result<(), TransitionError> {
    let op = TransitionOperation::Fold;
    let session_id = state.session_id.ok_or(TransitionError::NoSession)?;
    if transition.trigger.is_none() {
        return Err(malformed(op, "must record its trigger"));
    }
    let ([scope], [attempt], [closure], [outcome]) = (
        transition.scopes.as_slice(),
        transition.opened.as_slice(),
        transition.closed.as_slice(),
        transition.outcomes.as_slice(),
    ) else {
        return Err(malformed(
            op,
            "must introduce, open, and close one retroactive attempt with one outcome",
        ));
    };
    if scope.declared() != Declaration::Retroactive
        || attempt.scope_id != scope.id()
        || closure.attempt_id != attempt.id
        || outcome.attempt_id != attempt.id
        || closure.outcome_id != Some(outcome.id)
    {
        return Err(malformed(
            op,
            "must open and close one retroactive attempt with one outcome",
        ));
    }

    // Spec 8.6: the cut falls inside the attempt the fold runs in, so no
    // open marker leaves. Judge the retained path, not the produced one: a
    // copied marker in the tail must not stand in for the one the cut
    // removed.
    let before = cut.from().stack()?;
    let retained = cut.basis().stack()?;
    if retained.attempt_ids() != before.attempt_ids()
        || cut.stack().attempt_ids() != before.attempt_ids()
    {
        return Err(malformed(op, "must cut inside the attempt it runs in"));
    }
    let runs_in = run_in(cut);
    let Some(after) = cut.after() else {
        return Err(malformed(op, "must keep an entry before the covered range"));
    };
    let removed = cut.removed();
    let Some(range) = &attempt.covers else {
        return Err(malformed(op, "must record the range it covers"));
    };
    if range.after
        != (EntryRef {
            session_id,
            entry_id: after,
        })
        || range.through.session_id != session_id
    {
        return Err(malformed(
            op,
            "covers a range that does not start at the cut",
        ));
    }
    let (covered, tail) = split(&removed, Some(range.through.entry_id))?;
    if attempt.parent_attempt_id != runs_in
        || attempt.execution != Execution::Inline
        || attempt.opened_by.is_some()
        || attempt.retry_of.is_some()
        || attempt.continues.is_some()
        || attempt.child_session_id.is_some()
        || attempt.started_revision_id != transition.revision.id
    {
        return Err(TransitionError::MalformedAttempt(attempt.id));
    }

    if !matches!(
        closure.disposition,
        ClosureDisposition::Completed | ClosureDisposition::Failed | ClosureDisposition::Abandoned
    ) {
        return Err(malformed(
            op,
            "must close as completed, failed, or abandoned",
        ));
    }
    if outcome
        .contract_check
        .as_ref()
        .is_some_and(|check| check.result == ContractResult::Unmet)
    {
        return Err(TransitionError::ContractUnmet(outcome.id));
    }

    // The result first, then carried copies from the covered range, then a
    // copy of each entry after it, in order.
    let entries = &transition.entries;
    let result_first = matches!(entries.first().map(|e| (&e.body, e.base.is_copy())),
        Some((EntryBody::ScopeResult { represented_attempt_id, .. }, false))
            if *represented_attempt_id == attempt.id);
    let Some(middle) = entries
        .len()
        .checked_sub(tail.len())
        .filter(|end| result_first && *end >= 1)
        .map(|end| &entries[1..end])
    else {
        return Err(malformed(
            op,
            "must add its result, the carry, and copies of what came after",
        ));
    };
    let copies_tail =
        entries[entries.len() - tail.len()..]
            .iter()
            .zip(tail)
            .all(|(copy, original)| {
                copy.base.derived_from
                    == [EntryRef {
                        session_id,
                        entry_id: original.id(),
                    }]
                    && copy.base.retention == original.base.retention
                    && copy.body == original.body
            });
    let carries_covered = middle.iter().all(|copy| {
        copy.base.is_copy()
            && copy.base.derived_from.iter().all(|source| {
                source.session_id == session_id && covered.iter().any(|e| e.id() == source.entry_id)
            })
    });
    if !copies_tail || !carries_covered {
        return Err(malformed(
            op,
            "must add its result, the carry, and copies of what came after",
        ));
    }

    for projection in &outcome.projections {
        check_trace(session_id, projection, covered)?;
    }
    check_target(state, transition, runs_in)
}

/// Invariant 20: a projection selects only entries that occurred, here the
/// covered range, and a trace reports exactly what it elided (spec 9.3).
fn check_trace(
    session_id: crate::id::SessionId,
    projection: &Projection,
    covered: &[&ContextEntry],
) -> Result<(), TransitionError> {
    let op = TransitionOperation::Fold;
    let mut seen = Vec::with_capacity(projection.selected_entries.len());
    for selected in &projection.selected_entries {
        let occurred = selected.session_id == session_id
            && covered.iter().any(|entry| entry.id() == selected.entry_id);
        if !occurred || seen.contains(&selected.entry_id) {
            return Err(malformed(
                op,
                "has a trace that selects an entry outside the covered range",
            ));
        }
        seen.push(selected.entry_id);
    }
    if projection.rung == Rung::TRACE {
        let left_out = covered.len() - seen.len();
        if u64::try_from(left_out).ok() != Some(projection.elided.entries) {
            return Err(malformed(
                op,
                "has a trace that does not report the entries it elided",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod harness;

#[cfg(test)]
mod tests;
