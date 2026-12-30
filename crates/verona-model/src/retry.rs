//! Retry: a new attempt at the same purpose, placed so that failure notes do
//! not accumulate (spec 8.2, 8.5, 15.2). Owned by #103.
//!
//! A retry opens a fresh attempt of the earlier attempt's scope, linked to it
//! by `retry_of`, and closes the earlier attempt if it is still open. The
//! lesson from the earlier attempt goes *inside* the new attempt's region:
//!
//! ```text
//! P, open(A2), lesson(A1), new work
//! ```
//!
//! so that finishing A2 later yields `P, result(A2)`. Putting the lesson
//! before `open(A2)` would leave it outside the region A2's result replaces,
//! and repeated retries would accumulate failure notes in the parent context
//! (spec 8.5). A1's result, trace, and notes stay in the journal.
//!
//! # Placement
//!
//! `retry_of` is a provenance relationship, not a placement instruction
//! (spec 8.5, invariant 19). A retry may cut only where nothing but the
//! earlier attempt's own work is removed. [`RetryPlacement`] names the three
//! such places:
//!
//! - **The earlier attempt's resume point,** when it is the top open
//!   attempt. The retry closes it as failed or abandoned.
//! - **In place of its result,** when it has closed and its result entry is
//!   on the live path with no parent work after it: only entries the
//!   retry carries again, such as a user message anchored to the session,
//!   and the harness's own [`ScopeStatus`] messages, which it removes.
//! - **At the head,** removing nothing. A new attempt later in the context
//!   can share the same purpose without deleting anything.
//!
//! If the parent has progressed beyond the earlier result, retrying at the
//! earlier position would be a rewind of the intervening parent work. That
//! takes an explicit rewind to a checkpoint first, so the rewind shows in
//! history as its own transition. The validator refuses a retry that cuts
//! anywhere else.
//!
//! A retry never repeats an external effect: it opens an attempt and adds
//! entries, and does not touch the operations the earlier attempt ran,
//! beyond the dispositions its closure records (spec 12.2, invariant 19).

use crate::cut::{LegalCut, ProtocolRules};
use crate::entry::EntryBody;
use crate::id::{AttemptId, EntryId, IdGen, ObjectRef, RevisionId};
use crate::operation::OperationDisposition;
use crate::outcome::Outcome;
use crate::policy::TransitionCost;
use crate::proposal::ScopeStatus;
use crate::refs::{EntryRef, EventRef};
use crate::revision::Trigger;
use crate::rewind::{carry_set, is_structure, malformed, proposal_of};
use crate::scope::{AttemptClosure, ClosureDisposition, Execution, ScopeAttempt};
use crate::state::SessionState;
use crate::transition::{
    ContextTransition, LifecycleDecision, NewEntry, TransitionDraft, TransitionError,
    TransitionOperation, check_contract, derive_context,
};

/// Where a retry places the new attempt (spec 8.5). See the module
/// documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryPlacement {
    /// The earlier attempt is the top open attempt. Cut back to its resume
    /// point and close it.
    ResumePoint(Box<EarlierClosure>),
    /// The earlier attempt has closed. Cut to just before its result entry,
    /// which the new attempt replaces.
    InPlaceOfResult,
    /// After the current head, removing nothing.
    AtHead,
}

/// How a retry closes the earlier attempt when it is still open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarlierClosure {
    /// Failed or abandoned (spec 6.2).
    pub disposition: ClosureDisposition,
    /// Why, if there is more to say.
    pub reason_ref: Option<ObjectRef>,
    /// The earlier attempt's outcome, kept in the archive, if it has one. No
    /// result entry shows it.
    pub outcome: Option<Outcome>,
    /// A disposition for each outstanding operation anchored to the earlier
    /// attempt (spec 12.2).
    pub operations: Vec<OperationDisposition>,
}

