//! Spec 18.1 as checks on generated journal prefixes (#107).
//!
//! Instructions choose positions and behavior, never precomputed IDs. Removing
//! an instruction during shrinking still lets the remaining ones address the
//! live state. Each instruction commits at most one event.

#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;
use verona_model::{
    apply, control, cut, entry, epoch, event, id, invocation, outcome, proposal, refs, revision,
    scope, state, transition,
};

// Keep the existing command fixtures shared by the unit and integration tests.
#[path = "invariants/actions.rs"]
mod actions;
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

use actions::{Action, RetentionChoice, action, apply_action};
use apply::Payload;
use entry::{Anchor, EntryBody};
use event::JournalEvent;
use harness::{Session, ses};
use id::Seq;
use refs::{ActorRef, EntryRef, SourceRef, Timestamp};
use state::SessionState;
use transition::{ContextTransition, LifecycleDecision, TransitionClass, TransitionOperation};
use verona_model::operation::{OperationAnchor, OperationOwner};

// 3, 7, 11, 21: check every historical branch, even after its result has
// itself been folded away. ContextState equality compares only the live path
// and tree size, so replay equality alone would miss damage to a dead branch.
fn check_archive(s: &Session, state: &SessionState) {
    let tree = state.context.tree().unwrap();
    for event in &s.events {
        let JournalEvent::Known(e) = event else {
            unreachable!()
        };
        let Payload::ContextTransitionCommitted(t) = &e.data else {
            continue;
        };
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
            assert_eq!(entry.base.epoch_id, tree.epoch_id());
            for origin in &entry.base.derived_from {
                assert_eq!(origin.session_id, ses());
                let original = tree.get(origin.entry_id).unwrap();
                assert_ne!(original.id(), entry.id());
                assert_eq!(
                    original.body, entry.body,
                    "carried content or its sources changed"
                );
                assert_eq!(original.base.retention, entry.base.retention);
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

// 4, 5, 7–9, 14: check the committed path against its actual predecessor.
// All grouped work generated here consists of whole two-entry tool rounds.
fn check_path(s: &Session, before: &SessionState, t: &ContextTransition) {
    let old = before.context.head().unwrap();
    assert_eq!(t.revision.previous_head, before.head_revision_id);
    assert_eq!(Some(t.revision.id), s.head());
    assert_eq!(Some(t.revision.epoch_id), before.epoch_id);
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
    for removed in old.after(&retained).unwrap() {
        let carried = match removed.base.retention.anchor() {
            Some(Anchor::Session) => true,
            Some(Anchor::Attempt(a)) => !s.state.context.is_closed(a),
            None => false,
        };
        if carried {
            assert!(
                t.entries
                    .iter()
                    .any(|e| e.base.derived_from.contains(&EntryRef {
                        session_id: ses(),
                        entry_id: removed.id()
                    })),
                "lost anchored entry {}",
                removed.id()
            );
        }
    }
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

fn check_transition(s: &Session, before: &SessionState, t: &ContextTransition) {
    check_path(s, before, t);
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
    } else if t.operation.proposal_kind().is_some() {
        let Some(LifecycleDecision::Embedded { proposal, verdict }) = &t.decision else {
            panic!("missing decision")
        };
        let record = s.state.context.proposal(proposal.id).unwrap();
        assert_eq!(Some(record.proposal.kind), t.operation.proposal_kind());
        assert_eq!(record.verdict.as_ref(), Some(verdict.as_ref()));
        assert_eq!(verdict.decision, proposal::Decision::Accept);
        assert_eq!(record.committed_by, Some(t.revision.defined_by));
    }
    // 16, 18, 19: a context change cannot run another operation or rewind
    // unrelated facts. Our closure policy transfers outstanding work to the
    // session and leaves its origin, result, and execution state intact.
    assert_eq!(s.state.config, before.config);
    assert_eq!(s.state.controls, before.controls);
    assert_eq!(s.state.grants, before.grants); // generated grants are session-wide
    assert_eq!(s.state.inbox, before.inbox);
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
    for event in &s.events {
        let JournalEvent::Known(e) = event else {
            unreachable!()
        };
        match &e.data {
            Payload::MessageReceived(received) => {
                let record = s.state.inbox.get(received.message_id).unwrap();
                assert_eq!(&record.received, received);
                assert_eq!(record.received_by, e.event_ref());
            }
            Payload::EpochStarted(epoch) => {
                assert!(preambles.insert(epoch.id, epoch.preamble_ref).is_none());
            }
            Payload::InvocationPrepared(input) => {
                assert_eq!(preambles.get(&input.epoch_id), Some(&input.preamble_ref));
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

fn exercise(s: &mut Session, action: Action) {
    let before = s.state.clone();
    let old_len = s.events.len();
    apply_action(s, action);
    assert!(s.events.len() <= old_len + 1);
    if let Some(event) = s.events.get(old_len) {
        let JournalEvent::Known(e) = event else {
            unreachable!()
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
}

proptest! {
    #[test]
    fn invariants_hold_after_every_step(actions in prop::collection::vec(action(), 1..40)) {
        let mut session = Session::new();
        for action in actions { exercise(&mut session, action); }
    }

    #[test]
    fn timestamps_do_not_choose_commit_order(times in prop::collection::vec(any::<i64>(), 2..32)) {
        let mut session = Session::new();
        for n in 1..times.len() { apply_action(&mut session, Action::Configure(u8::try_from(n).unwrap())); }
        for (event, time) in session.events.iter_mut().zip(times.iter().copied()) {
            let JournalEvent::Known(event) = event else { unreachable!() };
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
        exercise(&mut session, action);
    }
}
