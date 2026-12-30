//! Tests for the retroactive fold and its traces (spec 8.6, 9.3, 15.5,
//! invariant 20).

use super::*;
use crate::apply::ApplyError;
use crate::entry::Retention;
use crate::fold::harness::{Rules, Session, result_of, ses};
use crate::id::{NoteId, ProtocolGroupId};
use crate::outcome::Elided;
use crate::proposal::ProposalKind;
use crate::refs::NoteRef;
use crate::revision::TriggerKind;

fn entry_ref(entry_id: EntryId) -> EntryRef {
    EntryRef {
        session_id: ses(),
        entry_id,
    }
}

/// A fold command covering `after..=through`, showing `projections[0]`.
fn command(
    s: &Session,
    after: EntryId,
    through: Option<EntryId>,
    projections: Vec<Projection>,
) -> Fold {
    let attempt_id = s.ids.next_id();
    let projection_id = projections[0].id;
    let runs_in = s.stack().last().copied();
    Fold {
        expected_head: s.head(),
        revision_id: s.ids.next_id(),
        after,
        through,
        checkpoint: None,
        scope: Scope::new(s.scope_draft("reach the repository", Declaration::Retroactive)),
        attempt_id,
        disposition: ClosureDisposition::Completed,
        reason_ref: None,
        outcome: s.outcome_with(attempt_id, projections),
        projection_id,
        result_entry_id: s.ids.next_id(),
        decision: s.accept(ProposalKind::Fold, runs_in),
        trigger: s.trigger(TriggerKind::CorrectedCall),
        cost: None,
        defined_by: s.next_at(),
    }
}

/// The trace of 15.5: the corrected call and its result, one stated fact,
/// and the failed call elided.
fn trace(s: &Session, selected: &[EntryId], elided: u64) -> Projection {
    let mut trace = s.projection(Rung::TRACE);
    trace.selected_entries = selected.iter().copied().map(entry_ref).collect();
    trace.stated_facts = vec![NoteRef {
        session_id: ses(),
        note_id: s.ids.next_id::<NoteId>(),
    }];
    trace.elided = Elided {
        entries: elided,
        failed_operations: 1,
    };
    trace
}

/// `P, open(A3), w, call_1 (fails), call_2 (succeeds)`, with the ids of P's
/// last entry, `w`, and the two entries of each call.
struct Stumble {
    s: Session,
    a3: AttemptId,
    w: EntryId,
    call_1: [EntryId; 2],
    call_2: [EntryId; 2],
}

fn stumble() -> Stumble {
    let mut s = Session::new();
    s.work(2);
    let a3 = s.enter("make the importer handle validation");
    let w = s.work(1)[0];
    let g1: ProtocolGroupId = s.ids.next_id();
    let g2: ProtocolGroupId = s.ids.next_id();
    let call_1 = s.append(vec![
        s.grouped("call (public host)", g1),
        s.grouped("error: not found", g1),
    ]);
    let call_2 = s.append(vec![
        s.grouped("call (enterprise host)", g2),
        s.grouped("ok", g2),
    ]);
    Stumble {
        s,
        a3,
        w,
        call_1: [call_1[0], call_1[1]],
        call_2: [call_2[0], call_2[1]],
    }
}

#[test]
fn fold_checks_the_retroactive_outcome_contract() {
    let mut s = Session::new();
    let after = s.work(2)[0];
    let command = command(&s, after, None, vec![s.projection(Rung::RESULT)]);
    let t = fold(&s.state, command, &Rules, &s.ids).unwrap();
    crate::transition::assert_contract_results(&s.state, t);
}