/// A request to retry an attempt (spec 8.2, 8.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Retry {
    /// The revision the caller believes is selected.
    pub expected_head: Option<RevisionId>,
    /// The new revision's id.
    pub revision_id: RevisionId,
    /// The earlier attempt. The new attempt reuses its scope.
    pub retry_of: AttemptId,
    /// Where the new attempt goes.
    pub placement: RetryPlacement,
    /// The new attempt's id.
    pub attempt_id: AttemptId,
    /// The new opening marker's id.
    pub marker_id: EntryId,
    /// The opening acknowledgment, when the scope was entered through a tool
    /// call: it answers that call while the new attempt is open (spec 13.2).
    pub acknowledgment: Option<NewEntry>,
    /// What the earlier attempt taught, as new content inside the new
    /// attempt's region (spec 8.5).
    pub lessons: Vec<NewEntry>,
    /// The new attempt's initial work, after the carry set.
    pub initial: Vec<NewEntry>,
    /// The accepted `retry` proposal and its verdict.
    pub decision: LifecycleDecision,
    /// Why now.
    pub trigger: Option<Trigger>,
    /// What the cut costs, if the caller estimated it (spec 17).
    pub cost: Option<TransitionCost>,
    /// The event the transition will be committed as.
    pub defined_by: EventRef,
}

/// Retries an attempt: a cut to the chosen placement, then a fresh opening
/// marker, the acknowledgment, the lessons, the carry set, and the initial
/// work (spec 8.2, 8.5).
///
/// The carry set follows the anchored-retention rule (spec 4.6), with ids
/// from `ids`. It lands inside the new attempt's region, so the parent
/// context does not accumulate it.
///
/// # Errors
///
/// See [`derive_context`]. The earlier attempt must exist, and the placement
/// must be one of the three in [`RetryPlacement`] for its state.
pub fn retry<R: ProtocolRules + ?Sized, G: IdGen>(
    state: &SessionState,
    command: Retry,
    rules: &R,
    ids: &G,
) -> Result<ContextTransition, TransitionError> {
    let op = TransitionOperation::Retry;
    let session_id = state.session_id.ok_or(TransitionError::NoSession)?;
    let live = state.context.head().ok_or(TransitionError::NoEpoch)?;
    let before = live.stack()?;
    let earlier = state
        .attempts
        .get(command.retry_of)
        .ok_or_else(|| malformed(op, "names an attempt that does not exist"))?;

    let mut closed = Vec::new();
    let mut outcomes = Vec::new();
    let basis = match command.placement {
        RetryPlacement::ResumePoint(closure) => {
            let closure = *closure;
            let top = before
                .top()
                .filter(|top| top.attempt_id == command.retry_of)
                .ok_or_else(|| malformed(op, "cuts to the resume point of the top attempt only"))?;
            closed.push(AttemptClosure {
                attempt_id: command.retry_of,
                disposition: closure.disposition,
                reason_ref: closure.reason_ref,
                outcome_id: closure.outcome.as_ref().map(|o| o.id),
                operations: closure.operations,
                defined_by: command.defined_by,
            });
            outcomes.extend(closure.outcome);
            top.resume_point
        }
        RetryPlacement::InPlaceOfResult => {
            let result = live
                .entries()
                .into_iter()
                .rev()
                .find(|entry| represents(entry, command.retry_of))
                .ok_or_else(|| {
                    // The head takes only an attempt that has closed.
                    let reason = if state.context.is_closed(command.retry_of) {
                        "has no result of the earlier attempt to replace; retry at the head"
                    } else {
                        "has no result of the earlier attempt to replace"
                    };
                    malformed(op, reason)
                })?;
            result.base.parent
        }
        RetryPlacement::AtHead => live.head_id(),
    };
    let retained = live
        .prefix_through(basis)
        .ok_or(crate::cut::CutError::NotOnPath { after: basis })?;
    let parent = retained.stack()?.top().map(|frame| frame.attempt_id);
    let removed = live.after(&retained).unwrap_or_default();

    let mut added = vec![NewEntry::new(
        command.marker_id,
        EntryBody::ScopeOpen {
            attempt_id: command.attempt_id,
        },
    )];
    added.extend(command.acknowledgment);
    added.extend(command.lessons);
    added.extend(carry_set(session_id, &removed, &retained.stack()?, ids));
    added.extend(command.initial);

    let attempt = ScopeAttempt {
        id: command.attempt_id,
        scope_id: earlier.scope_id,
        parent_attempt_id: parent,
        retry_of: Some(command.retry_of),
        continues: None,
        execution: Execution::Inline,
        opened_by: Some(EntryRef {
            session_id,
            entry_id: command.marker_id,
        }),
        covers: None,
        child_session_id: None,
        started_revision_id: command.revision_id,
        defined_by: command.defined_by,
    };
    let mut transition = derive_context(
        state,
        TransitionDraft {
            expected_head: command.expected_head,
            revision_id: command.revision_id,
            operation: op,
            basis,
            added,
            scopes: Vec::new(),
            opened: vec![attempt],
            closed,
            outcomes,
            decision: Some(command.decision),
            trigger: command.trigger,
            defined_by: command.defined_by,
        },
        rules,
    )?;
    transition.cost = command.cost;
    Ok(transition)
}

