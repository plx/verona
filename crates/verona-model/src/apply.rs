//! The typed event payload enum and the pure reducer (spec 3.1, 3.5, 19).
//! Owned by #95.
//!
//! [`Payload`] maps each event kind this version reads to its typed record,
//! and implements [`EventPayload`] so that [`JournalEvent`] can type an event
//! when this version reads its kind at its schema version and keep it raw
//! otherwise. [`apply`] folds one event into a [`SessionState`].
//!
//! # Reconstruction is pure
//!
//! Applying an event never calls a model, runs a tool, renders a template,
//! queries a catalog, reads a file, or sends a message (spec 3.5). It reads
//! only the event and the state, and it infers nothing the event does not
//! record. Replaying the same journal always gives the same state.
//!
//! # Raw events are kept and skipped
//!
//! An event of a kind this version does not know, or at a newer schema
//! version than it reads, stays a [`JournalEvent::Raw`]. The reducer checks
//! its envelope, advances [`SessionState::applied_through_seq`] past it, and
//! changes nothing else. The event itself is preserved by whoever holds the
//! journal.
//!
//! # Errors leave the state unchanged
//!
//! [`apply`] checks everything an event needs before it changes anything, so
//! an event it refuses leaves the state exactly as it was.
//!
//! # Extension points
//!
//! Proposals, verdicts, and context transitions are applied by
//! [`crate::transition`] (#97), and signals and their resolutions by
//! [`crate::unwind`] (#102). Notes and learned rules are indexed for replay.
//! Exports decode to a typed payload without a separate projection. Kinds
//! without records, including artifacts and relationships, stay raw.
//!
//! # Session and operation lifecycles
//!
//! The `session.*` kinds (spec 3.8) and the full set of operation kinds
//! (spec 12.2) come from #368. `session.created` must be the journal's first
//! event, and no event, typed or raw, may follow `session.sealed`. An
//! operation's settled state is final: a second settling event, a start, or
//! an unknown outcome for a settled operation is refused, and a cancellation
//! request for one changes nothing.
//!
//! ```
//! use verona_model::apply::AnyEvent;
//! use verona_model::state::SessionState;
//!
//! let journal = r#"
//! {"id":"evt_00000000000070008000000000000002","session_id":"ses_00000000000070008000000000000001","seq":1,"recorded_at":1765400000000,"kind":"control.changed","schema_version":1,"actor":{"type":"user"},"caused_by":[],"data":{"type":"cancellation_requested"}}
//! {"id":"evt_00000000000070008000000000000003","session_id":"ses_00000000000070008000000000000001","seq":2,"recorded_at":1765400000001,"kind":"session.archived","schema_version":1,"actor":{"type":"harness"},"caused_by":[],"data":{}}
//! "#;
//! let events: Vec<AnyEvent> = journal
//!     .lines()
//!     .filter(|line| !line.is_empty())
//!     .map(|line| serde_json::from_str(line).unwrap())
//!     .collect();
//! let state = SessionState::replay(&events).unwrap();
//! assert!(state.controls.cancellation.is_some());
//! assert_eq!(state.applied_through_seq.map(|s| s.get()), Some(2));
//! ```

use serde_json::Value;

use crate::control::{CancellationRequested, ConfigApplied, ControlChange, Grant, GrantEnded};
use crate::epoch::Epoch;
use crate::event::{EventKind, EventPayload, JournalEvent, SessionEvent, SnapshotRecorded};
use crate::id::{GrantId, InvocationId, MessageId, NoteId, OperationId, Seq, SessionId};
use crate::invocation::{InvocationInput, InvocationProgressed, InvocationRecord};
use crate::message::{MessageHandled, MessageReceived, MessageSent};
use crate::operation::{
    OperationAdopted, OperationAnchor, OperationCancellationRequested, OperationDisposition,
    OperationDispositionKind, OperationOutcomeUnknown, OperationOwner, OperationRecord,
    OperationSettled, OperationStarted, OperationState, OperationTransfer,
};
use crate::outcome::Note;
use crate::policy::PolicySet;
use crate::pressure::PressureMeasured;
use crate::proposal::{Proposal, Signal, SignalResolution, Verdict};
use crate::refs::{EventRef, ExportRef, SourceRef};
use crate::session::{
    SessionChildOf, SessionChildStarted, SessionContinuedFrom, SessionCreated,
    SessionProjectAssigned, SessionRenamed, SessionResumed, SessionSealed,
};
use crate::state::{HandledMessage, ProjectAssignment, SealedSession, SessionState, SessionStatus};
use crate::transition::{ContextTransition, TransitionError, apply_transition, start_epoch};
use crate::workspace::WorkspaceRefRecorded;

/// The original journal schema version. New writers use
/// [`Payload::current_schema_version`] to select the version of their kind.
pub const SCHEMA_VERSION: u32 = 1;

// The first cancellation payload was empty. Later v1 writers also recorded
// an optional target and reason. Older readers interpreted even a targeted
// request as session-wide. Writing this kind at v2 makes them keep it raw.
const fn version_for_kind(kind: &EventKind) -> u32 {
    match kind {
        EventKind::ControlCancellationRequested => 2,
        _ => SCHEMA_VERSION,
    }
}

/// A session event with its typed payload.
pub type Event = SessionEvent<Payload>;

/// A session event as read from a journal: typed, or raw when this version
/// does not read its kind at its schema version.
pub type AnyEvent = JournalEvent<Payload>;