/// Worked example 15.5: folding a stumble.
#[test]
fn folding_a_stumble() {
    let Stumble {
        mut s,
        a3,
        w,
        call_1,
        call_2,
    } = stumble();
    let before = s.head();
    let prefix: Vec<EntryId> = s.live().into_iter().take_while(|e| *e != w).collect();

    // The covered range is call_1 through call_2.
    let range: Vec<EntryId> = covered(&s.state, w, None)
        .unwrap()
        .iter()
        .map(|e| e.id())
        .collect();
    assert_eq!(range, [call_1[0], call_1[1], call_2[0], call_2[1]]);

    let trace = trace(&s, &call_2, 2);
    let command = command(&s, w, None, vec![trace.clone()]);
    let f = command.attempt_id;
    let t = fold(&s.state, command, &Rules, &s.ids).unwrap();
    let t = s.commit_transition(t);

    // after: P, open(A3), w, result(F)
    let live = s.live_entries();
    assert_eq!(live.len(), prefix.len() + 2);
    assert_eq!(live[prefix.len()].id(), w);
    assert_eq!(result_of(&live[prefix.len() + 1]), Some(f));
    assert_eq!(s.stack().last(), Some(&a3));

    // basis = last entry of w; trigger = corrected_call.
    assert_eq!(t.revision.basis, Some(w));
    assert_eq!(t.revision.previous_head, before);
    assert_eq!(t.trigger.as_ref().unwrap().kind, TriggerKind::CorrectedCall);

    // F is a retroactive attempt covering call_1 through call_2.
    let attempt = s.state.attempts.get(f).unwrap();
    assert_eq!(attempt.parent_attempt_id, Some(a3));
    assert_eq!(
        attempt.covers,
        Some(CoveredRange {
            after: entry_ref(w),
            through: entry_ref(call_2[1]),
        })
    );
    let scope = s.state.scopes.get(attempt.scope_id).unwrap();
    assert_eq!(scope.declared(), Declaration::Retroactive);
    let closure = s.state.context.closure(f).unwrap();
    assert_eq!(closure.disposition, ClosureDisposition::Completed);

    // F's trace projection.
    let outcome = s
        .state
        .context
        .outcome(closure.outcome_id.unwrap())
        .unwrap();
    let shown = outcome.projection(&Rung::TRACE).unwrap();
    assert_eq!(shown, &trace);
    assert_eq!(
        shown.selected_entries,
        [entry_ref(call_2[0]), entry_ref(call_2[1])]
    );
    assert_eq!(shown.stated_facts.len(), 1);
    assert_eq!(
        shown.elided,
        Elided {
            entries: 2,
            failed_operations: 1
        }
    );

    // The folded work is indistinguishable from a planned scope: finishing
    // A3 yields P, result(A3).
    s.finish(ClosureDisposition::Completed);
    let live = s.live_entries();
    // P is everything before A3's marker and its goal brief.
    assert_eq!(live.len(), prefix.len() - 1);
    assert_eq!(result_of(&live[prefix.len() - 2]), Some(a3));
    assert_eq!(s.replay(), s.state);
}

