//! Spec 18.1 as checks on generated journal prefixes (#107), which combine
//! nested scopes, retries, rewinds, rebuilds, manuals and commands (#534).
//!
//! Instructions choose positions and behavior, never precomputed IDs. Removing
//! an instruction during shrinking still lets the remaining ones address the
//! live state. Each instruction commits at most one event.
//!
//! # What these histories do not test
//!
//! - When a grant ends. The reducer keeps an attempt's grant in force after
//!   the attempt closes, and `verona-core` commits the event that ends it.
//! - What a client's command id means. `verona-core` ignores a repeated one.
//!   `crates/verona-core/tests/engine_api/commands.rs` tests both.
//! - Merged, hoisted and coarser rebuild entries, folds that end before the
//!   head, a retry in place of a result, contracts, transfers between
//!   sessions, workspace references, and the bare `epoch.started` of an older
//!   journal. Apart from merged entries, these have tests of their own.
//! - A provider's own protocol rules. `Rules` in the harness stands in for
//!   them.

#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};

use proptest::{prelude::*, strategy::ValueTree, test_runner::TestRunner};
use verona_model::{
    apply, capability, control, cut, entry, epoch, event, id, invocation, outcome, policy,
    proposal, rebuild, refs, revision, rewind, scope, state, transition,
};

// Keep the existing command fixtures shared by the unit and integration tests.
#[path = "invariants/actions.rs"]
mod actions;
#[path = "invariants/coverage.rs"]
mod coverage;
#[path = "../src/fold/harness.rs"]
#[expect(
    clippy::allow_attributes,
    reason = "the library's unit tests compile this fixture too, so which of its items are dead depends on what both suites use"
)]
#[allow(
    dead_code,
    reason = "each suite uses a different part of this test fixture"
)]
mod harness;

use actions::{Action, RebuildKind, RetentionChoice, action, apply_action, delivered, events};
use apply::Payload;
use coverage::{Combination, Coverage};
use entry::{Anchor, CapabilityAction, ContextEntry, EntryBody};
use event::JournalEvent;
use harness::{Session, obj, ses};
use id::{ObjectRef, Seq};
use rebuild::{Method, Style};
use refs::{ActorRef, SourceRef, Timestamp};
use state::SessionState;
use transition::{ContextTransition, LifecycleDecision, TransitionClass, TransitionOperation};
use verona_model::operation::{OperationAnchor, OperationOwner};

// 3, 7, 11, 21: check every historical branch of every epoch, even after its
// result has itself been folded away. ContextState equality compares only the
// live path and tree size, so replay equality alone would miss damage to a
// dead branch. An entry and its parent never change, so an old revision still
// selects the path it was committed with.
fn check_archive(s: &Session, state: &SessionState) {
    for e in events(s) {
        let Payload::ContextTransitionCommitted(t) = &e.data else {
            continue;
        };
        let tree = state.context.epoch_tree(t.revision.epoch_id).unwrap();
        assert_eq!(state.context.revision(t.revision.id), Some(&t.revision));
        for entry in &t.entries {
            assert_eq!(tree.get(entry.id()), Some(entry));
            assert_eq!(entry.base.defined_by, e.event_ref());
            if let EntryBody::Content {
                content_ref,
                source_refs,
                ..
            } = &entry.body
            {
                assert!(
                    source_refs.contains(&SourceRef::Object {
                        object: *content_ref
                    }),
                    "lost the original content source"
                );
            } else {
                assert_eq!(
                    e.actor,
                    ActorRef::Harness,
                    "structure must have a host origin"
                );
            }
            assert_eq!(entry.base.epoch_id, t.revision.epoch_id);
            let derivation = t
                .rebuild
                .as_ref()
                .and_then(|r| r.derivation.iter().find(|d| d.entry == entry.id()));
            // A rebuild may author an entry, and gives a marker a new body.
            let exact =
                derivation.is_none_or(|d| d.how == Method::Copy && !entry.body.is_scope_marker());
            for origin in &entry.base.derived_from {
                assert_eq!(origin.session_id, ses());
                let source_tree = state.context.tree_containing(origin.entry_id).unwrap();
                let original = source_tree.get(origin.entry_id).unwrap();
                assert_ne!(original.id(), entry.id());
                if exact {
                    assert_eq!(
                        original.body, entry.body,
                        "carried content or its sources changed"
                    );
                    assert_eq!(original.base.retention, entry.base.retention);
                }
            }
        }
        for scope in &t.scopes {
            assert_eq!(state.scopes.get(scope.id()), Some(scope));
        }
        for attempt in &t.opened {
            assert_eq!(state.attempts.get(attempt.id), Some(attempt));
        }
        for closed in &t.closed {
            assert_eq!(state.context.closure(closed.attempt_id), Some(closed));
        }
        for outcome in &t.outcomes {
            assert_eq!(state.context.outcome(outcome.id), Some(outcome));
        }
    }
}

