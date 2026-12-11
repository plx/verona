//! Rewind within an open attempt (spec 8.6, 15.3), and what the
//! cut-and-extend operations share. Owned by #103.
//!
//! A rewind cuts back to a legal earlier point inside the attempt it runs in
//! and treats the removed range as a line of work to abandon. Its carry is
//! typically a lesson about what went wrong, followed by copies of the
//! removed entries that must stay (spec 4.6). No attempt is created, the
//! attempt it runs in stays the same open attempt, and descendants opened in
//! the removed range close as abandoned (spec 8.2).
//!
//! ```text
//! before: P, open(A2), useful_work, bad_work
//! after:  P, open(A2), useful_work, lesson_about_bad_work
//! ```
//!
//! A rewind is a proposal of kind `rewind`, decided under the session's
//! approval mode like any other lifecycle change (spec 7), even when it
//! closes nothing. It records the [`Trigger`] that prompted it and, when the
//! cut was chosen by one, the checkpoint (spec 15.3). The removed source head
//! is the revision's `previous_head`.
//!
//! Where the cut falls is chosen from the cuts the harness offers (spec 4.4),
//! which is policy and not decided here. This module turns a chosen cut into
//! a transition. The validator refuses a cut before the opening or succession
//! marker of an attempt that stays open (spec 5.4), so a rewind never
//! reactivates a closed attempt.
//!
//! # What a rewind does not roll back
//!
//! A context transition does not restore controls, grants, budgets,
//! messages, operations, or the workspace (spec 8.7, invariant 16). The
//! reducer applies a rewind to the context side of the session state only.

use std::collections::BTreeMap;

use crate::carry::anchor_open;
use crate::cut::{CutError, LegalCut, ProtocolRules};
use crate::entry::{ContextEntry, EntryBody};
use crate::id::{AttemptId, CheckpointId, EntryId, IdGen, RevisionId, SessionId};
use crate::operation::OperationDisposition;
use crate::policy::TransitionCost;
use crate::proposal::Proposal;
use crate::refs::{EntryRef, EventRef};
use crate::revision::Trigger;
use crate::scope::{AttemptClosure, ClosureDisposition};
use crate::state::SessionState;
use crate::transition::{
    ContextTransition, LifecycleDecision, NewEntry, TransitionDraft, TransitionError,
    TransitionOperation, derive_context,
};
use crate::tree::{AttemptStack, Path};

/// A request to rewind within the attempt it runs in (spec 8.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewind {
    /// The revision the caller believes is selected.
    pub expected_head: Option<RevisionId>,
    /// The new revision's id.
    pub revision_id: RevisionId,
    /// The chosen cut: the last entry kept. `None` keeps nothing, which is
    /// legal only when no attempt is open.
    pub after: Option<EntryId>,
    /// The checkpoint the cut was chosen by, if it was one.
    pub checkpoint: Option<CheckpointId>,
    /// What the abandoned line taught, added after the cut as new content
    /// (spec 15.3). May be empty.
    pub lessons: Vec<NewEntry>,
    /// A disposition for each outstanding operation anchored to a
    /// descendant the rewind closes (spec 12.2), by attempt.
    pub operations: BTreeMap<AttemptId, Vec<OperationDisposition>>,
    /// The accepted `rewind` proposal and its verdict.
    pub decision: LifecycleDecision,
    /// What prompted the rewind (spec 8.6).
    pub trigger: Trigger,
    /// What the cut costs, if the caller estimated it (spec 17).
    pub cost: Option<TransitionCost>,
    /// The event the transition will be committed as.
    pub defined_by: EventRef,
}