/// Whether `entry` is a result standing for `attempt`.
fn represents(entry: &crate::entry::ContextEntry, attempt: AttemptId) -> bool {
    matches!(entry.body, EntryBody::ScopeResult { represented_attempt_id, .. }
        if represented_attempt_id == attempt)
}

/// The shape a retry must have, judged against its cut (spec 8.2, 8.5,
/// invariant 19). Called by the transition validator.
pub(crate) fn check(
    state: &SessionState,
    transition: &ContextTransition,
    cut: &LegalCut,
) -> Result<(), TransitionError> {
    let op = TransitionOperation::Retry;
    let [attempt] = transition.opened.as_slice() else {
        return Err(malformed(op, "must open exactly one attempt"));
    };
    let Some(retry_of) = attempt.retry_of else {
        return Err(malformed(op, "must link the new attempt by `retry_of`"));
    };
    let earlier = state
        .attempts
        .get(retry_of)
        .ok_or_else(|| malformed(op, "names an attempt that does not exist"))?;
    if !transition.scopes.is_empty() || attempt.scope_id != earlier.scope_id {
        return Err(malformed(op, "reuses the earlier attempt's scope"));
    }
    let entries = &transition.entries;
    if !matches!(entries.first().map(|e| &e.body),
        Some(EntryBody::ScopeOpen { attempt_id }) if *attempt_id == attempt.id)
        || entries.iter().skip(1).any(is_structure)
    {
        return Err(malformed(
            op,
            "must add its opening marker first and no other structure",
        ));
    }
    if let Some(target) = proposal_of(state, transition).and_then(|p| p.attempt_id)
        && target != retry_of
    {
        return Err(TransitionError::WrongProposalTarget {
            proposal: target,
            closed: retry_of,
        });
    }

    // Invariant 19: provenance authorizes only the three placements.
    let before = cut.from().stack()?;
    let removed = cut.removed();
    if before.is_open(retry_of) {
        let top = before
            .top()
            .map(|frame| (frame.attempt_id, frame.resume_point));
        if top != Some((retry_of, cut.after())) {
            return Err(malformed(
                op,
                "cuts to the resume point of the top attempt only",
            ));
        }
        let [closure] = transition.closed.as_slice() else {
            return Err(malformed(op, "must close the earlier attempt"));
        };
        if !matches!(
            closure.disposition,
            ClosureDisposition::Failed | ClosureDisposition::Abandoned
        ) {
            return Err(malformed(
                op,
                "must close the earlier attempt as failed or abandoned",
            ));
        }
        if transition.outcomes.len() > 1
            || closure.outcome_id.is_none() != transition.outcomes.is_empty()
        {
            return Err(malformed(
                op,
                "records at most the earlier attempt's outcome",
            ));
        }
        if let Some(outcome) = transition.outcomes.first() {
            check_contract(outcome)?;
        }
    } else {
        if !state.context.is_closed(retry_of) {
            return Err(malformed(
                op,
                "names an attempt that is neither open nor closed",
            ));
        }
        if !transition.closed.is_empty() || !transition.outcomes.is_empty() {
            return Err(malformed(
                op,
                "closes nothing when the earlier attempt has closed",
            ));
        }
        let in_place_of_result = removed.split_first().is_some_and(|(first, rest)| {
            represents(first, retry_of)
                && rest.iter().all(|entry| {
                    entry.base.retention.anchor().is_some()
                        || ScopeStatus::of(&entry.body).is_some()
                        || is_requesting_output(state, transition, entry)
                })
        });
        if !removed.is_empty() && !in_place_of_result {
            return Err(malformed(
                op,
                "would cut away parent work; rewind to a checkpoint first, or retry at the head",
            ));
        }
    }
    Ok(())
}