// 10–12: derive the stack here without Path::stack. Check both directions:
// a stray marker is as wrong as an open attempt missing from the live path.
fn check_stack(s: &Session) {
    let mut markers = Vec::new();
    for entry in s.live_entries() {
        match entry.body {
            EntryBody::ScopeOpen { attempt_id } => markers.push(attempt_id),
            EntryBody::ScopeSuccession {
                from_attempt_id,
                to_attempt_id,
            } => {
                assert_eq!(markers.pop(), Some(from_attempt_id));
                markers.push(to_attempt_id);
            }
            _ => {}
        }
    }
    assert_eq!(s.stack(), markers);
    let open: BTreeSet<_> = s
        .state
        .attempts
        .attempts()
        .filter(|a| !s.state.context.is_closed(a.id))
        .map(|a| a.id)
        .collect();
    assert_eq!(open.len(), markers.len());
    assert_eq!(open, markers.iter().copied().collect());
    for (index, attempt) in markers.iter().enumerate() {
        let parent = index.checked_sub(1).map(|i| markers[i]);
        assert_eq!(
            s.state.attempts.get(*attempt).unwrap().parent_attempt_id,
            parent
        );
    }
}

// For each manual, its last change on the path decides whether it is available.
fn available<'a>(path: impl IntoIterator<Item = &'a ContextEntry>) -> BTreeSet<ObjectRef> {
    let mut last = BTreeMap::new();
    for entry in path {
        if let EntryBody::Capability {
            action,
            capability_ref,
        } = entry.body
        {
            last.insert(capability_ref, action);
        }
    }
    last.retain(|_, action| *action == CapabilityAction::Add);
    last.into_keys().collect()
}

// 4, 5, 7–9, 14: check the committed path against its actual predecessor.
// All grouped work generated here consists of whole two-entry tool rounds.
fn check_path(s: &Session, before: &SessionState, t: &ContextTransition) {
    let old = before.context.head().unwrap();
    assert_eq!(t.revision.previous_head, before.head_revision_id);
    assert_eq!(Some(t.revision.id), s.head());
    assert_eq!(Some(t.revision.epoch_id), s.state.epoch_id);
    if let Some(rebuild) = &t.rebuild {
        assert!(before.context.epoch_tree(rebuild.epoch.id).is_none());
        assert_eq!(rebuild.epoch.id, t.revision.epoch_id);
        assert_eq!(rebuild.epoch.rebuilt_from, before.head_revision_id);
        assert_eq!(t.revision.basis, None);
    } else {
        assert_eq!(s.state.epoch_id, before.epoch_id);
    }
    if t.class == TransitionClass::Extend {
        assert_eq!(t.revision.basis, old.head_id());
    }
    let retained = old.prefix_through(t.revision.basis).unwrap();
    let mut expected = retained.ids();
    expected.extend(&t.revision.added);
    assert_eq!(s.live(), expected);
    assert_eq!(s.live().last().copied(), t.revision.head);
    for copy in &t.entries {
        for origin in &copy.base.derived_from {
            assert!(
                before.context.tree().unwrap().contains(origin.entry_id),
                "copy names an entry outside its history"
            );
        }
    }
    let live = s.live_entries();
    let mut groups = BTreeMap::new();
    for e in &live {
        if let Some(group) = cut::protocol_group(e) {
            *groups.entry(group).or_insert(0) += 1;
        }
    }
    assert!(
        groups.values().all(|&n| n == 2),
        "cut split a protocol group"
    );
    check_carried(s, before, t, &old.after(&retained).unwrap());
    if t.operation == TransitionOperation::Fold {
        let range = &t.opened[0].covers.as_ref().unwrap();
        let end = old.prefix_through(Some(range.through.entry_id)).unwrap();
        let covered = end.after(&retained).unwrap();
        let trace = t.outcomes[0].projection(&outcome::Rung::TRACE).unwrap();
        let selected: BTreeSet<_> = trace
            .selected_entries
            .iter()
            .map(|source| {
                assert_eq!(source.session_id, ses());
                assert!(covered.iter().any(|e| e.id() == source.entry_id));
                source.entry_id
            })
            .collect();
        assert_eq!(selected.len(), trace.selected_entries.len());
        assert_eq!(
            trace.elided.entries,
            u64::try_from(covered.len() - selected.len()).unwrap()
        );
    }
}