/// Spec 4.5, 4.6: a fold in the middle copies what came after, and carries
/// anchored entries from the covered range.
#[test]
#[expect(
    clippy::many_single_char_names,
    reason = "the names follow the spec's sequences"
)]
fn a_fold_in_the_middle_copies_what_came_after() {
    let mut s = Session::new();
    s.enter("task");
    let w = s.work(1)[0];
    let x1 = s.work(1)[0];
    let user = s
        .content("do not touch the tests")
        .with_retention(Retention::SESSION);
    let user_id = user.id;
    let x2 = s.append(vec![user, s.content("x2")])[1];
    let y = s.work(1)[0];

    let mut command = command(&s, w, Some(x2), vec![s.projection(Rung::HEADLINE)]);
    command.cost = Some(TransitionCost {
        tokens_billed_again: 120,
        bound_content_dropped: vec![entry_ref(y)],
    });
    command.trigger = s.trigger(TriggerKind::Manual);
    let f = command.attempt_id;
    let t = fold(&s.state, command, &Rules, &s.ids).unwrap();
    s.commit_transition(t.clone());

    // w, result(F), user', y'
    let live = s.live_entries();
    let n = live.len();
    assert_eq!(live[n - 4].id(), w);
    assert_eq!(result_of(&live[n - 3]), Some(f));
    assert_eq!(live[n - 2].base.derived_from, [entry_ref(user_id)]);
    assert_eq!(live[n - 2].base.retention, Retention::SESSION);
    assert_eq!(live[n - 1].base.derived_from, [entry_ref(y)]);
    assert_eq!(
        s.state.attempts.get(f).unwrap().covers,
        Some(CoveredRange {
            after: entry_ref(w),
            through: entry_ref(x2),
        })
    );
    assert!(!s.live().contains(&x1));
    assert_eq!(
        s.replay().covered_region(f),
        Ok(crate::transition::region::CoveredRegion::Fold(vec![
            x1, user_id, x2
        ]))
    );
    assert_eq!(t.cost.unwrap().tokens_billed_again, 120);
    assert_eq!(s.replay(), s.state);

    // Dropping the copy of what came after is refused.
    let mut s = Session::new();
    s.enter("task");
    let w = s.work(1)[0];
    let x = s.work(1)[0];
    s.work(1);
    let mut t = fold(&s.state, command_for(&s, w, Some(x)), &Rules, &s.ids).unwrap();
    t.entries.truncate(1);
    t.revision.added.truncate(1);
    t.revision.head = t.revision.added.last().copied();
    assert!(matches!(
        s.refuse(t),
        ApplyError::Transition(TransitionError::Malformed {
            operation: TransitionOperation::Fold,
            ..
        })
    ));
}

fn command_for(s: &Session, after: EntryId, through: Option<EntryId>) -> Fold {
    command(s, after, through, vec![s.projection(Rung::RESULT)])
}

/// Invariant 20: a trace selects only entries that occurred, and reports
/// what it elided.
#[test]
fn a_trace_selects_only_entries_that_occurred() {
    let Stumble {
        s,
        w,
        call_1,
        call_2,
        ..
    } = stumble();
    let refused = |trace: Projection| {
        let command = command(&s, w, None, vec![trace]);
        fold(&s.state, command, &Rules, &s.ids).unwrap_err()
    };
    let is_trace_error = |err: TransitionError| {
        matches!(err, TransitionError::Malformed { operation: TransitionOperation::Fold, reason }
            if reason.contains("trace"))
    };

    // An entry outside the covered range, though it occurred.
    assert!(is_trace_error(refused(trace(&s, &[w], 4))));
    // An entry that never occurred: a composite call nobody ran.
    let invented: EntryId = s.ids.next_id();
    assert!(is_trace_error(refused(trace(&s, &[invented], 4))));
    // The same entry twice.
    assert!(is_trace_error(refused(trace(
        &s,
        &[call_2[0], call_2[0]],
        2
    ))));
    // A seam that understates what was left out.
    assert!(is_trace_error(refused(trace(&s, &call_2, 0))));
    // Selecting everything elides nothing.
    let all = [call_1[0], call_1[1], call_2[0], call_2[1]];
    fold(
        &s.state,
        command(&s, w, None, vec![trace(&s, &all, 0)]),
        &Rules,
        &s.ids,
    )
    .unwrap();

    // The reducer applies the same rule to a committed transition.
    let mut s = s;
    let mut t = fold(
        &s.state,
        command(&s, w, None, vec![trace(&s, &call_2, 2)]),
        &Rules,
        &s.ids,
    )
    .unwrap();
    t.outcomes[0].projections[0].selected_entries = vec![entry_ref(w)];
    let ApplyError::Transition(err) = s.refuse(t) else {
        panic!("refused by the transition validator");
    };
    assert!(is_trace_error(err));
}

/// Spec 5.4, 8.6: a fold cuts inside the attempt it runs in.
#[test]
fn a_fold_cuts_inside_the_attempt_it_runs_in() {
    let mut s = Session::new();
    let p = s.work(1)[0];
    s.enter("task");
    s.work(2);
    assert!(matches!(
        fold(&s.state, command_for(&s, p, None), &Rules, &s.ids),
        Err(TransitionError::Malformed {
            reason: "must cut inside the attempt it runs in",
            ..
        })
    ));
}