/// Defines [`Payload`] and its [`EventPayload`] implementation from one
/// table of `Variant(Record) = EventKind`.
macro_rules! payloads {
    ( $( $(#[doc = $doc:literal])+ $variant:ident($record:ty) = $kind:ident, )+ ) => {
        /// The typed payload of every event kind this version reads (spec
        /// 3.2, 19).
        ///
        /// Each variant is the record for one kind, written as the event's
        /// `data`. A kind with no variant here is read as a raw event.
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum Payload {
            $( $(#[doc = $doc])+ $variant($record), )+
        }

        impl Payload {
            /// Every kind this enum reads, in table order.
            pub const KINDS: &'static [EventKind] = &[$(EventKind::$kind),+];

            /// The current wire version of this typed payload's event kind.
            #[must_use]
            pub fn current_schema_version(&self) -> u32 {
                version_for_kind(&self.kind())
            }

            /// The event kind this payload belongs to.
            #[must_use]
            pub const fn kind(&self) -> EventKind {
                match self {
                    $( Self::$variant(_) => EventKind::$kind, )+
                }
            }
        }

        impl EventPayload for Payload {
            fn schema_version(kind: &EventKind) -> Option<u32> {
                match kind {
                    $( EventKind::$kind )|+ => Some(version_for_kind(kind)),
                    _ => None,
                }
            }

            fn decode(
                kind: &EventKind,
                _schema_version: u32,
                data: Value,
            ) -> Result<Self, serde_json::Error> {
                // Historical shapes currently upcast through defaults on the record.
                // In particular, CancellationRequested decodes both its empty v1
                // form and the v1 writers that already carried a target and reason.
                match kind {
                    $( EventKind::$kind => serde_json::from_value(data).map(Self::$variant), )+
                    other => Err(serde::de::Error::custom(format_args!(
                        "no typed payload for `{other}`"
                    ))),
                }
            }

            fn encode(&self) -> Result<Value, serde_json::Error> {
                match self {
                    $( Self::$variant(record) => serde_json::to_value(record), )+
                }
            }
        }
    };
}

payloads! {
    /// `session.created`: the journal's first event (spec 3.8).
    SessionCreated(SessionCreated) = SessionCreated,
    /// `session.child_started`: a child reservation in its parent (spec 3.8).
    SessionChildStarted(SessionChildStarted) = SessionChildStarted,
    /// `session.child_of`: the parent link of a newly created child (spec 3.8).
    SessionChildOf(SessionChildOf) = SessionChildOf,
    /// `session.project_assigned`: the session's project (spec 3.7, 3.8).
    SessionProjectAssigned(SessionProjectAssigned) = SessionProjectAssigned,
    /// `session.renamed`: the session's title (spec 3.8).
    SessionRenamed(SessionRenamed) = SessionRenamed,
    /// `session.resumed`: the session is active again (spec 3.8).
    SessionResumed(SessionResumed) = SessionResumed,
    /// `session.sealed`: no event follows (spec 3.8).
    SessionSealed(SessionSealed) = SessionSealed,
    /// `session.continued_from`: the session's predecessor (spec 3.8, 10.4).
    SessionContinuedFrom(SessionContinuedFrom) = SessionContinuedFrom,
    /// `config.applied`: one configuration layer (spec 3.1).
    ConfigApplied(ConfigApplied) = ConfigApplied,
    /// `policy.selected`: the session's policies (spec 17).
    PolicySelected(PolicySet) = PolicySelected,
    /// `control.changed`: a live control changed (spec 12.1).
    ControlChanged(ControlChange) = ControlChanged,
    /// `control.grant_given`: a grant was given (spec 12.1).
    GrantGiven(Grant) = ControlGrantGiven,
    /// `control.grant_revoked`: a grant ended (spec 12.1).
    GrantRevoked(GrantEnded) = ControlGrantRevoked,
    /// `control.cancellation_requested`: the user or a client asked to
    /// cancel the current work, or a named attempt or invocation (spec 12.1).
    CancellationRequested(CancellationRequested) = ControlCancellationRequested,
    /// `message.received`: a message was durably received (spec 12.3).
    MessageReceived(MessageReceived) = MessageReceived,
    /// `message.sent`: a message was sent (spec 14.2).
    MessageSent(MessageSent) = MessageSent,
    /// `message.disposition_recorded`: a received message was handled
    /// (spec 12.3).
    MessageDispositionRecorded(MessageHandled) = MessageDispositionRecorded,
    /// `epoch.started`: an epoch started (spec 4.3).
    EpochStarted(Epoch) = EpochStarted,
    /// `snapshot.recorded`: an observed inventory and its predecessor (spec 3.5).
    SnapshotRecorded(SnapshotRecorded) = SnapshotRecorded,
    /// `workspace.ref_recorded`: a checkpoint or file observation (spec 8.7).
    WorkspaceRefRecorded(WorkspaceRefRecorded) = WorkspaceRefRecorded,
    /// `invocation.prepared`: a model input was frozen (spec 13.1).
    InvocationPrepared(InvocationInput) = InvocationPrepared,
    /// `invocation.dispatched`: dispatch progress (spec 13).
    InvocationDispatched(InvocationProgressed) = InvocationDispatched,
    /// `invocation.completed`: model output was received (spec 13).
    InvocationCompleted(InvocationProgressed) = InvocationCompleted,
    /// `invocation.failed`: the invocation failed or its outcome is unknown
    /// (spec 13).
    InvocationFailed(InvocationProgressed) = InvocationFailed,
    /// `operation.requested`: an operation was requested (spec 12.2).
    OperationRequested(OperationRecord) = OperationRequested,
    /// `operation.started`: an operation is known to be running (spec 12.2).
    OperationStarted(OperationStarted) = OperationStarted,
    /// `operation.completed`: an operation completed (spec 12.2).
    OperationCompleted(OperationSettled) = OperationCompleted,
    /// `operation.failed`: an operation failed (spec 12.2).
    OperationFailed(OperationSettled) = OperationFailed,
    /// `operation.cancellation_requested`: cancellation of an operation was
    /// requested, which is not proof that it was cancelled (spec 12.2).
    OperationCancellationRequested(OperationCancellationRequested) = OperationCancellationRequested,
    /// `operation.cancelled`: an operation was confirmed cancelled (spec
    /// 12.2).
    OperationCancelled(OperationSettled) = OperationCancelled,
    /// `operation.outcome_unknown`: what happened to an operation is not
    /// known. It stays outstanding (spec 12.2).
    OperationOutcomeUnknown(OperationOutcomeUnknown) = OperationOutcomeUnknown,
    /// `operation.transferred`: an operation's anchor moved (spec 12.2).
    OperationTransferred(OperationDisposition) = OperationTransferred,
    /// `operation.adopted`: the recipient now owns the transferred operation (spec 12.2).
    OperationAdopted(OperationAdopted) = OperationAdopted,
    /// `proposal.recorded`: a lifecycle proposal (spec 7).
    ProposalRecorded(Proposal) = ProposalRecorded,
    /// `proposal.verdict_recorded`: a verdict on a proposal (spec 7).
    VerdictRecorded(Verdict) = ProposalVerdictRecorded,
    /// `signal.raised`: a signal was raised (spec 8.3). Applied by
    /// [`crate::unwind`].
    SignalRaised(Signal) = SignalRaised,
    /// `signal.resolved`: a signal was resolved (spec 8.3). Applied by
    /// [`crate::unwind`].
    SignalResolved(SignalResolution) = SignalResolved,
    /// `context.pressure_measured`: a context revision was measured against
    /// a budget (spec 10.1).
    PressureMeasured(PressureMeasured) = ContextPressureMeasured,
    /// `note.recorded`: a note (spec 9.5).
    NoteRecorded(Note) = NoteRecorded,
    /// `rule.candidate_recorded`: a stated fact with a trigger and evidence (spec 11.3).
    RuleCandidateRecorded(crate::learned::Candidate) = RuleCandidateRecorded,
    /// `rule.promoted`: a confirmation in the producing session (spec 11.3).
    RulePromoted(crate::learned::Promotion) = RulePromoted,
    /// `export.recorded`: an export (spec 9.5). Indexed by later work.
    ExportRecorded(ExportRef) = ExportRecorded,
    /// `context.transition_committed`: one atomic context transition
    /// (spec 8.1).
    ContextTransitionCommitted(Box<ContextTransition>) = ContextTransitionCommitted,
}

/// Why the reducer refused an event. The state is unchanged.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApplyError {
    /// A creation link is self-referential, duplicated, or in the wrong journal position.
    #[error("invalid child-session link")]
    InvalidChildLink,
    /// The event belongs to another session's journal.
    #[error("event is for session {found}, but this state is for session {expected}")]
    WrongSession {
        /// The session this state was built from.
        expected: SessionId,
        /// The session the event names.
        found: SessionId,
    },
    /// The event's sequence number is not after the last one applied.
    #[error("event seq {seq} is not after the last applied seq {applied_through}")]
    OutOfOrder {
        /// The last sequence number applied.
        applied_through: Seq,
        /// The event's sequence number.
        seq: Seq,
    },
    /// The envelope's kind and the payload's kind differ.
    #[error("event kind `{kind}` does not match its `{payload}` payload")]
    KindMismatch {
        /// The envelope's kind.
        kind: EventKind,
        /// The kind the payload belongs to.
        payload: EventKind,
    },
    /// A grant with this id was already given.
    #[error("grant {0} was already given")]
    DuplicateGrant(GrantId),
    /// The grant is not in force: it was never given, or it already ended.
    #[error("grant {0} is not in force")]
    GrantNotInForce(GrantId),
    /// A message with this id was already received.
    #[error("message {0} was already received")]
    DuplicateMessage(MessageId),
    /// A second note used an existing immutable note identity.
    #[error("note {0} has already been recorded")]
    DuplicateNote(NoteId),
    /// The recorded rule or its confirmation is invalid.
    #[error(transparent)]
    Learned(#[from] crate::learned::LearnedRuleError),
    /// A snapshot failed to name the preceding observation for its source.
    #[error("snapshot for {0} does not follow its recorded predecessor")]
    SnapshotMismatch(String),
    /// A checkpoint or observation disagrees with the journal.
    #[error("invalid workspace reference: {0}")]
    InvalidWorkspace(&'static str),
    /// A message with this id was already sent.
    #[error("message {0} was already sent")]
    DuplicateSentMessage(MessageId),
    /// No message with this id was received.
    #[error("message {0} was never received")]
    UnknownMessage(MessageId),
    /// The message already has a disposition.
    #[error("message {0} already has a disposition")]
    MessageAlreadyHandled(MessageId),
    /// An invocation with this id was already prepared.
    #[error("invocation {0} was already prepared")]
    DuplicateInvocation(InvocationId),
    /// No invocation with this id was prepared.
    #[error("invocation {0} was never prepared")]
    UnknownInvocation(InvocationId),
    /// An operation with this id was already requested.
    #[error("operation {0} was already requested")]
    DuplicateOperation(OperationId),
    /// No operation with this id was requested.
    #[error("operation {0} was never requested")]
    UnknownOperation(OperationId),
    /// The operation already completed, failed, or was cancelled.
    #[error("operation {0} has already settled")]
    OperationAlreadySettled(OperationId),
    /// An event tried to change an operation after this session transferred it.
    #[error("operation {0} was transferred to another session")]
    OperationTransferred(OperationId),
    /// The transfer or adoption does not match the requested owner, source, or anchor.
    #[error("invalid transfer of operation {0}: {1}")]
    InvalidOperationTransfer(OperationId, &'static str),
    /// `session.created` came after another event, or a second time. It is
    /// the journal's first event (spec 3.8).
    #[error("session.created must be the journal's first event")]
    CreatedNotFirst,
    /// An event followed `session.sealed`, which ends the journal (spec 3.8).
    #[error("the session was sealed by event {}", .0.event_id)]
    SessionSealed(EventRef),
    /// The session already records a predecessor.
    #[error("the session already continues from session {0}")]
    AlreadyContinued(SessionId),
    /// A context transition, proposal, or verdict was refused (spec 7, 8.1).
    #[error(transparent)]
    Transition(#[from] TransitionError),
}

/// An event that [`SessionState::replay`] refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("cannot apply event {} (seq {seq})", event.event_id)]
pub struct ReplayError {
    /// The refused event.
    pub event: EventRef,
    /// Its sequence number.
    pub seq: Seq,
    /// Why it was refused.
    #[source]
    pub source: ApplyError,
}

/// Applies one journal event to `state` (spec 3.1, 19).
///
/// A typed event is applied by [`apply_event`]. A raw event is checked and
/// skipped: only `applied_through_seq` moves.
///
/// # Errors
///
/// Returns an [`ApplyError`] if the event cannot follow the state. The state
/// is then unchanged.
pub fn apply(state: &mut SessionState, event: &AnyEvent) -> Result<(), ApplyError> {
    match event {
        JournalEvent::Known(event) => apply_event(state, event),
        JournalEvent::Raw(raw) => {
            check_envelope(state, raw)?;
            advance(state, raw);
            Ok(())
        }
    }
}

/// Applies one typed event to `state`.
///
/// # Errors
///
/// Returns an [`ApplyError`] if the event cannot follow the state. The state
/// is then unchanged.
pub fn apply_event(state: &mut SessionState, event: &Event) -> Result<(), ApplyError> {
    check_envelope(state, event)?;
    let payload = event.data.kind();
    if payload != event.kind {
        return Err(ApplyError::KindMismatch {
            kind: event.kind.clone(),
            payload,
        });
    }
    apply_payload(state, event)?;
    advance(state, event);
    Ok(())
}

impl SessionState {
    /// Applies one journal event. See [`apply`].
    ///
    /// # Errors
    ///
    /// Returns an [`ApplyError`] if the event cannot follow the state. The
    /// state is then unchanged.
    pub fn apply(&mut self, event: &AnyEvent) -> Result<(), ApplyError> {
        apply(self, event)
    }

    /// Applies events in order.
    ///
    /// # Errors
    ///
    /// Stops at the first event that cannot be applied and returns it. The
    /// events before it stay applied.
    pub fn apply_all<'a>(
        &mut self,
        events: impl IntoIterator<Item = &'a AnyEvent>,
    ) -> Result<(), ReplayError> {
        for event in events {
            apply(self, event).map_err(|source| ReplayError {
                event: event.event_ref(),
                seq: seq_of(event),
                source,
            })?;
        }
        Ok(())
    }

    /// The state a journal describes: its events applied in order to the
    /// empty state (spec 3.1).
    ///
    /// # Errors
    ///
    /// Returns the first event that cannot be applied.
    pub fn replay<'a>(events: impl IntoIterator<Item = &'a AnyEvent>) -> Result<Self, ReplayError> {
        let mut state = Self::default();
        state.apply_all(events)?;
        Ok(state)
    }
}

const fn seq_of(event: &AnyEvent) -> Seq {
    match event {
        JournalEvent::Known(event) => event.seq,
        JournalEvent::Raw(raw) => raw.seq,
    }
}

fn check_envelope<T>(state: &SessionState, event: &SessionEvent<T>) -> Result<(), ApplyError> {
    if let Some(sealed) = &state.session.sealed {
        return Err(ApplyError::SessionSealed(sealed.sealed_by));
    }
    if let Some(expected) = state.session_id
        && expected != event.session_id
    {
        return Err(ApplyError::WrongSession {
            expected,
            found: event.session_id,
        });
    }
    if let Some(applied_through) = state.applied_through_seq
        && event.seq <= applied_through
    {
        return Err(ApplyError::OutOfOrder {
            applied_through,
            seq: event.seq,
        });
    }
    Ok(())
}

const fn advance<T>(state: &mut SessionState, event: &SessionEvent<T>) {
    state.session_id = Some(event.session_id);
    state.applied_through_seq = Some(event.seq);
    state.last_recorded_at = Some(event.recorded_at);
}

fn apply_config(state: &mut SessionState, config: &ConfigApplied, at: EventRef) {
    state.config.push(config.clone(), at);
    state.controls.revision = Some(at);
}

fn record_snapshot(
    state: &mut SessionState,
    snapshot: &SnapshotRecorded,
) -> Result<(), ApplyError> {
    if state.snapshots.get(&snapshot.source).copied() != snapshot.previous_ref {
        return Err(ApplyError::SnapshotMismatch(snapshot.source.clone()));
    }
    state
        .snapshots
        .insert(snapshot.source.clone(), snapshot.snapshot_ref);
    Ok(())
}

/// Applies a payload. Every check comes before the first change.
fn apply_payload(state: &mut SessionState, event: &Event) -> Result<(), ApplyError> {
    let at = event.event_ref();
    let (seq, causes, actor) = (event.seq, &event.caused_by, &event.actor);
    match &event.data {
        Payload::SessionCreated(SessionCreated {}) => create_session(state, at)?,
        Payload::SessionProjectAssigned(assigned) => assign_project(state, assigned, at),
        Payload::SessionRenamed(renamed) => state.session.title = Some(renamed.title.clone()),
        Payload::SessionResumed(_) => state.session.status = Some(SessionStatus::Active),
        Payload::SessionSealed(sealed) => seal_session(state, sealed, at),
        Payload::SessionContinuedFrom(continued) => continue_session(state, continued)?,
        Payload::SessionChildStarted(child) => record_child(state, *child, at)?,
        Payload::SessionChildOf(parent) => record_parent(state, *parent, at, seq)?,
        Payload::ConfigApplied(config) => apply_config(state, config, at),
        Payload::PolicySelected(policies) => state.policies = Some(policies.clone()),
        Payload::ControlChanged(change) => state.controls.apply(change, at),
        Payload::CancellationRequested(request) => {
            state.controls.request_cancellation(request, at);
        }
        Payload::GrantGiven(grant) => {
            if state.grants.contains(grant.id) {
                return Err(ApplyError::DuplicateGrant(grant.id));
            }
            state.grants.give(grant.clone());
        }
        Payload::GrantRevoked(ended) => {
            if !state.grants.end(ended.clone(), at) {
                return Err(ApplyError::GrantNotInForce(ended.grant_id));
            }
        }
        Payload::MessageReceived(received) => receive_message(state, received, at, seq)?,
        Payload::MessageSent(sent) => {
            if state.outbox.contains(sent.message_id) {
                return Err(ApplyError::DuplicateSentMessage(sent.message_id));
            }
            state.outbox.send(sent.clone(), at);
        }
        Payload::MessageDispositionRecorded(handled) => {
            let message = state
                .inbox
                .get_mut(handled.message_id)
                .ok_or(ApplyError::UnknownMessage(handled.message_id))?;
            if message.handled.is_some() {
                return Err(ApplyError::MessageAlreadyHandled(handled.message_id));
            }
            message.handled = Some(HandledMessage {
                handled: handled.clone(),
                handled_by: at,
            });
        }
        Payload::EpochStarted(epoch) => start_epoch(state, epoch)?,
        Payload::SnapshotRecorded(snapshot) => record_snapshot(state, snapshot)?,
        Payload::WorkspaceRefRecorded(record) => {
            state
                .workspace
                .record(record, at, state.epoch_id, state.context.head())?;
        }
        Payload::PressureMeasured(measured) => state.record_pressure(*measured, at),
        Payload::InvocationPrepared(input) => prepare_invocation(state, input)?,
        Payload::InvocationDispatched(progressed)
        | Payload::InvocationCompleted(progressed)
        | Payload::InvocationFailed(progressed) => {
            state
                .invocations
                .get_mut(progressed.invocation_id)
                .ok_or(ApplyError::UnknownInvocation(progressed.invocation_id))?
                .record(&progressed.progress);
        }
        Payload::OperationRequested(record) => request_operation(state, record)?,
        Payload::OperationStarted(started) => start_operation(state, started)?,
        Payload::OperationCompleted(settled) => {
            settle_operation(state, settled, OperationState::Completed)?;
        }
        Payload::OperationFailed(settled) => {
            settle_operation(state, settled, OperationState::Failed)?;
        }
        Payload::OperationCancelled(settled) => {
            settle_operation(state, settled, OperationState::Cancelled)?;
        }
        Payload::OperationCancellationRequested(request) => {
            let record = operation_mut(state, request.operation_id)?;
            // A request that races a result changes nothing once the
            // operation has settled.
            request_operation_cancellation(record);
        }
        Payload::OperationOutcomeUnknown(unknown) => {
            unsettled_operation_mut(state, unknown.operation_id)?.state = OperationState::Unknown;
        }
        Payload::OperationTransferred(disposition) => {
            transfer_operation(state, disposition, at)?;
        }
        Payload::OperationAdopted(adoption) => adopt_operation(state, adoption, at, causes)?,
        Payload::ProposalRecorded(proposal) => state.context.record_proposal(proposal)?,
        Payload::VerdictRecorded(verdict) => state.context.record_verdict(verdict)?,
        Payload::ContextTransitionCommitted(t) => apply_transition(state, t, at)?,
        // Extension points: later issues apply these. They decode here so
        // that a journal holding them is typed.
        Payload::SignalRaised(signal) => crate::unwind::record_signal(state, signal)?,
        Payload::SignalResolved(r) => crate::unwind::record_resolution(state, r)?,
        Payload::NoteRecorded(note) => record_note(state, note, event)?,
        Payload::RuleCandidateRecorded(rule) => crate::learned::record(state, rule, at)?,
        Payload::RulePromoted(promotion) => crate::learned::promote(state, promotion, at, actor)?,
        Payload::ExportRecorded(_) => {}
    }
    Ok(())
}

fn receive_message(
    state: &mut SessionState,
    received: &MessageReceived,
    at: EventRef,
    seq: Seq,
) -> Result<(), ApplyError> {
    if state.inbox.get(received.message_id).is_some() {
        return Err(ApplyError::DuplicateMessage(received.message_id));
    }
    state.inbox.receive(received.clone(), at, seq);
    Ok(())
}

fn record_note(state: &mut SessionState, note: &Note, event: &Event) -> Result<(), ApplyError> {
    if state.notes.contains_key(&note.id) {
        return Err(ApplyError::DuplicateNote(note.id));
    }
    state.notes.insert(note.id, note.clone());
    if note.defined_by == event.event_ref()
        && let crate::refs::ActorRef::Model {
            invocation_id: Some(invocation),
        } = event.actor
        && let Some(attribution) = &event.attribution
        && attribution.invocation_id == Some(invocation)
        && let Some(id) = attribution.operation_id
        && let Some(op) = state.operations.get(id)
        && op.session_id == event.session_id
        && op.origin_invocation_id == Some(invocation)
        && op.state == OperationState::Completed
    {
        state.operations.note_operations.insert(note.id, id);
    }
    Ok(())
}

fn record_child(
    state: &mut SessionState,
    child: SessionChildStarted,
    at: EventRef,
) -> Result<(), ApplyError> {
    if child.child_session_id == at.session_id
        || state.session.children.contains_key(&child.child_session_id)
    {
        return Err(ApplyError::InvalidChildLink);
    }
    state
        .session
        .children
        .insert(child.child_session_id, (child, at));
    Ok(())
}

fn record_parent(
    state: &mut SessionState,
    parent: SessionChildOf,
    at: EventRef,
    seq: Seq,
) -> Result<(), ApplyError> {
    if state.session.created_by.is_none()
        || state.applied_through_seq != Some(Seq::new(1))
        || seq != Seq::new(2)
        || parent.parent_session_id == at.session_id
        || parent.cause.session_id != parent.parent_session_id
    {
        return Err(ApplyError::InvalidChildLink);
    }
    state.session.parent = Some(parent);
    Ok(())
}

/// Applies `session.created`, which must be the journal's first event
/// (spec 3.8).
const fn create_session(state: &mut SessionState, at: EventRef) -> Result<(), ApplyError> {
    if state.applied_through_seq.is_some() {
        return Err(ApplyError::CreatedNotFirst);
    }
    state.session.created_by = Some(at);
    state.session.status = Some(SessionStatus::Active);
    Ok(())
}

/// Applies `session.project_assigned`. A later assignment corrects an
/// earlier one, so it replaces it (spec 3.8).
fn assign_project(state: &mut SessionState, assigned: &SessionProjectAssigned, at: EventRef) {
    state.session.project = Some(ProjectAssignment {
        assigned: assigned.clone(),
        assigned_by: at,
    });
}

/// Applies `session.sealed`. [`check_envelope`] refuses every later event.
fn seal_session(state: &mut SessionState, sealed: &SessionSealed, at: EventRef) {
    state.session.status = Some(SessionStatus::Sealed);
    state.session.sealed = Some(SealedSession {
        sealed: sealed.clone(),
        sealed_by: at,
    });
}

/// Applies `session.continued_from`. A session has one predecessor.
const fn continue_session(
    state: &mut SessionState,
    continued: &SessionContinuedFrom,
) -> Result<(), ApplyError> {
    if let Some(earlier) = &state.session.continued_from {
        return Err(ApplyError::AlreadyContinued(earlier.predecessor_session_id));
    }
    state.session.continued_from = Some(*continued);
    Ok(())
}

fn transfer_operation(
    state: &mut SessionState,
    disposition: &OperationDisposition,
    at: EventRef,
) -> Result<(), ApplyError> {
    let id = disposition.operation_id;
    let foreign = match disposition.new_owner {
        Some(OperationOwner::Session(owner)) if owner != at.session_id => Some(owner),
        _ => None,
    };
    let Some(recipient) = foreign else {
        let record = operation_mut(state, id)?;
        if record.state == OperationState::Transferred {
            return Err(ApplyError::OperationTransferred(id));
        }
        apply_disposition(record, disposition);
        return Ok(());
    };
    if disposition.disposition != OperationDispositionKind::Transferred {
        return Err(ApplyError::InvalidOperationTransfer(
            id,
            "a foreign owner needs a transfer",
        ));
    }
    let record = unsettled_operation_mut(state, id)?;
    if record.session_id != at.session_id {
        return Err(ApplyError::InvalidOperationTransfer(
            id,
            "the donor does not own the operation",
        ));
    }
    let transfer = OperationTransfer {
        operation: record.clone(),
        recipient,
        transferred_by: at,
    };
    record.state = OperationState::Transferred;
    state.operations.transfers.insert(id, transfer);
    Ok(())
}

fn adopt_operation(
    state: &mut SessionState,
    adoption: &OperationAdopted,
    at: EventRef,
    causes: &[EventRef],
) -> Result<(), ApplyError> {
    let transfer = &adoption.transfer;
    let source = &transfer.operation;
    let id = source.id;
    if transfer.recipient != at.session_id
        || source.session_id == at.session_id
        || transfer.transferred_by.session_id != source.session_id
        || !causes.contains(&transfer.transferred_by)
        || !source.state.is_outstanding()
    {
        return Err(ApplyError::InvalidOperationTransfer(
            id,
            "the transfer does not match this adoption",
        ));
    }
    if let OperationAnchor::Attempt(anchor) = adoption.anchor
        && (state.attempts.get(anchor).is_none() || state.context.is_closed(anchor))
    {
        return Err(ApplyError::InvalidOperationTransfer(
            id,
            "the recipient attempt is not open",
        ));
    }
    // An operation can return after a later transfer. Its immutable identity
    // must still agree, and the original incoming transfer cannot be replayed.
    if state.operations.has_adopted(transfer.transferred_by)
        || state.operations.get(id).is_some_and(|old| {
            old.state != OperationState::Transferred
                || old.request_ref != source.request_ref
                || old.origin_attempt_id != source.origin_attempt_id
                || old.origin_invocation_id != source.origin_invocation_id
        })
    {
        return Err(ApplyError::DuplicateOperation(id));
    }
    let mut local = source.clone();
    local.session_id = at.session_id;
    local.anchor = adoption.anchor;
    state.operations.adoptions.insert(transfer.transferred_by);
    state.operations.insert(local);
    Ok(())
}

fn request_operation(state: &mut SessionState, record: &OperationRecord) -> Result<(), ApplyError> {
    if state.operations.contains(record.id) {
        return Err(ApplyError::DuplicateOperation(record.id));
    }
    state.operations.insert(record.clone());
    Ok(())
}

/// Applies `operation.started`. Only a requested operation starts running:
/// a pending cancellation request or an unknown outcome stands until a
/// settling event replaces it (spec 12.2).
fn start_operation(state: &mut SessionState, started: &OperationStarted) -> Result<(), ApplyError> {
    let record = unsettled_operation_mut(state, started.operation_id)?;
    if record.state == OperationState::Requested {
        record.state = OperationState::Running;
    }
    Ok(())
}

/// Records a prepared invocation, and that each pending or handled message
/// its input names was presented in it (spec 12.3).
fn prepare_invocation(state: &mut SessionState, input: &InvocationInput) -> Result<(), ApplyError> {
    let id = input.invocation_id;
    if state.invocations.contains(id) {
        return Err(ApplyError::DuplicateInvocation(id));
    }
    for source in &input.included_source_refs {
        if let SourceRef::Message { message_id } = source
            && let Some(message) = state.inbox.get_mut(*message_id)
            && message.presented_in.last() != Some(&id)
        {
            message.presented_in.push(id);
        }
    }
    state
        .invocations
        .insert(InvocationRecord::prepared(input.clone()));
    Ok(())
}

fn operation_mut(
    state: &mut SessionState,
    id: OperationId,
) -> Result<&mut OperationRecord, ApplyError> {
    state
        .operations
        .get_mut(id)
        .ok_or(ApplyError::UnknownOperation(id))
}

/// The operation with this id, if it has not settled. A settled state is
/// final (spec 12.2).
fn unsettled_operation_mut(
    state: &mut SessionState,
    id: OperationId,
) -> Result<&mut OperationRecord, ApplyError> {
    let record = operation_mut(state, id)?;
    if record.state == OperationState::Transferred {
        return Err(ApplyError::OperationTransferred(id));
    }
    if record.state.is_settled() {
        return Err(ApplyError::OperationAlreadySettled(id));
    }
    Ok(record)
}

/// Marks a requested or running operation as cancellation-requested. A
/// request for a settled operation changes nothing, and an unknown outcome
/// stays unknown until reconciliation settles it (spec 12.2).
const fn request_operation_cancellation(record: &mut OperationRecord) {
    if matches!(
        record.state,
        OperationState::Requested | OperationState::Running
    ) {
        record.state = OperationState::CancellationRequested;
    }
}

fn settle_operation(
    state: &mut SessionState,
    settled: &OperationSettled,
    outcome: OperationState,
) -> Result<(), ApplyError> {
    let record = unsettled_operation_mut(state, settled.operation_id)?;
    record.state = outcome;
    if settled.result_ref.is_some() {
        record.result_ref = settled.result_ref;
    }
    Ok(())
}

/// Applies an operation disposition (spec 12.2). Retaining or transferring
/// an operation to a new owner moves its anchor; requesting cancellation
/// marks an outstanding operation; awaiting it changes nothing.
pub(crate) const fn apply_disposition(
    record: &mut OperationRecord,
    disposition: &OperationDisposition,
) {
    match disposition.disposition {
        OperationDispositionKind::Retained | OperationDispositionKind::Transferred => {
            match disposition.new_owner {
                Some(OperationOwner::Attempt(attempt)) => {
                    record.anchor = OperationAnchor::Attempt(attempt);
                }
                Some(OperationOwner::Session(_)) => record.anchor = OperationAnchor::Session,
                None => {}
            }
        }
        OperationDispositionKind::CancellationRequested => {
            request_operation_cancellation(record);
        }
        OperationDispositionKind::Awaited => {}
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::Path;

    use proptest::prelude::*;
    use serde_json::{Map, json};

    use super::*;
    use crate::control::{
        ApprovalMode, CancellationTarget, ConfigLayer, DecisionKind, GrantEndReason, GrantScope,
    };
    use crate::epoch::EpochReason;
    use crate::fold::harness::id;
    use crate::id::{AttemptId, ObjectRef, PolicyId};
    use crate::invocation::{DispatchStatus, InvocationProgress};
    use crate::message::MessageDisposition;
    use crate::refs::{ActorRef, Timestamp};
    use crate::session::{ProjectBasis, SealReason};

    fn ses() -> SessionId {
        id(1)
    }

    fn obj(name: &str) -> ObjectRef {
        ObjectRef::of(name.as_bytes())
    }

    fn defined_by() -> EventRef {
        EventRef {
            session_id: ses(),
            event_id: id(2),
        }
    }

    fn envelope<T>(seq: u64, kind: EventKind, data: T) -> SessionEvent<T> {
        SessionEvent {
            id: id(0xE000 + u128::from(seq)),
            session_id: ses(),
            seq: Seq::new(seq),
            recorded_at: Timestamp::from_millis(1_765_400_000_000 + i64::try_from(seq).unwrap()),
            occurred_at: None,
            schema_version: version_for_kind(&kind),
            kind,
            actor: ActorRef::User,
            caused_by: Vec::new(),
            attribution: None,
            command_id: None,
            data,
            unknown_fields: Map::new(),
        }
    }

    fn typed(seq: u64, data: Payload) -> AnyEvent {
        JournalEvent::Known(envelope(seq, data.kind(), data))
    }

    fn raw(seq: u64) -> AnyEvent {
        JournalEvent::Raw(envelope(
            seq,
            EventKind::parse("session.archived"),
            json!({ "seq": seq }),
        ))
    }

    /// Builds a journal with consecutive sequence numbers.
    #[derive(Default)]
    struct Journal(Vec<AnyEvent>);

    impl Journal {
        fn next_seq(&self) -> u64 {
            u64::try_from(self.0.len()).unwrap() + 1
        }

        fn push(&mut self, data: Payload) -> EventRef {
            let event = typed(self.next_seq(), data);
            let at = event.event_ref();
            self.0.push(event);
            at
        }

        fn push_raw(&mut self) {
            self.0.push(raw(self.next_seq()));
        }

        fn replay(&self) -> SessionState {
            SessionState::replay(&self.0).unwrap()
        }
    }

    fn config(layer: ConfigLayer, values: &str) -> Payload {
        Payload::ConfigApplied(ConfigApplied {
            layer,
            values_ref: obj(values),
            source: None,
        })
    }

    fn grant(n: u128, scope: GrantScope) -> Grant {
        Grant {
            id: id(0x6000 + n),
            permits_ref: obj("permits"),
            scope,
            granted_by: ActorRef::User,
            defined_by: defined_by(),
        }
    }

    fn revoke(n: u128) -> Payload {
        Payload::GrantRevoked(GrantEnded {
            grant_id: id(0x6000 + n),
            reason: GrantEndReason::Revoked { by: ActorRef::User },
        })
    }

    fn received(n: u128) -> Payload {
        Payload::MessageReceived(MessageReceived {
            message_id: id(0x7000 + n),
            from: ActorRef::User,
            target_session_id: ses(),
            target_attempt_id: None,
            origin: None,
            in_reply_to: None,
            content_ref: obj("message"),
        })
    }

    fn sent(n: u128) -> Payload {
        Payload::MessageSent(MessageSent {
            message_id: id(0x7000 + n),
            target_session_id: id(9),
            target_attempt_id: None,
            in_reply_to: None,
            content_ref: obj("reply"),
        })
    }

    fn handled(n: u128) -> Payload {
        Payload::MessageDispositionRecorded(MessageHandled {
            message_id: id(0x7000 + n),
            disposition: MessageDisposition::Answered,
            proposal_id: id(0x8000 + n),
        })
    }

    fn input(n: u128, messages: &[u128]) -> InvocationInput {
        InvocationInput {
            invocation_id: id(0x9000 + n),
            context_revision_id: id(3),
            epoch_id: id(4),
            preamble_ref: obj("preamble"),
            observed_through_seq: Seq::new(1),
            included_source_refs: messages
                .iter()
                .map(|m| SourceRef::Message {
                    message_id: id(0x7000 + m),
                })
                .collect(),
            control_revision_ref: defined_by(),
            adapter_id: "anthropic".into(),
            adapter_version: "1".to_owned(),
            wire_dialect: None,
            model_config_ref: obj("model"),
            request_ref: obj("request"),
            source_map_ref: None,
            omitted_bound_content: Vec::new(),
            cache_marks: None,
            reported_transformations_ref: None,
        }
    }

    fn progressed(n: u128, progress: InvocationProgress) -> Payload {
        let progressed = InvocationProgressed {
            invocation_id: id(0x9000 + n),
            progress,
        };
        match progressed.progress {
            InvocationProgress::OutputReceived { .. } => Payload::InvocationCompleted(progressed),
            InvocationProgress::Failed { .. } | InvocationProgress::OutcomeUnknown => {
                Payload::InvocationFailed(progressed)
            }
            InvocationProgress::DispatchIntended
            | InvocationProgress::DispatchAttempted { .. }
            | InvocationProgress::Acknowledged => Payload::InvocationDispatched(progressed),
        }
    }

    fn op_id(n: u128) -> OperationId {
        id(0xA000 + n)
    }

    fn attempt(n: u128) -> AttemptId {
        id(0xB000 + n)
    }

    fn requested(n: u128, origin: Option<u128>) -> Payload {
        Payload::OperationRequested(OperationRecord::requested(
            op_id(n),
            ses(),
            origin.map(attempt),
            None,
            obj("request"),
        ))
    }

    fn settled(n: u128, result: &str) -> OperationSettled {
        OperationSettled {
            operation_id: op_id(n),
            result_ref: Some(obj(result)),
        }
    }

    fn assigned(project: &str, working_directory: Option<&str>) -> Payload {
        Payload::SessionProjectAssigned(SessionProjectAssigned {
            project_id: project.into(),
            basis: ProjectBasis::OriginUrl,
            working_directory: serde_json::from_value(json!(working_directory)).unwrap(),
            source: None,
        })
    }

    fn continued_from() -> SessionContinuedFrom {
        SessionContinuedFrom {
            predecessor_session_id: id(8),
            frontier: EventRef {
                session_id: id(8),
                event_id: id(0xE0FF),
            },
            handoff_ref: obj("handoff"),
        }
    }

    fn started(n: u128) -> Payload {
        Payload::OperationStarted(OperationStarted {
            operation_id: op_id(n),
        })
    }

    fn outcome_unknown(n: u128) -> Payload {
        Payload::OperationOutcomeUnknown(OperationOutcomeUnknown {
            operation_id: op_id(n),
            reason_ref: None,
        })
    }

    fn cancel_op(n: u128) -> Payload {
        Payload::OperationCancellationRequested(OperationCancellationRequested {
            operation_id: op_id(n),
        })
    }

    fn epoch(n: u128) -> Payload {
        Payload::EpochStarted(Epoch {
            id: id(0xC000 + n),
            session_id: ses(),
            preamble_ref: obj("preamble"),
            reason: EpochReason::SessionStart,
            rebuilt_from: None,
            defined_by: defined_by(),
        })
    }

    fn policies() -> PolicySet {
        let p = |name: &str| PolicyId::new(name, 1).unwrap();
        PolicySet {
            scope_regime: p("regime.default"),
            approval: p("approval.manual"),
            signal_resolution: p("signal.default"),
            projection: p("projection.default"),
            relief: p("relief.default"),
            capability: p("capability.default"),
        }
    }

    #[test]
    fn snapshot_chains_replay_independently_and_refuse_an_obsolete_predecessor() {
        let mut journal = Journal::default();
        let snapshot = |source: &str, name: &str, previous_ref| {
            Payload::SnapshotRecorded(SnapshotRecorded {
                source: source.to_owned(),
                snapshot_ref: obj(name),
                previous_ref,
            })
        };
        journal.push(snapshot("mcp:one", "a", None));
        journal.push(snapshot("mcp:two", "b", None));
        journal.push(snapshot("mcp:one", "c", Some(obj("a"))));
        let mut state = journal.replay();
        assert_eq!(state.snapshots["mcp:one"], obj("c"));
        assert_eq!(state.snapshots["mcp:two"], obj("b"));
        let obsolete = typed(4, snapshot("mcp:one", "d", Some(obj("a"))));
        assert!(matches!(
            state.apply(&obsolete),
            Err(ApplyError::SnapshotMismatch(_))
        ));
        assert_eq!(state, journal.replay());
    }

    #[test]
    fn pressure_measured_keeps_the_latest_measurement() {
        use crate::pressure::{Measurement, PressureTier};
        let measured = |tokens: u64, tier: PressureTier| {
            Payload::PressureMeasured(PressureMeasured::new(
                id(0xD001),
                obj("model config"),
                Measurement {
                    estimated_tokens: tokens,
                    budget_tokens: 1_000,
                    tier,
                },
            ))
        };
        let mut journal = Journal::default();
        assert_eq!(journal.replay().pressure, None);
        journal.push(measured(900, PressureTier::Soft));
        journal.push(measured(1_100, PressureTier::Hard));
        let state = journal.replay();
        let pressure = state.pressure.unwrap();
        assert_eq!(pressure.estimated_tokens, 1_100);
        assert_eq!(pressure.tier, PressureTier::Hard);

        let event = &journal.0[1];
        let line = serde_json::to_string(event).unwrap();
        assert!(line.contains("\"kind\":\"context.pressure_measured\""));
        let read: AnyEvent = serde_json::from_str(&line).unwrap();
        assert_eq!(&read, event);
    }

    #[test]
    fn typed_kinds_are_known_distinct_and_versioned() {
        let kinds: HashSet<&str> = Payload::KINDS.iter().map(EventKind::as_str).collect();
        assert_eq!(kinds.len(), Payload::KINDS.len());
        for kind in Payload::KINDS {
            assert!(kind.is_known(), "{kind}");
            let expected = if *kind == EventKind::ControlCancellationRequested {
                2
            } else {
                1
            };
            assert_eq!(Payload::schema_version(kind), Some(expected));
        }
        for name in EventKind::KNOWN {
            if !kinds.contains(name) {
                assert_eq!(Payload::schema_version(&EventKind::parse(name)), None);
            }
        }
        assert_eq!(
            Payload::schema_version(&EventKind::parse("session.archived")),
            None
        );
    }

    #[test]
    fn typed_events_round_trip_through_json() {
        let samples = [
            config(ConfigLayer::Project, "project"),
            Payload::PolicySelected(policies()),
            Payload::SnapshotRecorded(SnapshotRecorded {
                source: "mcp:notes".to_owned(),
                snapshot_ref: obj("new"),
                previous_ref: Some(obj("old")),
            }),
            Payload::ControlChanged(ControlChange::BudgetSpent {
                budget: "tokens".to_owned(),
                amount: 5,
            }),
            Payload::GrantGiven(grant(1, GrantScope::Session)),
            revoke(1),
            Payload::CancellationRequested(CancellationRequested::default()),
            Payload::CancellationRequested(CancellationRequested {
                target: Some(CancellationTarget::Invocation {
                    invocation_id: id(0x9001),
                }),
                reason_ref: Some(obj("why")),
            }),
            Payload::SessionCreated(SessionCreated {}),
            assigned("github.com/plx/verona", Some("/work/verona")),
            Payload::SessionRenamed(SessionRenamed {
                title: "Fix the build".to_owned(),
            }),
            Payload::SessionResumed(SessionResumed {}),
            Payload::SessionContinuedFrom(continued_from()),
            Payload::SessionSealed(SessionSealed {
                reason: SealReason::HandedOff,
                continued_as: Some(id(9)),
            }),
            Payload::OperationStarted(OperationStarted {
                operation_id: op_id(1),
            }),
            Payload::OperationCancelled(settled(1, "partial")),
            Payload::OperationOutcomeUnknown(OperationOutcomeUnknown {
                operation_id: op_id(1),
                reason_ref: Some(obj("crash")),
            }),
            received(1),
            sent(2),
            handled(1),
            epoch(1),
            Payload::InvocationPrepared(input(1, &[1])),
            progressed(
                1,
                InvocationProgress::OutputReceived {
                    output_ref: obj("out"),
                },
            ),
            requested(1, Some(1)),
            Payload::OperationCompleted(settled(1, "done")),
            Payload::OperationFailed(OperationSettled {
                operation_id: op_id(1),
                result_ref: None,
            }),
            Payload::OperationCancellationRequested(OperationCancellationRequested {
                operation_id: op_id(1),
            }),
            Payload::OperationTransferred(OperationDisposition {
                operation_id: op_id(1),
                disposition: OperationDispositionKind::Transferred,
                new_owner: Some(OperationOwner::Attempt(attempt(2))),
            }),
        ];
        for (seq, payload) in (1..).zip(samples) {
            let event = typed(seq, payload);
            let text = serde_json::to_string(&event).unwrap();
            let read: AnyEvent = serde_json::from_str(&text).unwrap();
            assert!(matches!(read, JournalEvent::Known(_)), "{text}");
            assert_eq!(read, event, "{text}");
        }
    }

    #[test]
    fn wire_form_of_a_typed_payload() {
        let event = typed(
            1,
            Payload::CancellationRequested(CancellationRequested::default()),
        );
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["kind"], "control.cancellation_requested");
        assert_eq!(value["data"], json!({}));
        let event = typed(2, Payload::OperationCompleted(settled(1, "done")));
        let value = serde_json::to_value(&event).unwrap();
        assert_eq!(value["kind"], "operation.completed");
        assert_eq!(value["data"]["operation_id"], op_id(1).to_string());
    }

    #[test]
    fn unknown_kinds_and_newer_schemas_are_kept_and_skipped() {
        let mut journal = Journal::default();
        journal.push_raw();
        let mut newer = envelope(
            2,
            EventKind::ControlChanged,
            json!({ "type": "cancellation_requested", "new_field": true }),
        );
        newer.schema_version = SCHEMA_VERSION + 1;
        let newer: AnyEvent = JournalEvent::from_raw(newer).unwrap();
        assert!(matches!(newer, JournalEvent::Raw(_)));
        journal.0.push(newer);

        let state = journal.replay();
        assert_eq!(state.applied_through_seq, Some(Seq::new(2)));
        assert_eq!(state.session_id, Some(ses()));
        assert_eq!(state.controls.cancellation, None);
        assert_eq!(
            state.last_recorded_at,
            Some(Timestamp::from_millis(1_765_400_000_002))
        );
        let rest = SessionState {
            session_id: None,
            applied_through_seq: None,
            last_recorded_at: None,
            ..state
        };
        assert_eq!(rest, SessionState::default());
    }

    #[test]
    fn configuration_layers_apply_in_order() {
        let mut journal = Journal::default();
        let first = journal.push(config(ConfigLayer::Default, "defaults"));
        journal.push(config(ConfigLayer::Project, "project"));
        let latest = journal.push(config(ConfigLayer::Default, "defaults again"));
        let state = journal.replay();
        let layers: Vec<_> = state
            .config
            .applied()
            .map(|a| (a.config.layer, a.config.values_ref))
            .collect();
        assert_eq!(
            layers,
            [
                (ConfigLayer::Default, obj("defaults")),
                (ConfigLayer::Project, obj("project")),
                (ConfigLayer::Default, obj("defaults again")),
            ]
        );
        assert_eq!(state.config.applied().next().unwrap().applied_by, first);
        assert_eq!(
            state
                .config
                .latest(ConfigLayer::Default)
                .unwrap()
                .applied_by,
            latest
        );
        assert!(state.config.latest(ConfigLayer::Global).is_none());
    }

    #[test]
    fn controls_and_policies_follow_the_journal() {
        let mut journal = Journal::default();
        journal.push(Payload::ControlChanged(ControlChange::ApprovalMode {
            decision: DecisionKind::ToolPermission,
            mode: ApprovalMode::AcceptAll,
        }));
        journal.push(Payload::ControlChanged(ControlChange::BudgetLimit {
            budget: "tokens".to_owned(),
            limit: Some(100),
        }));
        journal.push(Payload::ControlChanged(ControlChange::BudgetSpent {
            budget: "tokens".to_owned(),
            amount: 40,
        }));
        let cancel = journal.push(Payload::CancellationRequested(
            CancellationRequested::default(),
        ));
        journal.push(Payload::PolicySelected(policies()));

        let state = journal.replay();
        assert_eq!(
            state.controls.approval.get(DecisionKind::ToolPermission),
            ApprovalMode::AcceptAll
        );
        assert_eq!(state.controls.budgets["tokens"].remaining(), Some(60));
        assert_eq!(state.controls.cancellation, Some(cancel));
        assert_eq!(state.controls.revision, Some(cancel));
        assert_eq!(state.policies, Some(policies()));
    }

    #[test]
    fn grants_are_given_and_end() {
        let mut journal = Journal::default();
        journal.push(Payload::GrantGiven(grant(1, GrantScope::Session)));
        journal.push(Payload::GrantGiven(grant(
            2,
            GrantScope::Attempt {
                attempt_id: attempt(1),
            },
        )));
        let state = journal.replay();
        assert_eq!(state.grants.active().count(), 2);
        let ending: Vec<_> = state.grants.ending_with(attempt(1)).map(|g| g.id).collect();
        assert_eq!(ending, [id(0x6002)]);
        assert_eq!(state.grants.ending_with(attempt(2)).count(), 0);

        let ended = journal.push(revoke(1));
        let state = journal.replay();
        assert!(state.grants.get(id(0x6001)).is_none());
        let record = state.grants.ended(id(0x6001)).unwrap();
        assert_eq!(record.ended_by, ended);
        assert_eq!(record.grant, grant(1, GrantScope::Session));

        let mut state = state;
        let again = typed(journal.next_seq(), revoke(1));
        assert_eq!(
            state.apply(&again),
            Err(ApplyError::GrantNotInForce(id(0x6001)))
        );
        let regive = typed(
            journal.next_seq(),
            Payload::GrantGiven(grant(1, GrantScope::Session)),
        );
        assert_eq!(
            state.apply(&regive),
            Err(ApplyError::DuplicateGrant(id(0x6001)))
        );
    }

    #[test]
    fn messages_keep_receipt_presentation_and_handling_apart() {
        let mut journal = Journal::default();
        let receipt = journal.push(received(1));
        journal.push(received(2));
        journal.push(Payload::InvocationPrepared(input(1, &[1, 1, 3])));
        journal.push(Payload::InvocationPrepared(input(2, &[1, 2])));
        let state = journal.replay();
        let first = state.inbox.get(id(0x7001)).unwrap();
        assert_eq!(first.received_by, receipt);
        assert_eq!(first.presented_in, [id(0x9001), id(0x9002)]);
        assert!(first.is_pending());
        assert_eq!(state.inbox.pending().count(), 2);

        let disposition = journal.push(handled(1));
        journal.push(sent(5));
        let state = journal.replay();
        let first = state.inbox.get(id(0x7001)).unwrap();
        let handled_record = first.handled.as_ref().unwrap();
        assert_eq!(handled_record.handled_by, disposition);
        assert_eq!(
            handled_record.handled.disposition,
            MessageDisposition::Answered
        );
        // Presentation is kept after handling: the facts are separate.
        assert_eq!(first.presented_in.len(), 2);
        let pending: Vec<_> = state
            .inbox
            .pending()
            .map(|m| m.received.message_id)
            .collect();
        assert_eq!(pending, [id(0x7002)]);
        assert!(state.outbox.get(id(0x7005)).is_some());
        assert_eq!(state.outbox.messages().count(), 1);

        let mut state = state;
        let next = journal.next_seq();
        assert_eq!(
            state.apply(&typed(next, handled(1))),
            Err(ApplyError::MessageAlreadyHandled(id(0x7001)))
        );
        assert_eq!(
            state.apply(&typed(next, handled(3))),
            Err(ApplyError::UnknownMessage(id(0x7003)))
        );
        assert_eq!(
            state.apply(&typed(next, received(2))),
            Err(ApplyError::DuplicateMessage(id(0x7002)))
        );
        assert_eq!(
            state.apply(&typed(next, sent(5))),
            Err(ApplyError::DuplicateSentMessage(id(0x7005)))
        );
    }

    #[test]
    fn invocations_record_their_dispatch() {
        let mut journal = Journal::default();
        journal.push(Payload::InvocationPrepared(input(1, &[])));
        let state = journal.replay();
        assert_eq!(
            state.invocations.get(id(0x9001)).unwrap().status,
            DispatchStatus::Prepared
        );
        journal.push(progressed(
            1,
            InvocationProgress::DispatchAttempted { attempt_ref: None },
        ));
        journal.push(progressed(
            1,
            InvocationProgress::OutputReceived {
                output_ref: obj("output"),
            },
        ));
        let state = journal.replay();
        let record = state.invocations.get(id(0x9001)).unwrap();
        assert_eq!(record.status, DispatchStatus::Responded);
        assert!(record.model_received());
        assert_eq!(record.output_ref, Some(obj("output")));

        let mut state = state;
        let next = journal.next_seq();
        assert_eq!(
            state.apply(&typed(
                next,
                progressed(2, InvocationProgress::Acknowledged)
            )),
            Err(ApplyError::UnknownInvocation(id(0x9002)))
        );
        assert_eq!(
            state.apply(&typed(next, Payload::InvocationPrepared(input(1, &[])))),
            Err(ApplyError::DuplicateInvocation(id(0x9001)))
        );
    }

    #[test]
    fn a_refused_duplicate_cannot_reattribute_an_existing_note() {
        let mut journal = Journal::default();
        let invocation_id = Some(id(1));
        journal.push(Payload::OperationRequested(OperationRecord::requested(
            op_id(1),
            ses(),
            None,
            invocation_id,
            obj("request"),
        )));
        journal.push(Payload::OperationCompleted(settled(1, "done")));
        let mut note = Note {
            id: id(2),
            text_ref: obj("text"),
            source_refs: vec![],
            metadata: None,
            defined_by: defined_by(),
        };
        journal.push(Payload::NoteRecorded(note.clone()));
        let mut state = journal.replay();
        let mut duplicate = envelope(journal.next_seq(), EventKind::NoteRecorded, ());
        duplicate.actor = ActorRef::Model { invocation_id };
        duplicate.attribution = Some(crate::event::Attribution {
            invocation_id,
            operation_id: Some(op_id(1)),
            ..Default::default()
        });
        note.defined_by = duplicate.event_ref();
        let event = duplicate.map_data(|()| Payload::NoteRecorded(note.clone()));
        assert_eq!(
            apply_event(&mut state, &event),
            Err(ApplyError::DuplicateNote(note.id))
        );
        assert_eq!(state, journal.replay());
    }

    #[test]
    fn operations_are_anchored_and_settle_once() {
        let mut journal = Journal::default();
        journal.push(requested(1, Some(1)));
        journal.push(requested(2, Some(1)));
        journal.push(requested(3, None));
        let state = journal.replay();
        let owed: Vec<_> = state
            .operations
            .outstanding_anchored_to(attempt(1))
            .map(|r| r.id)
            .collect();
        assert_eq!(owed, [op_id(1), op_id(2)]);
        assert_eq!(
            state
                .operations
                .outstanding_with_anchor(OperationAnchor::Session)
                .count(),
            1
        );

        // Moving an anchor up lets the starting attempt close without it.
        journal.push(Payload::OperationTransferred(OperationDisposition {
            operation_id: op_id(2),
            disposition: OperationDispositionKind::Transferred,
            new_owner: Some(OperationOwner::Attempt(attempt(0))),
        }));
        journal.push(Payload::OperationCompleted(settled(1, "done")));
        let state = journal.replay();
        assert_eq!(
            state.operations.outstanding_anchored_to(attempt(1)).count(),
            0
        );
        let moved = state.operations.get(op_id(2)).unwrap();
        assert_eq!(moved.anchor, OperationAnchor::Attempt(attempt(0)));
        assert_eq!(moved.origin_attempt_id, Some(attempt(1)));
        let done = state.operations.get(op_id(1)).unwrap();
        assert_eq!(done.state, OperationState::Completed);
        assert_eq!(done.result_ref, Some(obj("done")));

        // A cancellation request is not proof of cancellation; a late result
        // is still recorded against the operation.
        journal.push(Payload::OperationCancellationRequested(
            OperationCancellationRequested {
                operation_id: op_id(3),
            },
        ));
        let state = journal.replay();
        assert_eq!(
            state.operations.get(op_id(3)).unwrap().state,
            OperationState::CancellationRequested
        );
        journal.push(Payload::OperationFailed(settled(3, "error")));
        // A request that arrives after the result changes nothing.
        journal.push(Payload::OperationCancellationRequested(
            OperationCancellationRequested {
                operation_id: op_id(1),
            },
        ));
        let state = journal.replay();
        assert_eq!(
            state.operations.get(op_id(3)).unwrap().state,
            OperationState::Failed
        );
        assert_eq!(
            state.operations.get(op_id(1)).unwrap().state,
            OperationState::Completed
        );
        assert_eq!(state.operations.outstanding().count(), 1);

        let mut state = state;
        let next = journal.next_seq();
        assert_eq!(
            state.apply(&typed(
                next,
                Payload::OperationCompleted(settled(1, "again"))
            )),
            Err(ApplyError::OperationAlreadySettled(op_id(1)))
        );
        assert_eq!(
            state.apply(&typed(next, Payload::OperationCompleted(settled(9, "x")))),
            Err(ApplyError::UnknownOperation(op_id(9)))
        );
        assert_eq!(
            state.apply(&typed(next, requested(1, None))),
            Err(ApplyError::DuplicateOperation(op_id(1)))
        );
    }

    proptest! {
        #[test]
        fn child_reservations_and_replay_count_only_distinct_successful_starts(ids in proptest::collection::vec(2u128..18, 0..32)) {
            let mut events = vec![typed(1, Payload::SessionCreated(SessionCreated{}))];
            let mut state = SessionState::replay(&events).unwrap();
            let mut seen = HashSet::new();
            for value in ids {
                let child: SessionId = id(value);
                let event = typed(u64::try_from(events.len() + 1).unwrap(), Payload::SessionChildStarted(SessionChildStarted {child_session_id: child, attempt_id: None}));
                if seen.insert(child) {
                    state.apply(&event).unwrap();
                    events.push(event);
                } else {
                    let before = state.clone();
                    prop_assert_eq!(state.apply(&event), Err(ApplyError::InvalidChildLink));
                    prop_assert_eq!(&state, &before);
                }
            }
            prop_assert_eq!(state.session.children.len(),seen.len());
            prop_assert_eq!(SessionState::replay(&events).unwrap(),state);
        }
    }

    #[test]
    fn child_links_preserve_origin_and_refuse_invalid_or_repeated_parentage_atomically() {
        let created = typed(1, Payload::SessionCreated(SessionCreated {}));
        let mut child = SessionState::replay([&created]).unwrap();
        let parent: SessionId = id(99);
        let cause = EventRef {
            session_id: parent,
            event_id: id(7),
        };
        let link = SessionChildOf {
            parent_session_id: parent,
            cause,
            parent_attempt_id: Some(id(5)),
        };
        for wrong in [
            typed(
                2,
                Payload::SessionChildOf(SessionChildOf {
                    parent_session_id: ses(),
                    ..link
                }),
            ),
            typed(
                2,
                Payload::SessionChildOf(SessionChildOf {
                    cause: defined_by(),
                    ..link
                }),
            ),
            typed(3, Payload::SessionChildOf(link)),
        ] {
            let before = child.clone();
            assert_eq!(child.apply(&wrong), Err(ApplyError::InvalidChildLink));
            assert_eq!(child, before);
        }
        child
            .apply(&typed(2, Payload::SessionChildOf(link)))
            .unwrap();
        assert_eq!(child.session.parent, Some(link));
        assert_eq!(
            child.apply(&typed(3, Payload::SessionChildOf(link))),
            Err(ApplyError::InvalidChildLink)
        );
        let start = SessionChildStarted {
            child_session_id: id(101),
            attempt_id: None,
        };
        child
            .apply(&typed(3, Payload::SessionChildStarted(start)))
            .unwrap();
        assert_eq!(
            child.apply(&typed(4, Payload::SessionChildStarted(start))),
            Err(ApplyError::InvalidChildLink)
        );
        assert_eq!(child.session.children.len(), 1);
    }

    #[test]
    fn session_events_derive_project_title_and_status() {
        let mut journal = Journal::default();
        let created = journal.push(Payload::SessionCreated(SessionCreated {}));
        let state = journal.replay();
        assert_eq!(state.session.created_by, Some(created));
        assert_eq!(state.session.status, Some(SessionStatus::Active));
        assert_eq!(state.session.project_id(), None);

        journal.push(assigned("/work/verona", Some("/work/verona")));
        // A later assignment corrects the earlier one.
        let corrected = journal.push(assigned(
            "github.com/plx/verona",
            Some("/work/verona/crates"),
        ));
        journal.push(Payload::SessionRenamed(SessionRenamed {
            title: "First".to_owned(),
        }));
        journal.push(Payload::SessionRenamed(SessionRenamed {
            title: "Fix the build".to_owned(),
        }));
        journal.push(Payload::SessionContinuedFrom(continued_from()));
        journal.push(Payload::SessionResumed(SessionResumed {}));
        let state = journal.replay();
        assert_eq!(
            state.session.project_id(),
            Some(&"github.com/plx/verona".into())
        );
        assert_eq!(
            state.session.working_directory().unwrap().as_path(),
            Path::new("/work/verona/crates")
        );
        assert_eq!(
            state.session.project.as_ref().unwrap().assigned_by,
            corrected
        );
        assert_eq!(state.session.title.as_deref(), Some("Fix the build"));
        assert_eq!(state.session.continued_from, Some(continued_from()));
        assert_eq!(state.session.status, Some(SessionStatus::Active));
        assert!(!state.session.is_sealed());

        // A recorded text that is not an absolute path changes nothing else.
        let mut other = Journal(journal.0.clone());
        other.push(assigned("github.com/plx/verona", Some("crates")));
        let other = other.replay().session;
        assert_eq!(other.working_directory(), None);
        let recorded = other.recorded_working_directory().unwrap();
        assert_eq!(recorded.as_str(), "crates");
        assert_eq!(other.title, state.session.title);

        let mut state = state;
        let next = journal.next_seq();
        assert_eq!(
            state.apply(&typed(next, Payload::SessionCreated(SessionCreated {}))),
            Err(ApplyError::CreatedNotFirst)
        );
        assert_eq!(
            state.apply(&typed(
                next,
                Payload::SessionContinuedFrom(continued_from())
            )),
            Err(ApplyError::AlreadyContinued(id(8)))
        );

        let sealed = journal.push(Payload::SessionSealed(SessionSealed {
            reason: SealReason::HandedOff,
            continued_as: Some(id(9)),
        }));
        let mut state = journal.replay();
        assert_eq!(state.session.status, Some(SessionStatus::Sealed));
        let seal = state.session.sealed.as_ref().unwrap();
        assert_eq!(seal.sealed_by, sealed);
        assert_eq!(seal.sealed.continued_as, Some(id(9)));
        assert_eq!(
            state.last_recorded_at,
            Some(Timestamp::from_millis(
                1_765_400_000_000 + i64::try_from(journal.next_seq() - 1).unwrap()
            ))
        );

        // No event follows the seal, typed or raw.
        let before = state.clone();
        let next = journal.next_seq();
        assert_eq!(
            state.apply(&typed(next, Payload::SessionResumed(SessionResumed {}))),
            Err(ApplyError::SessionSealed(sealed))
        );
        assert_eq!(
            state.apply(&raw(next)),
            Err(ApplyError::SessionSealed(sealed))
        );
        assert_eq!(state, before);
    }

    #[test]
    fn session_created_must_come_first() {
        let mut journal = Journal::default();
        journal.push_raw();
        let mut state = journal.replay();
        assert_eq!(
            state.apply(&typed(2, Payload::SessionCreated(SessionCreated {}))),
            Err(ApplyError::CreatedNotFirst)
        );
    }

    #[test]
    fn operation_events_follow_the_spec_table() {
        let state_of =
            |journal: &Journal, n: u128| journal.replay().operations.get(op_id(n)).unwrap().state;
        let mut journal = Journal::default();
        for n in 1..=5 {
            journal.push(requested(n, Some(1)));
        }

        // requested -> running -> completed.
        journal.push(started(1));
        assert_eq!(state_of(&journal, 1), OperationState::Running);
        journal.push(Payload::OperationCompleted(settled(1, "ok")));
        assert_eq!(state_of(&journal, 1), OperationState::Completed);

        // running -> cancellation requested -> cancelled, with a result.
        journal.push(started(2));
        journal.push(cancel_op(2));
        assert_eq!(state_of(&journal, 2), OperationState::CancellationRequested);
        // A late start does not hide the pending request.
        journal.push(started(2));
        assert_eq!(state_of(&journal, 2), OperationState::CancellationRequested);
        journal.push(Payload::OperationCancelled(settled(2, "partial output")));
        let state = journal.replay();
        let cancelled = state.operations.get(op_id(2)).unwrap();
        assert_eq!(cancelled.state, OperationState::Cancelled);
        assert_eq!(cancelled.result_ref, Some(obj("partial output")));

        // A result after a cancellation request settles as the result says.
        journal.push(cancel_op(3));
        journal.push(Payload::OperationCompleted(settled(3, "finished anyway")));
        assert_eq!(state_of(&journal, 3), OperationState::Completed);

        // unknown stays outstanding, ignores cancellation requests and
        // starts, and is settled only by reconciliation.
        journal.push(started(4));
        journal.push(outcome_unknown(4));
        assert_eq!(state_of(&journal, 4), OperationState::Unknown);
        journal.push(cancel_op(4));
        journal.push(started(4));
        let state = journal.replay();
        assert_eq!(
            state.operations.get(op_id(4)).unwrap().state,
            OperationState::Unknown
        );
        let owed: Vec<_> = state
            .operations
            .outstanding_anchored_to(attempt(1))
            .map(|r| r.id)
            .collect();
        assert_eq!(owed, [op_id(4), op_id(5)]);
        journal.push(Payload::OperationFailed(settled(4, "reconciled")));
        assert_eq!(state_of(&journal, 4), OperationState::Failed);

        // A requested operation can go straight to unknown.
        journal.push(outcome_unknown(5));
        assert_eq!(state_of(&journal, 5), OperationState::Unknown);

        // A settled state is final.
        let mut state = journal.replay();
        let before = state.clone();
        let next = journal.next_seq();
        for refused in [
            started(1),
            outcome_unknown(1),
            Payload::OperationCancelled(settled(1, "x")),
            Payload::OperationFailed(settled(2, "x")),
            Payload::OperationCompleted(settled(3, "x")),
        ] {
            let operation = match &refused {
                Payload::OperationStarted(e) => e.operation_id,
                Payload::OperationOutcomeUnknown(e) => e.operation_id,
                Payload::OperationCancelled(e)
                | Payload::OperationFailed(e)
                | Payload::OperationCompleted(e) => e.operation_id,
                _ => panic!("the cases have no other event"),
            };
            assert_eq!(
                state.apply(&typed(next, refused)),
                Err(ApplyError::OperationAlreadySettled(operation))
            );
        }
        for missing in [
            started(9),
            outcome_unknown(9),
            Payload::OperationCancelled(settled(9, "x")),
        ] {
            assert_eq!(
                state.apply(&typed(next, missing)),
                Err(ApplyError::UnknownOperation(op_id(9)))
            );
        }
        // A cancellation request for a settled operation changes nothing.
        state.apply(&typed(next, cancel_op(1))).unwrap();
        assert_eq!(
            state.operations.get(op_id(1)).unwrap().state,
            OperationState::Completed
        );
        assert_eq!(state.operations, before.operations);
    }

    #[test]
    fn a_targeted_cancellation_request_is_kept_with_its_target() {
        let mut journal = Journal::default();
        let targeted = journal.push(Payload::CancellationRequested(CancellationRequested {
            target: Some(CancellationTarget::Attempt {
                attempt_id: attempt(1),
            }),
            reason_ref: Some(obj("stop")),
        }));
        let state = journal.replay();
        assert_eq!(state.controls.cancellation, Some(targeted));
        assert_eq!(
            state.controls.cancellation_target,
            Some(CancellationTarget::Attempt {
                attempt_id: attempt(1)
            })
        );
        assert_eq!(state.controls.revision, Some(targeted));

        let whole = journal.push(Payload::CancellationRequested(
            CancellationRequested::default(),
        ));
        let state = journal.replay();
        assert_eq!(state.controls.cancellation, Some(whole));
        assert_eq!(state.controls.cancellation_target, None);
    }

    #[test]
    fn an_older_empty_cancellation_payload_still_reads() {
        let mut value = serde_json::to_value(typed(
            1,
            Payload::CancellationRequested(CancellationRequested::default()),
        ))
        .unwrap();
        value["data"] = json!({});
        let event: AnyEvent = serde_json::from_value(value).unwrap();
        let JournalEvent::Known(event) = &event else {
            panic!("expected a typed event");
        };
        assert_eq!(
            event.data,
            Payload::CancellationRequested(CancellationRequested::default())
        );
    }

    #[test]
    fn epoch_started_sets_the_epoch() {
        let mut journal = Journal::default();
        journal.push(epoch(1));
        assert_eq!(journal.replay().epoch_id, Some(id(0xC001)));
    }

    #[test]
    fn envelope_checks_refuse_and_change_nothing() {
        let mut journal = Journal::default();
        journal.push(config(ConfigLayer::Default, "defaults"));
        journal.push(received(1));
        let mut state = journal.replay();
        let before = state.clone();

        let mut other = envelope(
            3,
            EventKind::ConfigApplied,
            config(ConfigLayer::Global, "x"),
        );
        other.session_id = id(99);
        assert_eq!(
            state.apply(&JournalEvent::Known(other)),
            Err(ApplyError::WrongSession {
                expected: ses(),
                found: id(99),
            })
        );
        assert_eq!(
            state.apply(&typed(2, config(ConfigLayer::Global, "x"))),
            Err(ApplyError::OutOfOrder {
                applied_through: Seq::new(2),
                seq: Seq::new(2),
            })
        );
        assert!(matches!(
            state.apply(&raw(1)),
            Err(ApplyError::OutOfOrder { .. })
        ));
        let mismatched = envelope(3, EventKind::MessageSent, config(ConfigLayer::Global, "x"));
        assert_eq!(
            state.apply(&JournalEvent::Known(mismatched)),
            Err(ApplyError::KindMismatch {
                kind: EventKind::MessageSent,
                payload: EventKind::ConfigApplied,
            })
        );
        assert_eq!(state, before);
    }

    #[test]
    fn replay_reports_the_refused_event() {
        let mut journal = Journal::default();
        journal.push(received(1));
        journal.push(received(1));
        let error = SessionState::replay(&journal.0).unwrap_err();
        assert_eq!(error.seq, Seq::new(2));
        assert_eq!(error.event, journal.0[1].event_ref());
        assert_eq!(error.source, ApplyError::DuplicateMessage(id(0x7001)));
    }

    #[test]
    fn replaying_a_journal_twice_gives_equal_states() {
        let mut journal = Journal::default();
        journal.push(config(ConfigLayer::Default, "defaults"));
        journal.push(Payload::PolicySelected(policies()));
        journal.push(epoch(1));
        journal.push(received(1));
        journal.push_raw();
        journal.push(Payload::InvocationPrepared(input(1, &[1])));
        journal.push(requested(1, Some(1)));
        journal.push(Payload::GrantGiven(grant(1, GrantScope::Session)));
        journal.push(handled(1));
        let first = journal.replay();
        let second = journal.replay();
        assert_eq!(first, second);

        // Through journal text as well.
        let text: Vec<String> = journal
            .0
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect();
        let read: Vec<AnyEvent> = text
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(SessionState::replay(&read).unwrap(), first);
    }

    /// One generated journal step: a typed payload, or a raw event when
    /// `None`. Ids come from small pools so that steps refer to each other.
    #[expect(clippy::too_many_lines, reason = "one arm per kind of step")]
    fn step() -> impl Strategy<Value = Option<Payload>> {
        let n = || 1_u128..5;
        let layers = [
            ConfigLayer::Default,
            ConfigLayer::Global,
            ConfigLayer::Project,
            ConfigLayer::Invocation,
            ConfigLayer::UserAction,
            ConfigLayer::Predecessor,
        ];
        prop_oneof![
            Just(None),
            (proptest::sample::select(layers.to_vec()), n())
                .prop_map(|(layer, v)| Some(config(layer, &v.to_string()))),
            Just(Some(Payload::PolicySelected(policies()))),
            Just(Some(Payload::CancellationRequested(
                CancellationRequested::default()
            ))),
            (0_u8..4, 0_u64..50).prop_map(|(which, amount)| {
                Some(Payload::ControlChanged(match which {
                    0 => ControlChange::CancellationCleared,
                    1 => ControlChange::BudgetSpent {
                        budget: "tokens".to_owned(),
                        amount,
                    },
                    2 => ControlChange::BudgetLimit {
                        budget: "tokens".to_owned(),
                        limit: Some(amount),
                    },
                    _ => ControlChange::ApprovalMode {
                        decision: DecisionKind::Disposition,
                        mode: ApprovalMode::AcceptAll,
                    },
                }))
            }),
            (n(), proptest::option::of(n())).prop_map(|(g, a)| {
                let scope = a.map_or(GrantScope::Session, |a| GrantScope::Attempt {
                    attempt_id: attempt(a),
                });
                Some(Payload::GrantGiven(grant(g, scope)))
            }),
            n().prop_map(|g| Some(revoke(g))),
            n().prop_map(|m| Some(received(m))),
            n().prop_map(|m| Some(sent(m))),
            n().prop_map(|m| Some(handled(m))),
            n().prop_map(|e| Some(epoch(e))),
            (n(), proptest::collection::vec(n(), 0..3))
                .prop_map(|(i, ms)| Some(Payload::InvocationPrepared(input(i, &ms)))),
            (n(), 0_u8..6).prop_map(|(i, which)| {
                let progress = match which {
                    0 => InvocationProgress::DispatchIntended,
                    1 => InvocationProgress::DispatchAttempted { attempt_ref: None },
                    2 => InvocationProgress::Acknowledged,
                    3 => InvocationProgress::OutputReceived {
                        output_ref: obj("out"),
                    },
                    4 => InvocationProgress::Failed {
                        error_ref: obj("err"),
                    },
                    _ => InvocationProgress::OutcomeUnknown,
                };
                Some(progressed(i, progress))
            }),
            (n(), proptest::option::of(n())).prop_map(|(o, a)| Some(requested(o, a))),
            n().prop_map(|o| Some(Payload::OperationCompleted(settled(o, "ok")))),
            n().prop_map(|o| Some(Payload::OperationFailed(settled(o, "err")))),
            n().prop_map(|o| {
                Some(Payload::OperationCancellationRequested(
                    OperationCancellationRequested {
                        operation_id: op_id(o),
                    },
                ))
            }),
            n().prop_map(|o| Some(started(o))),
            n().prop_map(|o| Some(Payload::OperationCancelled(settled(o, "partial")))),
            n().prop_map(|o| Some(outcome_unknown(o))),
            (proptest::option::of(n()), any::<bool>()).prop_map(|(target, attempt_target)| {
                let target = target.map(|t| {
                    if attempt_target {
                        CancellationTarget::Attempt {
                            attempt_id: attempt(t),
                        }
                    } else {
                        CancellationTarget::Invocation {
                            invocation_id: id(0x9000 + t),
                        }
                    }
                });
                Some(Payload::CancellationRequested(CancellationRequested {
                    target,
                    reason_ref: None,
                }))
            }),
            Just(Some(Payload::SessionCreated(SessionCreated {}))),
            Just(Some(Payload::SessionResumed(SessionResumed {}))),
            n().prop_map(|p| Some(assigned(&p.to_string(), Some("/work")))),
            n().prop_map(|t| Some(Payload::SessionRenamed(SessionRenamed {
                title: t.to_string(),
            }))),
            Just(Some(Payload::SessionContinuedFrom(continued_from()))),
            (n(), n()).prop_map(|(o, a)| {
                Some(Payload::OperationTransferred(OperationDisposition {
                    operation_id: op_id(o),
                    disposition: OperationDispositionKind::Transferred,
                    new_owner: Some(OperationOwner::Attempt(attempt(a))),
                }))
            }),
        ]
    }

    proptest! {
        /// Applying events one at a time equals applying them in a batch,
        /// from any split point and through journal text, and every refused
        /// event leaves the state unchanged.
        #[test]
        fn one_at_a_time_equals_batch(
            steps in proptest::collection::vec(step(), 0..80),
            split in any::<proptest::sample::Index>(),
        ) {
            let mut state = SessionState::default();
            let mut journal = Vec::new();
            for (seq, step) in (1..).zip(steps) {
                let event = step.map_or_else(|| raw(seq), |payload| typed(seq, payload));
                let before = state.clone();
                if state.apply(&event).is_ok() {
                    journal.push(event);
                } else {
                    prop_assert_eq!(&state, &before);
                }
            }

            let batch = SessionState::replay(&journal).unwrap();
            prop_assert_eq!(&batch, &state);
            prop_assert_eq!(&SessionState::replay(&journal).unwrap(), &batch);

            let at = split.index(journal.len() + 1);
            let mut resumed = SessionState::replay(&journal[..at]).unwrap();
            resumed.apply_all(&journal[at..]).unwrap();
            prop_assert_eq!(&resumed, &batch);

            let read: Vec<AnyEvent> = journal
                .iter()
                .map(|e| serde_json::from_str(&serde_json::to_string(e).unwrap()).unwrap())
                .collect();
            prop_assert_eq!(&read, &journal);
            prop_assert_eq!(&SessionState::replay(&read).unwrap(), &batch);
        }
    }
}