// 9: what is still anchored stays, once and in its original order, and
// nothing else is carried with it.
fn check_carried(
    s: &Session,
    before: &SessionState,
    t: &ContextTransition,
    removed: &[&ContextEntry],
) {
    let required: Vec<_> = removed
        .iter()
        .filter(|entry| match entry.base.retention.anchor() {
            Some(Anchor::Session) => true,
            Some(Anchor::Attempt(attempt)) => !s.state.context.is_closed(attempt),
            None => false,
        })
        .collect();
    let Some(rebuild) = &t.rebuild else {
        let carried: Vec<_> = t
            .entries
            .iter()
            .flat_map(|copy| &copy.base.derived_from)
            .map(|origin| origin.entry_id)
            .collect();
        let required: Vec<_> = required.iter().map(|entry| entry.id()).collect();
        assert_eq!(carried, required, "carried other than what is anchored");
        return;
    };
    // A rebuild replaces the whole path, so it accounts for each entry.
    let used: BTreeSet<_> = rebuild
        .derivation
        .iter()
        .flat_map(|d| &d.from)
        .map(|origin| origin.entry_id)
        .collect();
    let dropped: BTreeSet<_> = rebuild.dropped.iter().map(|d| d.entry.entry_id).collect();
    assert_eq!(dropped.len(), rebuild.dropped.len());
    assert!(used.is_disjoint(&dropped));
    assert_eq!(
        used.union(&dropped).copied().collect::<BTreeSet<_>>(),
        removed.iter().map(|entry| entry.id()).collect()
    );
    for entry in required {
        let copies = rebuild
            .derivation
            .iter()
            .filter(|d| d.how == Method::Copy && d.from.iter().any(|o| o.entry_id == entry.id()))
            .count();
        let answered =
            delivered(entry).is_some_and(|id| before.inbox.get(id).unwrap().handled.is_some());
        assert!(
            copies == 1 || (copies == 0 && answered),
            "lost anchored entry {}",
            entry.id()
        );
    }
    if rebuild.style == Style::Selective {
        assert_eq!(
            available(&s.live_entries()),
            available(removed.iter().copied()),
            "a selective rebuild changed which manuals are available"
        );
    }
}

// 8.3: closing several levels reports every grant and manual that ends. A
// grant stays in force in the state until the session commits its end.
fn check_released(s: &Session, before: &SessionState, t: &ContextTransition) {
    if t.unwind_steps.is_empty() {
        return;
    }
    let mut released = BTreeSet::new();
    for step in &t.unwind_steps {
        let scope = control::GrantScope::Attempt {
            attempt_id: step.attempt_id,
        };
        let granted: Vec<_> = before
            .grants
            .active()
            .filter(|grant| grant.scope == scope)
            .map(|grant| grant.id)
            .collect();
        assert_eq!(step.released.grants, granted);
        released.extend(&step.released.capabilities);
    }
    let left = &available(before.context.head().unwrap().entries()) - &available(&s.live_entries());
    assert!(
        left.is_subset(&released),
        "a manual left without being released"
    );
}

