//! Generated instructions for the journal state machine (#107, #534).
use std::collections::{BTreeMap, BTreeSet};

use super::coverage::{Combination, Coverage};
use super::harness::{Rules, Session, obj, reference, ses};
use proptest::prelude::*;
use verona_model::{
    apply::{self, ApplyError, Payload},
    capability, control, cut,
    entry::{Anchor, CapabilityAction, ContextEntry, EntryBody, Retention},
    event::JournalEvent,
    fold,
    id::{self, AttemptId, EntryId, IdGen, MessageId, ObjectRef},
    invocation, message,
    operation::{
        OperationAnchor, OperationDisposition, OperationDispositionKind, OperationOwner,
        OperationRecord, OperationSettled,
    },
    outcome,
    proposal::{self, ProposalKind},
    rebuild::{self, Disposition, Dropped, Rebuild},
    refs::{self, ActorRef, SourceRef},
    retry, revision,
    scope::{ClosureDisposition, Declaration, Scope},
    transition, unwind,
};

#[derive(Clone, Copy, Debug)]
pub(super) enum Action {
    Append(RetentionChoice),
    Pair,
    Enter,
    Finish(u8),
    Succeed,
    Retry,
    Signal,
    RetryAtHead, // illegal when the earlier attempt is still open
    Rewind,
    RewindOut, // of the top attempt
    Fold {
        select_even: bool,
        invent: bool,
    },
    Rebuild(RebuildKind),
    Manual {
        second: bool,
        add: bool,
        life: RetentionChoice,
    },
    Invoke, // the one command template
    BadHead,
    Redeliver,
    Receive,
    Deliver,
    Prepare(bool),
    Handle,
    Respond(u8),
    RequestOperation(bool),
    Settle(u8),
    Configure(u8),
    Spend(u8),
    Grant,
    GrantAttempt,
    Revoke,
    RecordNote,
    RecordExport,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum RetentionChoice {
    Region,
    Session,
    Parent,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum RebuildKind {
    Copy,
    Trim,
    Handoff,
}

pub(super) fn action() -> impl Strategy<Value = Action> {
    use Action::{
        Append, BadHead, Configure, Deliver, Enter, Finish, Fold, Grant, GrantAttempt, Handle,
        Invoke, Manual, Pair, Prepare, Receive, Redeliver, RequestOperation, Respond, Retry,
        RetryAtHead, Revoke, Rewind, RewindOut, Settle, Signal, Spend, Succeed,
    };
    let life = prop_oneof![
        3 => Just(RetentionChoice::Region),
        1 => Just(RetentionChoice::Session),
        1 => Just(RetentionChoice::Parent),
    ];
    let kind = prop_oneof![
        1 => Just(RebuildKind::Copy),
        2 => Just(RebuildKind::Trim),
        2 => Just(RebuildKind::Handoff),
    ];
    prop_oneof![
        3 => Just(Append(RetentionChoice::Region)),
        2 => Just(Append(RetentionChoice::Session)),
        2 => Just(Append(RetentionChoice::Parent)),
        2 => Just(Pair),
        4 => Just(Enter),
        3 => (0u8..4).prop_map(Finish),
        2 => Just(Succeed),
        2 => Just(Retry),
        1 => Just(RetryAtHead),
        4 => Just(Rewind),
        2 => (any::<bool>(), any::<bool>()).prop_map(|(select_even, invent)| Fold {select_even, invent}),
        2 => Just(RewindOut),
        6 => kind.prop_map(Action::Rebuild),
        8 => (any::<bool>(), any::<bool>(), life)
            .prop_map(|(second, add, life)| Manual {second, add, life}),
        5 => Just(Invoke),
        1 => Just(BadHead),
        1 => Just(Redeliver),
        3 => Just(Receive),
        4 => Just(Deliver),
        3 => any::<bool>().prop_map(Prepare),
        3 => Just(Handle),
        3 => any::<u8>().prop_map(Respond),
        4 => prop::bool::weighted(0.25).prop_map(RequestOperation),
        2 => any::<u8>().prop_map(Settle),
        1 => any::<u8>().prop_map(Configure),
        1 => any::<u8>().prop_map(Spend),
        1 => Just(Grant),
        3 => Just(GrantAttempt),
        1 => Just(Revoke),
        3 => Just(Signal),
        1 => Just(Action::RecordNote),
        1 => Just(Action::RecordExport),
    ]
}

/// The recorded events, all of which this harness wrote.
pub(super) fn events(s: &Session) -> impl DoubleEndedIterator<Item = &apply::Event> {
    s.events.iter().map(|event| match event {
        JournalEvent::Known(event) => event,
        JournalEvent::Raw(_) => unreachable!("the harness writes only known events"),
    })
}

/// The one template that every generated command uses.
pub(super) fn command_template() -> ObjectRef {
    obj("command template")
}

/// The message an entry puts in front of the model, if it is one.
pub(super) fn delivered(entry: &ContextEntry) -> Option<MessageId> {
    let EntryBody::Content { source_refs, .. } = &entry.body else {
        return None;
    };
    source_refs.iter().find_map(|source| match source {
        SourceRef::Message { message_id } => Some(*message_id),
        _ => None,
    })
}

fn retention(s: &Session, choice: RetentionChoice) -> Retention {
    match choice {
        RetentionChoice::Region => Retention::Region,
        RetentionChoice::Session => Retention::SESSION,
        RetentionChoice::Parent => s
            .stack()
            .iter()
            .rev()
            .nth(1)
            .copied()
            .map_or(Retention::SESSION, Retention::anchored_to),
    }
}

fn dispositions(s: &Session, attempt: AttemptId) -> Vec<OperationDisposition> {
    s.state
        .operations
        .outstanding_anchored_to(attempt)
        .map(|record| OperationDisposition {
            operation_id: record.id,
            disposition: OperationDispositionKind::Transferred,
            new_owner: Some(OperationOwner::Session(ses())),
        })
        .collect()
}

fn finish(s: &mut Session, depth: u8) {
    let stack = s.stack();
    let Some(&top) = stack.last() else { return };
    let index = stack.len() - 1 - usize::from(depth) % stack.len();
    let through = stack[index];
    let (mut outcome, projection_id) = s.outcome(through);
    // A result may export material recorded earlier. Preserve the links
    // when a later transition collapses this result's ancestors.
    for event in events(s) {
        match &event.data {
            Payload::NoteRecorded(note) => outcome.notes.push(refs::NoteRef {
                session_id: ses(),
                note_id: note.id,
            }),
            Payload::ExportRecorded(export) => outcome.exports.push(export.clone()),
            _ => {}
        }
    }
    let command = unwind::FinishThrough {
        through,
        expected_head: s.head(),
        revision_id: s.ids.next_id(),
        outcome,
        projection_id,
        result_entry_id: s.ids.next_id(),
        disposition: ClosureDisposition::Completed,
        reason_ref: None,
        met: BTreeSet::new(),
        operations: stack[index..]
            .iter()
            .map(|&a| (a, dispositions(s, a)))
            .collect(),
        contributions: BTreeMap::new(),
        decision: s.accept(ProposalKind::Finish, Some(top)),
        trigger: None,
        defined_by: s.next_at(),
    };
    let good = unwind::finish_through(&s.state, command, &Rules, &s.ids).unwrap();
    // Dropping a required operation disposition or removing approval must
    // reject the entire event, including closures already checked.
    if good.closed.iter().any(|c| !c.operations.is_empty()) {
        let mut missing = good.clone();
        for closure in &mut missing.closed {
            closure.operations.clear();
        }
        s.refuse(missing);
    }
    let mut unapproved = good.clone();
    unapproved.decision = None;
    s.refuse(unapproved);
    s.commit_transition(good);
}

fn succeed(s: &mut Session) {
    let Some(top) = s.stack().last().copied() else {
        return;
    };
    let earlier = s
        .state
        .scopes
        .get(s.state.attempts.get(top).unwrap().scope_id)
        .unwrap();
    let command = transition::Succeed {
        expected_head: s.head(),
        revision_id: s.ids.next_id(),
        successor: earlier.successor(s.scope_draft("revised goal", Declaration::Upfront)),
        attempt_id: s.ids.next_id(),
        marker_id: s.ids.next_id(),
        revised_goal: s.content("revised goal"),
        reason_ref: None,
        operations: dispositions(s, top),
        decision: s.accept(ProposalKind::Succeed, Some(top)),
        trigger: None,
        defined_by: s.next_at(),
    };
    s.commit_transition(transition::succeed(&s.state, command).unwrap());
}

// A raise, its resolution, and the unwind are three distinct journal facts.
// Other instructions can intervene between any two of them.
fn advance_signal(s: &mut Session) {
    let stack = s.stack();
    let [receiver, child, ..] = stack.as_slice() else {
        return;
    };
    let top = *stack.last().unwrap();
    let signal = s.state.signals.iter().find(|record| {
        record.signal.raised_by == top
            && record.signal.requested_receiver == Some(*receiver)
            && record.carried_out_by.is_none()
    });
    let Some(record) = signal else {
        s.commit(Payload::SignalRaised(proposal::Signal {
            id: s.ids.next_id(),
            kind: proposal::SignalKind::GOAL_MOOT,
            raised_by: top,
            payload_ref: obj("goal is moot"),
            requested_receiver: Some(*receiver),
            defined_by: s.next_at(),
        }))
        .unwrap();
        return;
    };
    let id = record.signal.id;
    if record.resolution.is_none() {
        let policy = id::PolicyId::new("signal_resolution.default", 1).unwrap();
        let resolution = unwind::resolve_default(&s.state, id, policy, s.next_at()).unwrap();
        s.commit(Payload::SignalResolved(resolution)).unwrap();
        return;
    }
    let (mut outcome, projection_id) = s.outcome(*child);
    outcome.signal_id = Some(id);
    let command = unwind::Unwind {
        expected_head: s.head(),
        revision_id: s.ids.next_id(),
        signal_id: id,
        outcome,
        projection_id,
        result_entry_id: s.ids.next_id(),
        operations: stack[1..]
            .iter()
            .map(|a| (*a, dispositions(s, *a)))
            .collect(),
        contributions: BTreeMap::new(),
        trigger: None,
        defined_by: s.next_at(),
    };
    s.commit_transition(unwind::unwind(&s.state, command, &Rules, &s.ids).unwrap());
}

fn retry(s: &mut Session, at_head: bool) {
    // AtHead may repeat a closed attempt. It must not authorize leaving
    // the original open when it is still live.
    let top = s.stack().last().copied();
    let previous = if at_head {
        s.state.attempts.attempts().next().map(|a| a.id)
    } else {
        top
    };
    let Some(previous) = previous else { return };
    let placement = if at_head {
        retry::RetryPlacement::AtHead
    } else {
        retry::RetryPlacement::ResumePoint(Box::new(retry::EarlierClosure {
            disposition: ClosureDisposition::Failed,
            reason_ref: None,
            outcome: None,
            operations: dispositions(s, previous),
        }))
    };
    let command = retry::Retry {
        expected_head: s.head(),
        revision_id: s.ids.next_id(),
        retry_of: previous,
        placement,
        attempt_id: s.ids.next_id(),
        marker_id: s.ids.next_id(),
        acknowledgment: None,
        lessons: vec![s.content("lesson")],
        initial: Vec::new(),
        decision: s.accept(ProposalKind::Retry, Some(previous)),
        trigger: None,
        cost: None,
        defined_by: s.next_at(),
    };
    let result = retry::retry(&s.state, command, &Rules, &s.ids);
    if at_head && !s.state.context.is_closed(previous) {
        assert!(
            result.is_err(),
            "retry provenance alone cannot leave an open attempt in place"
        );
    } else {
        let transition = result.unwrap();
        let basis = if at_head {
            s.live().last().copied()
        } else {
            s.state.context.stack().unwrap().top().unwrap().resume_point
        };
        assert_eq!(transition.revision.basis, basis);
        s.commit_transition(transition);
    }
}

fn rewind_after(s: &Session, after: Option<EntryId>) -> verona_model::rewind::Rewind {
    verona_model::rewind::Rewind {
        expected_head: s.head(),
        revision_id: s.ids.next_id(),
        after,
        checkpoint: None,
        lessons: Vec::new(),
        operations: BTreeMap::new(),
        decision: s.accept(ProposalKind::Rewind, None),
        trigger: s.trigger(revision::TriggerKind::Manual),
        cost: None,
        defined_by: s.next_at(),
    }
}

fn rewind(s: &mut Session) {
    let live = s.live_entries();
    let Some(last) = live.last() else { return };
    // Prune the last unit of ordinary work, which can be a manual's change.
    // If it is a protocol pair, first challenge the builder with a cut
    // between the call and answer.
    if !matches!(
        last.body,
        EntryBody::Content { .. } | EntryBody::Capability { .. }
    ) {
        return;
    }
    let tail = if cut::protocol_group(last).is_some() {
        2
    } else {
        1
    };
    if tail == 2 {
        let inside = rewind_after(s, Some(live[live.len() - 2].id()));
        assert!(matches!(
            verona_model::rewind::rewind(&s.state, inside, &Rules, &s.ids),
            Err(transition::TransitionError::Cut(
                cut::CutError::DividesProtocolGroup { .. }
            ))
        ));
    }
    let before_tail = live.len().checked_sub(tail + 1).map(|i| live[i].id());
    let command = rewind_after(s, before_tail);
    s.commit_transition(verona_model::rewind::rewind(&s.state, command, &Rules, &s.ids).unwrap());
}

// Abandon the top attempt: cut to where it opened, in its parent.
fn rewind_out(s: &mut Session) {
    let Some(top) = s.state.context.stack().unwrap().top().copied() else {
        return;
    };
    let mut command = rewind_after(s, top.resume_point);
    command
        .operations
        .insert(top.attempt_id, dispositions(s, top.attempt_id));
    s.commit_transition(verona_model::rewind::rewind(&s.state, command, &Rules, &s.ids).unwrap());
}

fn invoke(s: &mut Session) {
    let mut draft = s.scope_draft("command goal", Declaration::Upfront);
    draft.goal_authority = ActorRef::Command {
        template_ref: command_template(),
    };
    draft.template_ref = Some(command_template());
    let goal = s.content("command goal");
    let load = manual(s, false, true, Retention::Region);
    s.enter_with(Scope::new(draft), vec![goal, load]);
}

fn manual(s: &Session, second: bool, add: bool, life: Retention) -> transition::NewEntry {
    let name = if second {
        "second manual"
    } else {
        "first manual"
    };
    let action = if add {
        CapabilityAction::Add
    } else {
        CapabilityAction::Remove
    };
    capability::entry(s.ids.next_id(), obj(name), action, life)
}

// Show the model the first pending message that its context does not hold.
fn deliver(s: &mut Session) {
    let shown: BTreeSet<_> = s.live_entries().iter().filter_map(delivered).collect();
    let Some(message) = s
        .state
        .inbox
        .pending()
        .map(|m| &m.received)
        .find(|m| !shown.contains(&m.message_id))
    else {
        return;
    };
    let entry = transition::NewEntry::new(
        s.ids.next_id(),
        EntryBody::Content {
            content_ref: message.content_ref,
            source_refs: vec![
                SourceRef::Message {
                    message_id: message.message_id,
                },
                SourceRef::Object {
                    object: message.content_ref,
                },
            ],
            origin_attempt_id: None,
            protocol_group_id: None,
        },
    );
    s.append(vec![entry.with_retention(Retention::SESSION)]);
}

fn rebuild(s: &mut Session, kind: RebuildKind) {
    if s.live().is_empty() {
        return;
    }
    let mut command = match kind {
        RebuildKind::Copy => s.copying_rebuild(),
        RebuildKind::Trim => trim(s),
        RebuildKind::Handoff => s.handoff_rebuild(),
    };
    // A preamble of its own shows which epoch an input was prepared in.
    command.preamble_ref = obj(&format!("preamble of {}", command.to_epoch));
    for closure in &mut command.closed {
        closure.operations = dispositions(s, closure.attempt_id);
    }
    s.commit_transition(rebuild::rebuild(&s.state, command, &Rules).unwrap());
}

/// A rebuild without the working detail that may leave: region content
/// outside a protocol group, and each message that was handled.
fn trim(s: &Session) -> Rebuild {
    let live = s.live_entries();
    let (leaves, stays): (Vec<_>, Vec<_>) =
        live.iter()
            .partition(|entry| match entry.base.retention.anchor() {
                None => {
                    matches!(entry.body, EntryBody::Content { .. })
                        && cut::protocol_group(entry).is_none()
                }
                Some(_) => delivered(entry)
                    .and_then(|id| s.state.inbox.get(id))
                    .is_some_and(|message| message.handled.is_some()),
            });
    let mut leaves: Vec<_> = leaves.into_iter().map(ContextEntry::id).collect();
    let trimmed = without(s.copying_rebuild(), &leaves);
    // An entry whose anchor is open is no working detail, so a rebuild that
    // drops one as well must be refused.
    let stack = s.stack();
    let anchored = stays
        .iter()
        .find(|entry| match entry.base.retention.anchor() {
            Some(Anchor::Session) => true,
            Some(Anchor::Attempt(attempt)) => stack.contains(&attempt),
            None => false,
        });
    if let Some(entry) = anchored {
        leaves.push(entry.id());
        let lost = without(s.copying_rebuild(), &leaves);
        assert!(matches!(
            rebuild::rebuild(&s.state, lost, &Rules),
            Err(transition::TransitionError::Malformed { reason, .. })
                if reason.starts_with("an open anchor requires")
        ));
    }
    trimmed
}

/// The rebuild with these live entries dropped and not copied.
fn without(mut command: Rebuild, entries: &[EntryId]) -> Rebuild {
    for &entry in entries {
        command
            .layout
            .retain(|(copy, _)| copy.derived_from != [reference(entry)]);
        command.dropped.push(Dropped {
            entry: reference(entry),
            disposition: Disposition::Archived,
        });
    }
    command
}

/// Commits earlier payloads again as new events, as a writer that has lost
/// track of what it wrote would. Each names an identity already in use, so
/// each is refused. A second output for one input is not among them, because
/// the reducer accepts it: see `the_reducer_accepts_what_older_journals_may_hold`.
fn redeliver(s: &mut Session, coverage: &mut Coverage) {
    let mut oldest = Vec::<apply::Event>::new();
    let mut latest = None;
    let mut last_rebuild = None;
    for event in events(s) {
        match &event.data {
            Payload::MessageReceived(_)
            | Payload::GrantGiven(_)
            | Payload::InvocationPrepared(_)
            | Payload::OperationRequested(_)
            | Payload::MessageDispositionRecorded(_) => {
                if oldest.iter().all(|e| e.kind != event.kind) {
                    oldest.push(event.clone());
                }
            }
            Payload::ContextTransitionCommitted(t) => {
                latest = Some(t.clone());
                if t.rebuild.is_some() {
                    last_rebuild = Some(event.seq);
                }
            }
            _ => {}
        }
    }
    for event in oldest {
        let expected = match &event.data {
            Payload::MessageReceived(message) => ApplyError::DuplicateMessage(message.message_id),
            Payload::GrantGiven(grant) => ApplyError::DuplicateGrant(grant.id),
            Payload::InvocationPrepared(input) => {
                ApplyError::DuplicateInvocation(input.invocation_id)
            }
            Payload::OperationRequested(operation) => ApplyError::DuplicateOperation(operation.id),
            Payload::MessageDispositionRecorded(handled) => {
                ApplyError::MessageAlreadyHandled(handled.message_id)
            }
            _ => unreachable!("not selected above"),
        };
        let received = matches!(event.data, Payload::MessageReceived(_));
        assert_eq!(s.refuse_event(event.data), expected);
        if received && last_rebuild.is_some_and(|rebuild| event.seq < rebuild) {
            coverage.saw(Combination::DuplicateAfterRebuild);
        }
    }
    // An older transition also names a stale head or epoch. The latest one
    // is refused for its identity alone.
    if let Some(mut repeated) = latest {
        let at = s.next_at();
        repeated.revision.defined_by = at;
        for entry in &mut repeated.entries {
            entry.base.defined_by = at;
        }
        let expected = transition::TransitionError::DuplicateRevision(repeated.revision.id);
        assert_eq!(s.refuse(*repeated), ApplyError::Transition(expected));
    }
}

fn fold(s: &mut Session, select_even: bool, invent: bool) {
    let live = s.live_entries();
    // Keep the prefix through the last structural or grouped entry. Work
    // after it is a legal range; it can contain anchored entries and manuals.
    let prefix_len = live
        .iter()
        .rposition(|entry| {
            !matches!(
                entry.body,
                EntryBody::Content { .. } | EntryBody::Capability { .. }
            ) || cut::protocol_group(entry).is_some()
        })
        .map_or(1, |i| i + 1);
    if prefix_len >= live.len() {
        return;
    }
    let range = &live[prefix_len..];
    let mut trace = s.projection(outcome::Rung::TRACE);
    trace.selected_entries = range
        .iter()
        .enumerate()
        .filter(|(i, _)| (i % 2 == 0) == select_even)
        .map(|(_, e)| reference(e.id()))
        .collect();
    trace.elided.entries = u64::try_from(range.len() - trace.selected_entries.len()).unwrap();
    if invent {
        trace.selected_entries.push(reference(s.ids.next_id()));
    }
    let attempt_id = s.ids.next_id();
    let command = fold::Fold {
        expected_head: s.head(),
        revision_id: s.ids.next_id(),
        after: live[prefix_len - 1].id(),
        through: None,
        checkpoint: None,
        scope: Scope::new(s.scope_draft("completed work", Declaration::Retroactive)),
        attempt_id,
        disposition: ClosureDisposition::Completed,
        reason_ref: None,
        projection_id: trace.id,
        outcome: s.outcome_with(attempt_id, vec![trace]),
        result_entry_id: s.ids.next_id(),
        decision: s.accept(ProposalKind::Fold, s.stack().last().copied()),
        trigger: s.trigger(revision::TriggerKind::Manual),
        cost: None,
        defined_by: s.next_at(),
    };
    let result = fold::fold(&s.state, command, &Rules, &s.ids);
    if invent {
        assert!(result.is_err(), "trace of an entry that never occurred");
    } else {
        s.commit_transition(result.unwrap());
    }
}

fn prepare(s: &mut Session, present: bool) {
    let Some(revision) = s.head() else { return };
    let included = if present {
        s.state
            .inbox
            .pending()
            .map(|m| SourceRef::Message {
                message_id: m.received.message_id,
            })
            .collect()
    } else {
        Vec::new()
    };
    // The current epoch's preamble, which the state does not hold.
    let preamble_ref = events(s)
        .rev()
        .find_map(|event| match &event.data {
            Payload::EpochStarted(epoch) => Some(epoch.preamble_ref),
            Payload::ContextTransitionCommitted(t) => {
                t.rebuild.as_ref().map(|r| r.epoch.preamble_ref)
            }
            _ => None,
        })
        .unwrap();
    s.commit(Payload::InvocationPrepared(invocation::InvocationInput {
        invocation_id: s.ids.next_id(),
        context_revision_id: revision,
        epoch_id: s.state.epoch_id.unwrap(),
        preamble_ref,
        observed_through_seq: s.state.applied_through_seq.unwrap(),
        included_source_refs: included,
        control_revision_ref: s.state.controls.revision.unwrap_or(s.events[0].event_ref()),
        adapter_id: "scripted".into(),
        adapter_version: "1".into(),
        wire_dialect: None,
        model_config_ref: obj("model config"),
        request_ref: obj(&format!("request for {revision}")),
        source_map_ref: None,
        omitted_bound_content: Vec::new(),
        cache_marks: None,
        reported_transformations_ref: None,
    }))
    .unwrap();
}

fn select<T>(items: impl Iterator<Item = T>, index: u8) -> Option<T> {
    let mut values: Vec<_> = items.collect();
    if values.is_empty() {
        None
    } else {
        let index = usize::from(index) % values.len();
        Some(values.swap_remove(index))
    }
}

fn request_operation(s: &Session, session_anchor: bool) -> Payload {
    let top = s.stack().last().copied();
    let mut op = OperationRecord::requested(
        s.ids.next_id(),
        ses(),
        top,
        s.state
            .invocations
            .records()
            .last()
            .map(invocation::InvocationRecord::invocation_id),
        obj("operation"),
    );
    if session_anchor {
        op.anchor = OperationAnchor::Session;
    }
    Payload::OperationRequested(op)
}

fn grant(s: &Session, scope: control::GrantScope) -> Payload {
    Payload::GrantGiven(control::Grant {
        id: s.ids.next_id(),
        permits_ref: obj("read"),
        scope,
        granted_by: ActorRef::User,
        defined_by: s.next_at(),
    })
}

fn facts(s: &mut Session, action: Action) {
    let top = s.stack().last().copied();
    let payload = match action {
        Action::Receive => Payload::MessageReceived(message::MessageReceived {
            message_id: s.ids.next_id(),
            from: ActorRef::User,
            target_session_id: ses(),
            target_attempt_id: top,
            origin: None,
            in_reply_to: None,
            content_ref: obj("user message"),
        }),
        Action::Prepare(present) => {
            prepare(s, present);
            return;
        }
        Action::Handle => {
            let Some(m) = s.state.inbox.pending().next() else {
                return;
            };
            Payload::MessageDispositionRecorded(message::MessageHandled {
                message_id: m.received.message_id,
                disposition: message::MessageDisposition::Answered,
                proposal_id: s.ids.next_id(),
            })
        }
        Action::Respond(i) => {
            let Some(record) = select(
                s.state
                    .invocations
                    .records()
                    .filter(|r| r.output_ref.is_none()),
                i,
            ) else {
                return;
            };
            Payload::InvocationCompleted(invocation::InvocationProgressed {
                invocation_id: record.invocation_id(),
                progress: invocation::InvocationProgress::OutputReceived {
                    output_ref: obj(&format!("response to {}", record.invocation_id())),
                },
            })
        }
        Action::RequestOperation(session_anchor) => request_operation(s, session_anchor),
        Action::Settle(i) => {
            let Some(op) = select(s.state.operations.outstanding(), i) else {
                return;
            };
            Payload::OperationCompleted(OperationSettled {
                operation_id: op.id,
                result_ref: Some(obj("result")),
            })
        }
        Action::Configure(n) => Payload::ConfigApplied(control::ConfigApplied {
            layer: control::ConfigLayer::UserAction,
            values_ref: obj(&format!("config {n}")),
            source: None,
        }),
        Action::Spend(n) => Payload::ControlChanged(control::ControlChange::BudgetSpent {
            budget: "tokens".into(),
            amount: u64::from(n),
        }),
        Action::RecordNote => Payload::NoteRecorded(outcome::Note {
            id: s.ids.next_id(),
            text_ref: obj("finding"),
            source_refs: Vec::new(),
            metadata: None,
            defined_by: s.next_at(),
        }),
        Action::RecordExport => Payload::ExportRecorded(refs::ExportRef {
            id: s.ids.next_id(),
            kind: "artifact".into(),
            descriptor_ref: obj("artifact descriptor"),
        }),
        Action::Revoke => {
            let Some(grant) = s.state.grants.active().next() else {
                return;
            };
            Payload::GrantRevoked(control::GrantEnded {
                grant_id: grant.id,
                reason: control::GrantEndReason::Revoked { by: ActorRef::User },
            })
        }
        Action::Grant => grant(s, control::GrantScope::Session),
        Action::GrantAttempt => {
            let Some(attempt_id) = top else { return };
            grant(s, control::GrantScope::Attempt { attempt_id })
        }
        _ => unreachable!("context instruction dispatched as a fact"),
    };
    s.commit(payload).unwrap();
}

pub(super) fn apply_action(s: &mut Session, action: Action, coverage: &mut Coverage) {
    match action {
        Action::Append(choice) => {
            let entry = s.content("work").with_retention(retention(s, choice));
            s.append(vec![entry]);
        }
        Action::Manual { second, add, life } => {
            let command = transition::Append {
                expected_head: s.head(),
                revision_id: s.ids.next_id(),
                added: vec![manual(s, second, add, retention(s, life))],
                defined_by: s.next_at(),
            };
            s.commit_transition(transition::load_capability(&s.state, command).unwrap());
        }
        Action::Invoke => invoke(s),
        Action::Deliver => deliver(s),
        Action::RewindOut => rewind_out(s),
        Action::Rebuild(kind) => rebuild(s, kind),
        Action::Redeliver => redeliver(s, coverage),
        Action::Signal => advance_signal(s),
        Action::Pair => {
            let group = s.ids.next_id();
            s.append(vec![s.grouped("call", group), s.grouped("answer", group)]);
        }
        Action::Enter => {
            s.enter("goal");
        }
        Action::Finish(depth) => finish(s, depth),
        Action::Succeed => succeed(s),
        Action::Retry => retry(s, false),
        Action::RetryAtHead => retry(s, true),
        Action::Rewind => rewind(s),
        Action::Fold {
            select_even,
            invent,
        } => fold(s, select_even, invent),
        Action::BadHead => {
            let command = transition::Append {
                expected_head: s.head(),
                revision_id: s.ids.next_id(),
                added: vec![s.content("stale work")],
                defined_by: s.next_at(),
            };
            let mut t = transition::append(&s.state, command).unwrap();
            t.revision.previous_head = Some(s.ids.next_id());
            assert!(matches!(
                s.refuse(t),
                ApplyError::Transition(transition::TransitionError::StaleHead { .. })
            ));
        }
        fact => facts(s, fact),
    }
}