/// Rewinds: a cut back to `command.after`, then the lessons and the carry
/// set (spec 8.6).
///
/// The carry set follows the anchored-retention rule (spec 4.6): every
/// removed entry anchored to the session, or to an attempt that stays open,
/// is copied after the lessons in its original order, with ids from `ids`.
/// Descendants opened in the removed range close as abandoned, innermost
/// first.
///
/// # Errors
///
/// See [`derive_context`]. A cut that is not on the live path, that removes
/// nothing, or that falls before the marker of an attempt that stays open is
/// refused, as are operation dispositions for an attempt the rewind does not
/// close.
pub fn rewind<R: ProtocolRules + ?Sized, G: IdGen>(
    state: &SessionState,
    command: Rewind,
    rules: &R,
    ids: &G,
) -> Result<ContextTransition, TransitionError> {
    let session_id = state.session_id.ok_or(TransitionError::NoSession)?;
    let live = state.context.head().ok_or(TransitionError::NoEpoch)?;
    let before = live.stack()?;
    let basis = basis_of(live, command.after)?;
    let retained = basis.stack()?;
    let removed = live.after(&basis).unwrap_or_default();

    let mut operations = command.operations;
    let closed: Vec<AttemptClosure> = before
        .frames()
        .iter()
        .rev()
        .filter(|frame| !retained.is_open(frame.attempt_id))
        .map(|frame| AttemptClosure {
            attempt_id: frame.attempt_id,
            disposition: ClosureDisposition::Abandoned,
            reason_ref: None,
            outcome_id: None,
            operations: operations.remove(&frame.attempt_id).unwrap_or_default(),
            defined_by: command.defined_by,
        })
        .collect();
    if !operations.is_empty() {
        return Err(malformed(
            TransitionOperation::Rewind,
            "gives operation dispositions for an attempt it does not close",
        ));
    }

    let mut added = command.lessons;
    added.extend(carry_set(session_id, &removed, &retained, ids));
    let mut transition = derive_context(
        state,
        TransitionDraft {
            expected_head: command.expected_head,
            revision_id: command.revision_id,
            operation: TransitionOperation::Rewind,
            basis: command.after,
            added,
            scopes: Vec::new(),
            opened: Vec::new(),
            closed,
            outcomes: Vec::new(),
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

/// The shape a rewind must have, judged against its cut (spec 8.2, 8.6).
/// Called by the transition validator.
pub(crate) fn check(
    state: &SessionState,
    transition: &ContextTransition,
    cut: &LegalCut,
) -> Result<(), TransitionError> {
    let op = TransitionOperation::Rewind;
    if transition.trigger.is_none() {
        return Err(malformed(op, "must record its trigger"));
    }
    if cut.removed().is_empty() {
        return Err(malformed(op, "must remove something; an append adds"));
    }
    if !transition.opened.is_empty()
        || !transition.scopes.is_empty()
        || !transition.outcomes.is_empty()
    {
        return Err(malformed(op, "opens nothing and records no outcome"));
    }
    if transition.closed.iter().any(|closure| {
        closure.disposition != ClosureDisposition::Abandoned || closure.outcome_id.is_some()
    }) {
        return Err(malformed(
            op,
            "closes removed descendants as abandoned, with no outcome",
        ));
    }
    if transition.entries.iter().any(is_structure) {
        return Err(malformed(op, "adds lessons and carried copies only"));
    }
    check_target(state, transition, run_in(cut))
}

/// The attempt a rewind or fold runs in: the innermost attempt left open by
/// the cut, or `None` at the session level.
pub(crate) fn run_in(cut: &LegalCut) -> Option<AttemptId> {
    let retained = cut.basis().stack().ok()?;
    retained.top().map(|frame| frame.attempt_id)
}

/// A rewind or fold's proposal may name the attempt it runs in, and no
/// other (spec 7).
pub(crate) fn check_target(
    state: &SessionState,
    transition: &ContextTransition,
    runs_in: Option<AttemptId>,
) -> Result<(), TransitionError> {
    if let Some(target) = proposal_of(state, transition).and_then(|p| p.attempt_id)
        && Some(target) != runs_in
    {
        return Err(malformed(
            transition.operation,
            "names an attempt other than the one it runs in",
        ));
    }
    Ok(())
}

/// The proposal behind a transition, embedded or recorded earlier.
pub(crate) fn proposal_of<'a>(
    state: &'a SessionState,
    transition: &'a ContextTransition,
) -> Option<&'a Proposal> {
    match transition.decision.as_ref()? {
        LifecycleDecision::Embedded { proposal, .. } => Some(proposal),
        LifecycleDecision::Recorded { proposal_id } => state
            .context
            .proposal(*proposal_id)
            .map(|record| &record.proposal),
        LifecycleDecision::Signal { .. } => None,
    }
}

/// Whether an entry is lifecycle structure: a marker, or an original result.
pub(crate) fn is_structure(entry: &ContextEntry) -> bool {
    entry.body.is_scope_marker()
        || (matches!(entry.body, EntryBody::ScopeResult { .. }) && !entry.base.is_copy())
}

/// A copy of `entry` with a new id (spec 4.2). It keeps the entry's body and
/// retention and lists the entry in `derived_from`.
#[must_use]
pub fn copy_of(session_id: SessionId, entry: &ContextEntry, id: EntryId) -> NewEntry {
    NewEntry {
        id,
        retention: entry.base.retention,
        derived_from: vec![EntryRef {
            session_id,
            entry_id: entry.id(),
        }],
        body: entry.body.clone(),
    }
}

/// The carry set for `removed` (spec 4.6): a copy of every entry anchored to
/// the session or to an attempt in `open_after`, in the original order.
pub(crate) fn carry_set<G: IdGen>(
    session_id: SessionId,
    removed: &[&ContextEntry],
    open_after: &AttemptStack,
    ids: &G,
) -> Vec<NewEntry> {
    removed
        .iter()
        .filter(|entry| {
            entry
                .base
                .retention
                .anchor()
                .is_some_and(|anchor| anchor_open(anchor, open_after))
        })
        .map(|entry| copy_of(session_id, entry, ids.next_id()))
        .collect()
}

/// The path through `after`, or the error a cut there would get.
pub(crate) fn basis_of(live: &Path, after: Option<EntryId>) -> Result<Path, TransitionError> {
    Ok(live
        .prefix_through(after)
        .ok_or(CutError::NotOnPath { after })?)
}

pub(crate) const fn malformed(
    operation: TransitionOperation,
    reason: &'static str,
) -> TransitionError {
    TransitionError::Malformed { operation, reason }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply::{ApplyError, Payload};
    use crate::control::{ApprovalMode, ControlChange, DecisionKind, Grant, GrantScope};
    use crate::entry::Retention;
    use crate::fold::harness::{Rules, Session, obj, ses};
    use crate::fold::{Fold, fold};
    use crate::id::{CheckpointId, OperationId};
    use crate::message::{MessageReceived, MessageSent};
    use crate::operation::OperationRecord;
    use crate::outcome::Rung;
    use crate::proposal::ProposalKind;
    use crate::refs::ActorRef;
    use crate::revision::TriggerKind;
    use crate::scope::{Declaration, Scope};
    use crate::transition::{Succeed, succeed};

    fn command(s: &Session, after: Option<EntryId>, lessons: Vec<NewEntry>) -> Rewind {
        Rewind {
            expected_head: s.head(),
            revision_id: s.ids.next_id(),
            after,
            checkpoint: None,
            lessons,
            operations: BTreeMap::new(),
            decision: s.accept(ProposalKind::Rewind, s.stack().last().copied()),
            trigger: s.trigger(TriggerKind::Manual),
            cost: None,
            defined_by: s.next_at(),
        }
    }

    /// Worked example 15.3: rewind within an open attempt.
    #[test]
    fn rewind_within_an_open_attempt() {
        let mut s = Session::new();
        s.work(1);
        let a2 = s.enter("make the importer handle the new format");
        let useful = s.work(2);
        let user = s
            .content("do not touch the tests")
            .with_retention(Retention::SESSION);
        let user_id = user.id;
        let bad = s.append(vec![s.content("bad investigation"), user]);
        let removed_head = s.head();
        let before = s.live();

        let checkpoint: CheckpointId = s.ids.next_id();
        let lesson = s.content("the format is already handled");
        let lesson_id = lesson.id;
        let mut command = command(&s, Some(useful[1]), vec![lesson]);
        command.checkpoint = Some(checkpoint);
        let t = rewind(&s.state, command, &Rules, &s.ids).unwrap();
        let t = s.commit_transition(t);

        // after: P, open(A2), useful_work, lesson_about_bad_work, and the
        // user's correction carried.
        let live = s.live_entries();
        let keep = before.iter().position(|e| *e == useful[1]).unwrap() + 1;
        assert_eq!(s.live()[..keep], before[..keep]);
        assert_eq!(live[keep].id(), lesson_id);
        assert_eq!(
            live[keep + 1].base.derived_from,
            [EntryRef {
                session_id: ses(),
                entry_id: user_id
            }]
        );
        assert_eq!(live.len(), keep + 2);
        assert!(!s.live().contains(&bad[0]));

        // A2 remains the same open attempt; nothing closes.
        assert_eq!(s.stack().last(), Some(&a2));
        assert!(t.closed.is_empty() && t.opened.is_empty());
        // The transition records the removed source head and the checkpoint.
        assert_eq!(t.revision.previous_head, removed_head);
        assert_eq!(t.revision.basis, Some(useful[1]));
        assert_eq!(t.checkpoint, Some(checkpoint));
        assert_eq!(t.trigger.unwrap().kind, TriggerKind::Manual);
        // The abandoned material remains queryable.
        let tree = s.state.context.tree().unwrap();
        assert!(bad.iter().all(|e| tree.contains(*e)));
        assert!(s.state.context.revision(removed_head.unwrap()).is_some());
        assert_eq!(s.replay(), s.state);
    }

    /// Spec 8.2: a rewind closes the descendants it removes, as abandoned.
    #[test]
    fn rewind_closes_removed_descendants() {
        let mut s = Session::new();
        let a = s.enter("task");
        let useful = s.work(1)[0];
        let b = s.enter("dead end");
        s.work(2);
        // The rewind runs in A, the attempt its cut lands in.
        let mut into_a = command(&s, Some(useful), Vec::new());
        into_a.decision = s.accept(ProposalKind::Rewind, Some(a));
        let t = rewind(&s.state, into_a, &Rules, &s.ids).unwrap();
        let t = s.commit_transition(t);
        assert_eq!(s.stack(), [a]);
        assert_eq!(t.closed.len(), 1);
        let closure = s.state.context.closure(b).unwrap();
        assert_eq!(closure.disposition, ClosureDisposition::Abandoned);
        assert_eq!(closure.outcome_id, None);
        assert_eq!(s.replay(), s.state);
    }

    /// Spec 5.4: a rewind may not cut before the opening or succession
    /// marker of the attempt it runs in.
    #[test]
    fn rewind_never_reactivates_a_closed_attempt() {
        let mut s = Session::new();
        let a = s.enter("task");
        let work = s.work(1)[0];
        let old_scope = s.state.attempts.get(a).unwrap().scope_id;
        let successor = s
            .state
            .scopes
            .get(old_scope)
            .unwrap()
            .successor(s.scope_draft("revised", Declaration::Upfront));
        let succession = Succeed {
            expected_head: s.head(),
            revision_id: s.ids.next_id(),
            successor,
            attempt_id: s.ids.next_id(),
            marker_id: s.ids.next_id(),
            revised_goal: s.content("revised goal"),
            reason_ref: None,
            operations: Vec::new(),
            decision: s.accept(ProposalKind::Succeed, Some(a)),
            trigger: None,
            defined_by: s.next_at(),
        };
        s.commit_transition(succeed(&s.state, succession).unwrap());
        s.work(1);
        assert!(matches!(
            rewind(
                &s.state,
                command(&s, Some(work), Vec::new()),
                &Rules,
                &s.ids
            ),
            Err(TransitionError::Cut(CutError::ReactivatesAttempt { .. }))
        ));
    }

    /// Spec 7: a rewind is a `rewind` proposal even when it closes nothing,
    /// and it records its trigger.
    #[test]
    fn rewind_is_a_recorded_proposal() {
        let mut s = Session::new();
        let a = s.enter("task");
        let keep = s.work(1)[0];
        s.work(1);

        let mut t = rewind(
            &s.state,
            command(&s, Some(keep), Vec::new()),
            &Rules,
            &s.ids,
        )
        .unwrap();
        t.decision = None;
        assert!(matches!(
            s.refuse(t),
            ApplyError::Transition(TransitionError::MissingDecision)
        ));
        let mut t = rewind(
            &s.state,
            command(&s, Some(keep), Vec::new()),
            &Rules,
            &s.ids,
        )
        .unwrap();
        t.trigger = None;
        assert!(matches!(
            s.refuse(t),
            ApplyError::Transition(TransitionError::Malformed { .. })
        ));

        let mut wrong = command(&s, Some(keep), Vec::new());
        wrong.decision = s.accept(ProposalKind::Fold, Some(a));
        assert!(matches!(
            rewind(&s.state, wrong, &Rules, &s.ids),
            Err(TransitionError::WrongProposalKind { .. })
        ));
        let mut elsewhere = command(&s, Some(keep), Vec::new());
        elsewhere.decision = s.accept(ProposalKind::Rewind, Some(s.ids.next_id()));
        assert!(matches!(
            rewind(&s.state, elsewhere, &Rules, &s.ids),
            Err(TransitionError::Malformed { .. })
        ));

        // A rewind that removes nothing is an append, and is refused.
        let head = *s.live().last().unwrap();
        assert!(matches!(
            rewind(
                &s.state,
                command(&s, Some(head), Vec::new()),
                &Rules,
                &s.ids
            ),
            Err(TransitionError::Malformed { .. })
        ));
        // So is one that adds structure.
        let mut marker = command(&s, Some(keep), Vec::new());
        marker.lessons = vec![NewEntry::new(
            s.ids.next_id(),
            EntryBody::ScopeOpen {
                attempt_id: s.ids.next_id(),
            },
        )];
        assert!(rewind(&s.state, marker, &Rules, &s.ids).is_err());
        // And operation dispositions for an attempt it does not close.
        let mut stray = command(&s, Some(keep), Vec::new());
        stray.operations.insert(a, Vec::new());
        assert!(matches!(
            rewind(&s.state, stray, &Rules, &s.ids),
            Err(TransitionError::Malformed { .. })
        ));
        assert_eq!(s.replay(), s.state);
    }

    /// Invariant 16: context changes do not rewind controls, grants,
    /// accumulated costs, messages, operations, or the workspace.
    #[test]
    #[expect(
        clippy::many_single_char_names,
        reason = "the names follow the spec's sequences"
    )]
    fn context_changes_do_not_roll_back_session_state() {
        let mut s = Session::new();
        let a = s.enter("task");
        let keep = s.work(1)[0];
        s.commit(Payload::ControlChanged(ControlChange::ApprovalMode {
            decision: DecisionKind::LifecycleProposal,
            mode: ApprovalMode::AcceptAll,
        }))
        .unwrap();
        s.commit(Payload::ControlChanged(ControlChange::BudgetSpent {
            budget: "tokens".to_owned(),
            amount: 500,
        }))
        .unwrap();
        s.commit(Payload::GrantGiven(Grant {
            id: s.ids.next_id(),
            permits_ref: obj("write src/"),
            scope: GrantScope::Attempt { attempt_id: a },
            granted_by: ActorRef::User,
            defined_by: s.next_at(),
        }))
        .unwrap();
        s.commit(Payload::MessageReceived(MessageReceived {
            message_id: s.ids.next_id(),
            from: ActorRef::User,
            target_session_id: ses(),
            target_attempt_id: None,
            origin: None,
            in_reply_to: None,
            content_ref: obj("message"),
        }))
        .unwrap();
        s.commit(Payload::MessageSent(MessageSent {
            message_id: s.ids.next_id(),
            target_session_id: s.ids.next_id(),
            target_attempt_id: None,
            in_reply_to: None,
            content_ref: obj("reply"),
        }))
        .unwrap();
        let operation: OperationId = s.ids.next_id();
        s.commit(Payload::OperationRequested(OperationRecord::requested(
            operation,
            ses(),
            Some(a),
            None,
            obj("cargo test"),
        )))
        .unwrap();
        let w = s.work(3)[0];

        let outside = |s: &Session| {
            (
                s.state.controls.clone(),
                s.state.grants.clone(),
                s.state.inbox.clone(),
                s.state.outbox.clone(),
                s.state.operations.clone(),
                s.state.invocations.clone(),
                s.state.config.clone(),
            )
        };
        let snapshot = outside(&s);

        // A fold of the last entries.
        let f = s.ids.next_id();
        let projection = s.projection(Rung::RESULT);
        let projection_id = projection.id;
        let command_fold = Fold {
            expected_head: s.head(),
            revision_id: s.ids.next_id(),
            after: w,
            through: None,
            checkpoint: None,
            scope: Scope::new(s.scope_draft("settled", Declaration::Retroactive)),
            attempt_id: f,
            disposition: ClosureDisposition::Completed,
            reason_ref: None,
            outcome: s.outcome_with(f, vec![projection]),
            projection_id,
            result_entry_id: s.ids.next_id(),
            decision: s.accept(ProposalKind::Fold, Some(a)),
            trigger: s.trigger(TriggerKind::Pressure),
            cost: None,
            defined_by: s.next_at(),
        };
        let t = fold(&s.state, command_fold, &Rules, &s.ids).unwrap();
        s.commit_transition(t);
        assert_eq!(outside(&s), snapshot);

        // A rewind past the grant, the messages, and the operation.
        let t = rewind(
            &s.state,
            command(&s, Some(keep), Vec::new()),
            &Rules,
            &s.ids,
        )
        .unwrap();
        s.commit_transition(t);
        assert_eq!(outside(&s), snapshot);
        assert!(s.state.operations.get(operation).is_some());
        assert_eq!(s.replay(), s.state);
    }
}