fn check_transition(s: &Session, before: &SessionState, t: &ContextTransition) {
    check_path(s, before, t);
    check_released(s, before, t);
    // 12, 13: each new non-retroactive attempt has its own fresh marker
    // and every lifecycle command carries a recorded acceptance.
    for attempt in &t.opened {
        assert!(before.attempts.get(attempt.id).is_none());
        if let Some(marker) = attempt.opened_by {
            assert!(t.entries.iter().any(|e| e.id() == marker.entry_id
                && match e.body {
                    EntryBody::ScopeOpen { attempt_id } => attempt.id == attempt_id,
                    EntryBody::ScopeSuccession { to_attempt_id, .. } => attempt.id == to_attempt_id,
                    _ => false,
                }));
        } else {
            assert!(attempt.covers.is_some() && s.state.context.is_closed(attempt.id));
        }
    }
    if t.operation == TransitionOperation::Unwind {
        let Some(LifecycleDecision::Signal { signal_id }) = t.decision else {
            panic!("missing signal")
        };
        let prior = before.signals.get(signal_id).unwrap();
        let verdict = &prior.resolution.as_ref().unwrap().verdict;
        let proposal::ResolutionVerdict::UnwindTo { receiver } = verdict else {
            panic!("missing unwind verdict")
        };
        assert_eq!(s.stack().last(), Some(receiver));
        assert_eq!(t.outcomes[0].signal_id, Some(signal_id));
        assert_eq!(
            s.state.signals.get(signal_id).unwrap().carried_out_by,
            Some(t.revision.defined_by)
        );
    } else if let Some(kind) = t.operation.proposal_kind().or_else(|| {
        // A handoff has no kind of its own. The decision to finish covers it.
        (!t.closed.is_empty()).then_some(proposal::ProposalKind::Finish)
    }) {
        let Some(LifecycleDecision::Embedded { proposal, verdict }) = &t.decision else {
            panic!("missing decision")
        };
        let record = s.state.context.proposal(proposal.id).unwrap();
        assert_eq!(record.proposal.kind, kind);
        assert_eq!(record.verdict.as_ref(), Some(verdict.as_ref()));
        assert_eq!(verdict.decision, proposal::Decision::Accept);
        assert_eq!(record.committed_by, Some(t.revision.defined_by));
    }
    // 16, 18, 19: a context change cannot run another operation or rewind
    // unrelated facts. Our closure policy transfers outstanding work to the
    // session and leaves its origin, result, and execution state intact.
    assert_eq!(s.state.config, before.config);
    assert_eq!(s.state.controls, before.controls);
    assert_eq!(s.state.grants, before.grants);
    assert_eq!(s.state.notes, before.notes);
    assert_eq!(s.state.inbox, before.inbox);
    assert_eq!(s.state.outbox, before.outbox);
    assert_eq!(s.state.invocations, before.invocations);
    assert_eq!(
        s.state.operations.records().count(),
        before.operations.records().count()
    );
    for op in before.operations.records() {
        let mut expected = op.clone();
        if let OperationAnchor::Attempt(anchor) = op.anchor
            && let Some(closed) = t.closed.iter().find(|c| c.attempt_id == anchor)
            && op.state.is_outstanding()
        {
            let decisions: Vec<_> = closed
                .operations
                .iter()
                .filter(|d| d.operation_id == op.id)
                .collect();
            assert_eq!(decisions.len(), 1);
            assert_eq!(decisions[0].new_owner, Some(OperationOwner::Session(ses())));
            expected.anchor = OperationAnchor::Session;
        }
        assert_eq!(s.state.operations.get(op.id), Some(&expected));
    }
}