/// A tool proposal's own assistant output arrives after the context that
/// requested it. Only that invocation's original output at its frozen head
/// may be consumed along with the returned result. Sibling tool results and
/// earlier parent work still require a separate rewind.
fn is_requesting_output(
    state: &SessionState,
    transition: &ContextTransition,
    entry: &crate::entry::ContextEntry,
) -> bool {
    use crate::proposal::ProposalSurface;
    use crate::refs::{ActorRef, SourceRef};

    let Some(proposal) = proposal_of(state, transition) else {
        return false;
    };
    let ActorRef::Model {
        invocation_id: Some(id),
    } = proposal.proposed_by
    else {
        return false;
    };
    let EntryBody::Content {
        protocol_group_id: Some(_),
        source_refs,
        ..
    } = &entry.body
    else {
        return false;
    };
    proposal.surface == ProposalSurface::ToolCall
        && !entry.base.is_copy()
        && source_refs.as_slice() == [SourceRef::Invocation { invocation_id: id }]
        && state
            .invocations
            .get(id)
            .and_then(|i| state.context.revision(i.input.context_revision_id))
            .is_some_and(|frozen| frozen.head == entry.base.parent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply::{ApplyError, Payload};
    use crate::entry::Retention;
    use crate::fold::harness::{Rules, Session, obj, result_of, ses};
    use crate::id::OperationId;
    use crate::operation::OperationRecord;
    use crate::proposal::ProposalKind;
    use crate::revision::TriggerKind;
    use crate::rewind::{Rewind, rewind};
    use std::collections::BTreeMap;

    fn command(s: &Session, retry_of: AttemptId, placement: RetryPlacement) -> Retry {
        Retry {
            expected_head: s.head(),
            revision_id: s.ids.next_id(),
            retry_of,
            placement,
            attempt_id: s.ids.next_id(),
            marker_id: s.ids.next_id(),
            acknowledgment: None,
            lessons: vec![s.content("lesson from the earlier attempt")],
            initial: vec![s.content("new work")],
            decision: s.accept(ProposalKind::Retry, Some(retry_of)),
            trigger: None,
            cost: None,
            defined_by: s.next_at(),
        }
    }

    fn give_up() -> RetryPlacement {
        RetryPlacement::ResumePoint(Box::new(EarlierClosure {
            disposition: ClosureDisposition::Failed,
            reason_ref: Some(obj("the strategy cannot work")),
            outcome: None,
            operations: Vec::new(),
        }))
    }

    /// Worked example 15.2: retry at the same position, from a current R5
    /// with no intervening parent work.
    #[test]
    fn retry_at_the_same_position() {
        let mut s = Session::new();
        let p = s.work(2);
        let a1 = s.enter("use installed tools");
        s.work(2);
        s.finish(ClosureDisposition::Failed);
        // R5: P, result(A1)
        let r5 = s.head();
        assert_eq!(result_of(s.live_entries().last().unwrap()), Some(a1));

        let command = command(&s, a1, RetryPlacement::InPlaceOfResult);
        let a2 = command.attempt_id;
        let marker = command.marker_id;
        let lesson = command.lessons[0].id;
        let initial = command.initial[0].id;
        let t = retry(&s.state, command, &Rules, &s.ids).unwrap();
        let r6 = s.commit_transition(t);

        // R6.previous_head = R5, R6.basis = last entry of P,
        // R6.added = [open(A2), lesson(A1), initial_work(A2)].
        assert_eq!(r6.revision.previous_head, r5);
        assert_eq!(r6.revision.basis, Some(p[1]));
        assert_eq!(r6.revision.added, [marker, lesson, initial]);
        let attempt = s.state.attempts.get(a2).unwrap();
        assert_eq!(attempt.scope_id, s.state.attempts.get(a1).unwrap().scope_id);
        assert_eq!(attempt.retry_of, Some(a1));
        assert_eq!(s.stack(), [a2]);

        // Finishing A2 produces P, result(A2). A1's result and closure stay
        // in the journal; the parent does not accumulate its return.
        s.finish(ClosureDisposition::Completed);
        let live = s.live_entries();
        assert_eq!(live.len(), 3);
        assert_eq!(result_of(&live[2]), Some(a2));
        let closure = s.state.context.closure(a1).unwrap();
        assert!(
            s.state
                .context
                .outcome(closure.outcome_id.unwrap())
                .is_some()
        );
        assert_eq!(s.replay(), s.state);
    }

    #[test]
    fn active_retry_checks_the_contract_only_when_an_outcome_is_present() {
        let mut s = Session::new();
        let earlier = s.enter("strategy");
        let RetryPlacement::ResumePoint(mut closure) = give_up() else {
            panic!("`give_up` retries at the resume point")
        };
        closure.outcome = Some(s.outcome(earlier).0);
        let with = command(&s, earlier, RetryPlacement::ResumePoint(closure));
        let t = retry(&s.state, with, &Rules, &s.ids).unwrap();
        crate::transition::assert_contract_results(&s.state, t);

        let without = command(&s, earlier, give_up());
        let t = retry(&s.state, without, &Rules, &s.ids).unwrap();
        assert_eq!(t.outcomes, []);
        s.commit_transition(t);
        assert_eq!(s.state.context.closure(earlier).unwrap().outcome_id, None);
        assert_eq!(s.replay(), s.state);
    }

    /// Spec 8.5: a retry from inside the open attempt closes it and puts the
    /// lesson and the carry inside the new attempt's region.
    #[test]
    fn retry_from_inside_the_open_attempt() {
        let mut s = Session::new();
        let p = s.work(1)[0];
        let a1 = s.enter("strategy");
        let user = s
            .content("use the enterprise host")
            .with_retention(Retention::SESSION);
        let user_id = user.id;
        s.append(vec![s.content("work"), user]);

        let command = command(&s, a1, give_up());
        let a2 = command.attempt_id;
        let t = retry(&s.state, command, &Rules, &s.ids).unwrap();
        s.commit_transition(t);
        assert_eq!(s.stack(), [a2]);
        let closure = s.state.context.closure(a1).unwrap();
        assert_eq!(closure.disposition, ClosureDisposition::Failed);

        // P, open(A2), lesson, user', new work
        let live = s.live_entries();
        assert_eq!(live[0].id(), p);
        assert!(matches!(live[1].body, EntryBody::ScopeOpen { attempt_id } if attempt_id == a2));
        assert_eq!(
            live[3].base.derived_from,
            [EntryRef {
                session_id: ses(),
                entry_id: user_id
            }]
        );
        assert_eq!(live.len(), 5);

        // Finishing A2 carries the correction again, after the result.
        s.finish(ClosureDisposition::Completed);
        let live = s.live_entries();
        assert_eq!(result_of(&live[1]), Some(a2));
        assert_eq!(live[2].base.retention, Retention::SESSION);
        assert_eq!(s.replay(), s.state);
    }

    /// Invariant 19: retry provenance does not authorize an unspecified cut
    /// or a repeated external effect.
    #[test]
    fn retry_provenance_authorizes_no_cut_and_no_effect() {
        let mut s = Session::new();
        let p = s.work(1)[0];
        let a1 = s.enter("strategy");
        let operation: OperationId = s.ids.next_id();
        s.commit(Payload::OperationRequested(OperationRecord::requested(
            operation,
            ses(),
            Some(a1),
            None,
            obj("deploy"),
        )))
        .unwrap();
        s.work(1);
        let done = OperationDisposition {
            operation_id: operation,
            disposition: crate::operation::OperationDispositionKind::Awaited,
            new_owner: None,
        };

        // A1 is open: the retry closes it, and must settle its operation.
        assert!(matches!(
            retry(&s.state, command(&s, a1, give_up()), &Rules, &s.ids),
            Err(TransitionError::OperationDispositions { .. })
        ));
        let RetryPlacement::ResumePoint(mut closure) = give_up() else {
            panic!("`give_up` retries at the resume point")
        };
        closure.operations = vec![done];
        let mut first = command(&s, a1, RetryPlacement::ResumePoint(closure));
        first.trigger = Some(s.trigger(TriggerKind::Manual));
        let a2 = first.attempt_id;
        // While A1 is open, only its resume point is authorized.
        let mut at_head = first.clone();
        at_head.placement = RetryPlacement::AtHead;
        assert!(matches!(
            retry(&s.state, at_head, &Rules, &s.ids),
            Err(TransitionError::Malformed { .. })
        ));
        s.commit_transition(retry(&s.state, first, &Rules, &s.ids).unwrap());
        let operations = s.state.operations.clone();

        // A2 fails too. Then the parent does more work after A2's result.
        s.work(1);
        s.finish(ClosureDisposition::Failed);
        let x = s.work(1)[0];

        // Retrying at A2's old position would remove the parent's work x.
        // Provenance does not authorize that cut.
        assert!(matches!(
            retry(
                &s.state,
                command(&s, a2, RetryPlacement::InPlaceOfResult),
                &Rules,
                &s.ids
            ),
            Err(TransitionError::Malformed { .. })
        ));
        // Nor does a forged transition that cuts there anyway.
        let mut forged = retry(
            &s.state,
            command(&s, a2, RetryPlacement::AtHead),
            &Rules,
            &s.ids,
        )
        .unwrap();
        let stale = s.state.clone();
        forged.revision.basis = Some(p);
        forged.entries[0].base.parent = Some(p);
        assert!(matches!(
            s.refuse(forged),
            ApplyError::Transition(TransitionError::Malformed {
                operation: TransitionOperation::Retry,
                ..
            })
        ));
        assert_eq!(s.state, stale);

        // An explicit rewind to the checkpoint shows in history; then the
        // retry replaces the result.
        let rewind_to = Rewind {
            expected_head: s.head(),
            revision_id: s.ids.next_id(),
            after: Some(*s.live().iter().rev().nth(1).unwrap()),
            checkpoint: Some(s.ids.next_id()),
            lessons: Vec::new(),
            operations: BTreeMap::new(),
            decision: s.accept(ProposalKind::Rewind, None),
            trigger: s.trigger(TriggerKind::Manual),
            cost: None,
            defined_by: s.next_at(),
        };
        s.commit_transition(rewind(&s.state, rewind_to, &Rules, &s.ids).unwrap());
        assert!(!s.live().contains(&x));
        let third = command(&s, a2, RetryPlacement::InPlaceOfResult);
        let a3 = third.attempt_id;
        s.commit_transition(retry(&s.state, third, &Rules, &s.ids).unwrap());

        // Retrying at the head removes nothing and is always authorized.
        s.finish(ClosureDisposition::Failed);
        s.work(1);
        let before = s.live();
        let depth = s.stack().len();
        let t = retry(
            &s.state,
            command(&s, a3, RetryPlacement::AtHead),
            &Rules,
            &s.ids,
        )
        .unwrap();
        s.commit_transition(t);
        assert_eq!(s.live()[..before.len()], before[..]);
        assert_eq!(s.stack().len(), depth + 1);

        // No retry repeated or reissued the earlier attempt's operation.
        assert_eq!(s.state.operations, operations);
        assert_eq!(s.replay(), s.state);
    }

    /// The message in which the harness states the status of the parent.
    fn status(s: &Session) -> NewEntry {
        let status = ScopeStatus {
            attempt_id: *s.stack().last().unwrap(),
            content_ref: obj("status"),
            informed_by_ref: obj("facts"),
        };
        NewEntry::new(s.ids.next_id(), status.into_body([]))
    }

    /// Spec 8.5: a status message after the result is not work of the parent.
    /// The retry removes it and carries what is anchored.
    #[test]
    fn a_retry_in_place_removes_the_status_after_the_result() {
        let mut s = Session::new();
        s.enter("parent");
        s.append(vec![status(&s)]);
        for round in 0..2 {
            let earlier = s.enter("child");
            s.work(1);
            s.finish(ClosureDisposition::Completed);
            let before = s.live();
            let user = s.content("once more").with_retention(Retention::SESSION);
            let user_id = user.id;
            s.append(vec![status(&s), user, status(&s)]);

            let command = command(&s, earlier, RetryPlacement::InPlaceOfResult);
            let [lesson, initial] = [command.lessons[0].id, command.initial[0].id];
            let t = retry(&s.state, command, &Rules, &s.ids).unwrap();
            s.commit_transition(t);
            // Only the result left the part before it. After it come the
            // marker, the lesson, the user's message and the new work.
            let live = s.live_entries();
            let kept = before.len() - 1;
            assert_eq!(s.live()[..kept], before[..kept], "round {round}");
            assert_eq!(live.len(), kept + 4);
            assert_eq!(live[kept + 1].id(), lesson);
            assert_eq!(live[kept + 2].base.derived_from[0].entry_id, user_id);
            assert_eq!(live[kept + 3].id(), initial);
            assert_eq!(s.replay(), s.state);
            s.finish(ClosureDisposition::Completed);
        }
    }

    /// Spec 8.5: a status message hides no work of the parent that stands next
    /// to it, and work with the same text is still work.
    #[test]
    fn a_status_after_the_result_hides_no_parent_work() {
        let orders: [fn(&Session) -> Vec<NewEntry>; 5] = [
            |s| vec![status(s), s.content("work")],
            |s| vec![s.content("work"), status(s)],
            |s| vec![status(s), s.content("work"), status(s)],
            |s| vec![s.content("status")],
            |s| vec![status(s), s.content("status")],
        ];
        for (order, added) in orders.into_iter().enumerate() {
            let mut s = Session::new();
            s.enter("parent");
            let earlier = s.enter("child");
            s.finish(ClosureDisposition::Completed);
            s.append(added(&s));
            let command = command(&s, earlier, RetryPlacement::InPlaceOfResult);
            let refused = retry(&s.state, command, &Rules, &s.ids);
            assert!(
                matches!(refused, Err(TransitionError::Malformed { reason, .. })
                    if reason.contains("parent work")),
                "order {order}: {refused:?}"
            );
        }
    }

    /// The refusal of a retry with no result to replace suggests the head only
    /// where the head works, which is after the attempt has closed.
    #[test]
    fn a_missing_result_suggests_the_head_only_for_a_closed_attempt() {
        let mut s = Session::new();
        s.enter("parent");
        let earlier = s.enter("child");
        let result = RetryPlacement::InPlaceOfResult;
        let try_at = |s: &Session, placement: &RetryPlacement| {
            let command = command(s, earlier, placement.clone());
            retry(&s.state, command, &Rules, &s.ids).map_err(|e| e.to_string())
        };

        let missing = "`Retry` has no result of the earlier attempt to replace";
        assert_eq!(try_at(&s, &result).unwrap_err(), missing);
        assert!(try_at(&s, &RetryPlacement::AtHead).is_err());

        // The parent's own result takes the place of the child's.
        s.finish(ClosureDisposition::Completed);
        s.finish(ClosureDisposition::Completed);
        let hinted = format!("{missing}; retry at the head");
        assert_eq!(try_at(&s, &result).unwrap_err(), hinted);
        let t = try_at(&s, &RetryPlacement::AtHead).unwrap();
        s.commit_transition(t);
        assert_eq!(s.replay(), s.state);
    }

    /// A different strategy is a new scope, not a retry.
    #[test]
    fn a_retry_reuses_the_scope() {
        let mut s = Session::new();
        s.work(1);
        let a1 = s.enter("strategy");
        s.work(1);
        let mut t = retry(&s.state, command(&s, a1, give_up()), &Rules, &s.ids).unwrap();
        t.opened[0].scope_id = s.ids.next_id();
        assert!(matches!(
            s.refuse(t),
            ApplyError::Transition(TransitionError::Malformed { .. })
        ));
        let mut t = retry(&s.state, command(&s, a1, give_up()), &Rules, &s.ids).unwrap();
        t.opened[0].retry_of = None;
        assert!(matches!(
            s.refuse(t),
            ApplyError::Transition(TransitionError::Malformed { .. })
        ));
        let mut wrong = command(&s, a1, give_up());
        wrong.decision = s.accept(ProposalKind::Retry, Some(s.ids.next_id()));
        assert!(retry(&s.state, wrong, &Rules, &s.ids).is_err());
    }
}