/// Spec 8.6: a fold in the middle cannot reach past an open marker by
/// copying it into the tail.
#[test]
fn a_fold_never_copies_an_open_marker_back() {
    let mut s = Session::new();
    let p = s.work(1)[0];
    let x = s.work(1)[0];
    s.enter("task");
    s.work(1);
    let mut command = command_for(&s, p, Some(x));
    command.decision = s.accept(ProposalKind::Fold, None);
    assert!(matches!(
        fold(&s.state, command, &Rules, &s.ids),
        Err(TransitionError::Malformed {
            reason: "must cut inside the attempt it runs in",
            ..
        })
    ));
}

/// Spec 7, 8.6: a fold is a `fold` proposal, records its trigger, and
/// creates a retroactive scope.
#[test]
fn a_fold_is_a_recorded_proposal_with_a_trigger() {
    let mut s = Session::new();
    let a = s.enter("task");
    let w = s.work(1)[0];
    s.work(2);

    let mut wrong_kind = command_for(&s, w, None);
    wrong_kind.decision = s.accept(ProposalKind::Finish, Some(a));
    assert!(matches!(
        fold(&s.state, wrong_kind, &Rules, &s.ids),
        Err(TransitionError::WrongProposalKind { .. })
    ));

    let mut wrong_target = command_for(&s, w, None);
    wrong_target.decision = s.accept(ProposalKind::Fold, Some(s.ids.next_id()));
    assert!(matches!(
        fold(&s.state, wrong_target, &Rules, &s.ids),
        Err(TransitionError::Malformed { .. })
    ));

    let mut upfront = command_for(&s, w, None);
    upfront.scope = Scope::new(s.scope_draft("planned", Declaration::Upfront));
    assert!(matches!(
        fold(&s.state, upfront, &Rules, &s.ids),
        Err(TransitionError::Malformed { .. })
    ));

    let mut t = fold(&s.state, command_for(&s, w, None), &Rules, &s.ids).unwrap();
    t.trigger = None;
    assert!(matches!(
        s.refuse(t),
        ApplyError::Transition(TransitionError::Malformed {
            reason: "must record its trigger",
            ..
        })
    ));

    let mut t = fold(&s.state, command_for(&s, w, None), &Rules, &s.ids).unwrap();
    t.decision = None;
    assert!(matches!(
        s.refuse(t),
        ApplyError::Transition(TransitionError::MissingDecision)
    ));

    // Nothing to cover.
    let head = *s.live().last().unwrap();
    assert!(matches!(
        fold(&s.state, command_for(&s, head, None), &Rules, &s.ids),
        Err(TransitionError::Malformed { .. })
    ));
    assert_eq!(s.replay(), s.state);
}

/// Spec 4.5: a copy never stands in an open tool round, so a fold that would
/// leave the copied tail's round open is refused.
#[test]
fn a_fold_never_copies_into_an_open_round() {
    let mut s = Session::new();
    s.enter("task");
    let w = s.work(1)[0];
    let x = s.work(1)[0];
    let group: ProtocolGroupId = s.ids.next_id();
    // A call whose result has not arrived: its round is open.
    s.append(vec![s.grouped("call", group)]);
    assert!(matches!(
        fold(&s.state, command_for(&s, w, Some(x)), &Rules, &s.ids),
        Err(TransitionError::Cut(_))
    ));
}

proptest::proptest! {
    #[test]
    fn trace_accepts_exactly_the_ordered_subsets_of_its_covered_entries(
        positions in proptest::collection::vec(0_usize..8, 0..9),
    ) {
        let mut s = Session::new();
        let before = s.work(1)[0];
        let covered = s.work(8);
        let selected: Vec<_> = positions.iter().map(|index| covered[*index]).collect();
        let projection = trace(&s, &selected, 8 - u64::try_from(selected.len()).unwrap());
        let result = fold(&s.state, command(&s, before, None, vec![projection]), &Rules, &s.ids);
        proptest::prop_assert_eq!(result.is_ok(), positions.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