// 15, 17, 22: derive input/output attachment and the three inbox facts
// independently from their originating events, not from today's head.
fn check_correspondence(s: &Session) {
    let mut shown = BTreeMap::<_, Vec<_>>::new();
    let mut handled = BTreeMap::new();
    let mut outputs = BTreeMap::new();
    let mut preambles = BTreeMap::new();
    for e in events(s) {
        match &e.data {
            Payload::MessageReceived(received) => {
                let record = s.state.inbox.get(received.message_id).unwrap();
                assert_eq!(&record.received, received);
                assert_eq!(record.received_by, e.event_ref());
            }
            Payload::EpochStarted(epoch) => {
                assert!(preambles.insert(epoch.id, epoch.preamble_ref).is_none());
            }
            Payload::ContextTransitionCommitted(t) => {
                if let Some(rebuild) = &t.rebuild {
                    let epoch = &rebuild.epoch;
                    assert!(preambles.insert(epoch.id, epoch.preamble_ref).is_none());
                }
            }
            Payload::InvocationPrepared(input) => {
                assert_eq!(preambles.get(&input.epoch_id), Some(&input.preamble_ref));
                let revision = s.state.context.revision(input.context_revision_id);
                assert_eq!(revision.unwrap().epoch_id, input.epoch_id);
                assert_eq!(
                    &s.state.invocations.get(input.invocation_id).unwrap().input,
                    input
                );
                for source in &input.included_source_refs {
                    if let SourceRef::Message { message_id } = source {
                        shown
                            .entry(*message_id)
                            .or_default()
                            .push(input.invocation_id);
                    }
                }
            }
            Payload::InvocationCompleted(progress) => {
                if let invocation::InvocationProgress::OutputReceived { output_ref } =
                    progress.progress
                {
                    outputs.insert(progress.invocation_id, output_ref);
                }
            }
            Payload::MessageDispositionRecorded(disposition) => {
                handled.insert(disposition.message_id, (disposition, e.event_ref()));
            }
            _ => {}
        }
    }
    for record in s.state.inbox.messages() {
        let id = record.received.message_id;
        assert_eq!(record.presented_in, shown.remove(&id).unwrap_or_default());
        assert_eq!(
            record.handled.as_ref().map(|h| (&h.handled, h.handled_by)),
            handled.remove(&id)
        );
    }
    for r in s.state.invocations.records() {
        let output = outputs.get(&r.invocation_id()).copied();
        assert_eq!(r.output_ref, output);
        assert_eq!(r.model_received(), output.is_some());
    }
}

fn exercise(s: &mut Session, action: Action, coverage: &mut Coverage) {
    let before = s.state.clone();
    let old_len = s.events.len();
    apply_action(s, action, coverage);
    assert!(s.events.len() <= old_len + 1);
    if let Some(event) = s.events.get(old_len) {
        let JournalEvent::Known(e) = event else {
            panic!("the harness writes only known events")
        };
        if let Payload::ContextTransitionCommitted(t) = &e.data {
            check_transition(s, &before, t);
        } else {
            // A late result can neither select a different revision nor reopen an attempt.
            assert_eq!(s.state.context, before.context);
            assert_eq!(s.state.head_revision_id, before.head_revision_id);
            assert_eq!(s.state.attempts, before.attempts);
        }
    } else {
        assert_eq!(s.state, before);
    }
    check_stack(s);
    assert_eq!(
        capability::active(s.state.context.head().unwrap()),
        available(&s.live_entries())
    );
    check_archive(s, &s.state);
    check_correspondence(s);
    // 1, 2, 6: replay the serialized prefix without any environment,
    // clock, effect runner or provider. Also challenge sequence ordering
    // with a redelivered event at the last accepted sequence number.
    let replay = s.replay();
    assert_eq!(replay, s.state);
    check_archive(s, &replay);
    let seq = Seq::new(u64::try_from(s.events.len()).unwrap());
    assert_eq!(s.state.applied_through_seq, Some(seq));
    let last = s.events.last().unwrap();
    assert!(matches!(
        s.state.apply(last),
        Err(apply::ApplyError::OutOfOrder { .. })
    ));
    assert_eq!(s.state, replay);
    if let Some(event) = events(s).nth(old_len) {
        coverage.record(&before, &s.state, &event.data);
    }
}

proptest! {
    #[test]
    fn invariants_hold_after_every_step(actions in prop::collection::vec(action(), 1..40)) {
        let mut session = Session::new();
        for action in actions { exercise(&mut session, action, &mut Coverage::default()); }
    }

    #[test]
    fn timestamps_do_not_choose_commit_order(times in prop::collection::vec(any::<i64>(), 2..32)) {
        let mut session = Session::new();
        for n in 1..times.len() { apply_action(&mut session, Action::Configure(u8::try_from(n).unwrap()), &mut Coverage::default()); }
        for (event, time) in session.events.iter_mut().zip(times.iter().copied()) {
            let JournalEvent::Known(event) = event else { panic!("the harness writes only known events") };
            event.recorded_at = Timestamp::from_millis(time);
        }
        session.state.last_recorded_at = times.last().copied().map(Timestamp::from_millis);
        assert_eq!(session.replay(), session.state);
        session.events.swap(0, 1);
        assert!(matches!(SessionState::replay(&session.events).unwrap_err().source, apply::ApplyError::OutOfOrder {..}));
    }
}

// Guarantee the intersecting lifecycles also occur on a short CI run. Each
// instruction uses the same property oracle and may appear in a shrunk case.
#[test]
fn late_results_and_anchored_work_survive_nested_collapses() {
    use Action::{
        Append, BadHead, Configure, Enter, Finish, Fold, Grant, Handle, Pair, Prepare, Receive,
        RequestOperation, Respond, Retry, RetryAtHead, Revoke, Rewind, Settle, Signal, Spend,
        Succeed,
    };
    let mut session = Session::new();
    for action in [
        Configure(1),
        Grant,
        Spend(3),
        Enter,
        Enter,
        Receive,
        Action::RecordNote,
        Action::RecordExport,
        Prepare(true),
        RequestOperation(false),
        Append(RetentionChoice::Parent),
        Append(RetentionChoice::Session),
        Append(RetentionChoice::Region),
        Fold {
            select_even: false,
            invent: true,
        },
        Fold {
            select_even: false,
            invent: false,
        },
        RetryAtHead,
        Retry,
        Pair,
        Rewind,
        Succeed,
        Enter,
        Finish(0),
        Enter,
        Signal,
        Signal,
        Signal,
        Revoke,
        BadHead,
        Finish(1),
        RetryAtHead,
        Respond(0),
        Settle(0),
        Handle,
        Finish(0),
    ] {
        exercise(&mut session, action, &mut Coverage::default());
    }
}

// Every combination, in one history that does not depend on the generator's
// weights. The checks above judge each step.
#[test]
fn features_combine_in_one_history() {
    use Action::{
        Append, Deliver, Enter, Finish, Grant, GrantAttempt, Handle, Invoke, Pair, Prepare,
        Rebuild, Receive, Redeliver, RequestOperation, Respond, Retry, Rewind, RewindOut, Settle,
        Signal, Succeed,
    };
    const fn first_manual(add: bool) -> Action {
        Action::Manual {
            second: false,
            add,
            life: RetentionChoice::Region,
        }
    }
    let mut session = Session::new();
    let mut coverage = Coverage::default();
    for action in [
        Grant,
        Receive,
        Deliver,
        Action::Manual {
            second: true,
            add: true,
            life: RetentionChoice::Session,
        },
        // The command's parent is a successor, so a rebuild moves its marker.
        Enter,
        Succeed,
        Invoke,
        Prepare(true),
        RequestOperation(false),
        // The retry carries both of these, in this order.
        Append(RetentionChoice::Session),
        Append(RetentionChoice::Parent),
        Retry,
        first_manual(true),
        Pair,
        GrantAttempt,
        RequestOperation(false),
        Rebuild(RebuildKind::Copy),
        Respond(0),
        Redeliver,
        Handle,
        Rebuild(RebuildKind::Trim),
        Prepare(false),
        Rebuild(RebuildKind::Handoff),
        first_manual(true),
        Finish(1),
        Enter,
        Invoke,
        GrantAttempt,
        Signal,
        Signal,
        Signal,
        Invoke,
        RequestOperation(false),
        RewindOut,
        first_manual(true),
        first_manual(false),
        Rewind,
        Respond(0),
        Settle(0),
        Finish(0),
    ] {
        exercise(&mut session, action, &mut coverage);
    }
    assert_eq!(coverage.missing(), []);
}

/// Combinations that 256 generated histories may never reach. Each needs
/// several particular actions on one attempt before anything closes it, and
/// weights that make that common leave little room for the rest. The fixed
/// history above reaches both.
const FIXED_ONLY: [Combination; 2] = [
    // `Invoke`, `GrantAttempt` and three `Signal`s, inside another scope.
    Combination::UnwindClosesCommand,
    // `Invoke`, `GrantAttempt`, `RequestOperation` and a handoff.
    Combination::CommandContinued,
];

// A random run can miss a rare combination, so the property above asserts
// none. This draws histories of the same shape from a fixed seed and applies
// them without the checks.
#[test]
fn the_generator_reaches_the_combinations() {
    let mut runner = TestRunner::deterministic();
    let histories = prop::collection::vec(action(), 1..40);
    let mut coverage = Coverage::default();
    for _ in 0..256 {
        let mut session = Session::new();
        coverage.next_history();
        for action in histories.new_tree(&mut runner).unwrap().current() {
            let before = session.state.clone();
            let old_len = session.events.len();
            apply_action(&mut session, action, &mut coverage);
            if let Some(event) = events(&session).nth(old_len) {
                coverage.record(&before, &session.state, &event.data);
            }
        }
    }
    let mut missing = coverage.missing();
    missing.retain(|combination| !FIXED_ONLY.contains(combination));
    assert!(
        missing.is_empty(),
        "no generated history reached {missing:?}: raise the weights in `action`"
    );
}

// What the reducer does today with two things that the engine never writes. It
// must keep accepting them, because it could not read a recorded journal that
// holds one otherwise. So `Redeliver` leaves the second output out.
#[test]
fn the_reducer_accepts_what_older_journals_may_hold() {
    let mut session = Session::new();
    let act = |s: &mut Session, action| exercise(s, action, &mut Coverage::default());
    act(&mut session, Action::Enter);
    act(&mut session, Action::Prepare(false));
    act(&mut session, Action::Respond(0));
    act(&mut session, Action::Finish(0));

    // A second output for one input replaces the first.
    let record = session.state.invocations.records().last().unwrap();
    assert!(record.output_ref.is_some());
    let invocation_id = record.invocation_id();
    let second = obj("a second response");
    session
        .commit(Payload::InvocationCompleted(
            invocation::InvocationProgressed {
                invocation_id,
                progress: invocation::InvocationProgress::OutputReceived { output_ref: second },
            },
        ))
        .unwrap();
    let record = session.state.invocations.get(invocation_id).unwrap();
    assert_eq!(record.output_ref, Some(second));

    // A grant can name an attempt that has closed, and is then in force.
    let closed = session.state.attempts.attempts().next().unwrap().id;
    assert!(session.state.context.is_closed(closed));
    let grant = control::Grant {
        id: id::IdGen::next_id(&session.ids),
        permits_ref: obj("read"),
        scope: control::GrantScope::Attempt { attempt_id: closed },
        granted_by: ActorRef::User,
        defined_by: session.next_at(),
    };
    session.commit(Payload::GrantGiven(grant.clone())).unwrap();
    assert_eq!(session.state.grants.active().collect::<Vec<_>>(), [&grant]);
    assert_eq!(session.replay(), session.state);
}
