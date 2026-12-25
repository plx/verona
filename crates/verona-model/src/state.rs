//! Session state: the projections the reducer derives from the journal
//! (spec 3.1, 12). Owned by #95.
//!
//! [`SessionState`] is everything a session knows, and all of it comes from
//! applying the journal's events in order to [`SessionState::default`]
//! (spec 3.1). There is no second source. [`crate::apply`] holds the reducer
//! and the payload enum it reads.
//!
//! The projections here live outside the rollbackable context (spec 12): a
//! rewind, fold, or new epoch never restores an old permission mode, brings
//! back an ended grant, or forgets a message or an operation (invariant 16).
//!
//! # Extension points
//!
//! This module covers the session-level families: configuration, controls,
//! grants, operations, messages, invocations, and policies. The entry tree
//! and the scope lifecycle belong to the transitions work. Their fields are
//! here so that the shape matches spec 12:
//!
//! - [`SessionState::head_revision_id`] is set by context transitions.
//! - [`SessionState::scopes`] and [`SessionState::attempts`] are filled by
//!   scope lifecycle events.
//! - [`GrantIndex::ending_with`] and [`OperationProjection::outstanding_anchored_to`]
//!   answer what an attempt's closure must settle (spec 12.1, 12.2,
//!   invariant 18).
//!
//! [`SessionInfo`], the session's own project, title, and status derived
//! from the `session.*` events (spec 3.8), comes from #368.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use verona_types::AbsolutePath;

use crate::control::{ConfigApplied, ConfigLayer, CurrentControlState, Grant, GrantEnded};
use crate::id::{
    AttemptId, EpochId, GrantId, InvocationId, MessageId, NoteId, ObjectRef, OperationId,
    RevisionId, ScopeId, Seq, SessionId,
};
use crate::invocation::InvocationRecord;
use crate::message::{MessageHandled, MessageReceived, MessageSent};
use crate::operation::{
    OperationAdopted, OperationAnchor, OperationRecord, OperationState, OperationTransfer,
};
use crate::policy::PolicySet;
use crate::pressure::PressureMeasured;
use crate::refs::{EventRef, Timestamp};
use crate::scope::{Scope, ScopeAttempt};
use crate::session::{
    RecordedWorkingDirectory, SessionChildOf, SessionChildStarted, SessionContinuedFrom,
    SessionProjectAssigned, SessionSealed,
};
use crate::transition::ContextState;
use crate::unwind::SignalIndex;

/// A materialized session (spec 12).
///
/// Every field is a projection of the same journal, so keeping them outside
/// the context sequence does not create another persistence authority. Build
/// one with [`SessionState::replay`], or start from
/// [`SessionState::default`] and apply events with [`SessionState::apply`].
///
/// Beside the fields spec 12 lists, the state keeps the session it belongs
/// to, so that an event from another journal is refused, and the
/// invocations, which the messages projection reads to know where a message
/// was presented (spec 12.3).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionState {
    /// The session whose journal this state was built from. Set by the first
    /// event applied.
    pub session_id: Option<SessionId>,
    /// The selected context revision. Set by context transitions, which the
    /// transitions work owns.
    pub head_revision_id: Option<RevisionId>,
    /// The current epoch. Set by `epoch.started` (spec 4.3).
    pub epoch_id: Option<EpochId>,
    /// The sequence number of the last event applied, including raw events
    /// that were skipped.
    pub applied_through_seq: Option<Seq>,
    /// When the last event applied was recorded, including raw events: the
    /// session's last use (spec 3.8).
    pub last_recorded_at: Option<Timestamp>,

    /// The session's project, title, status, and links, from its
    /// `session.*` events (spec 3.8).
    pub session: SessionInfo,

    /// The configuration layers applied so far (spec 3.1).
    pub config: EffectiveConfig,
    /// Most recent observation per source. The epoch, not this map, fixes
    /// which definitions are available to a model invocation.
    pub snapshots: BTreeMap<String, ObjectRef>,
    /// Checkpoint definitions and file observations outside rollbackable context.
    pub workspace: crate::workspace::WorkspaceHistory,
    /// Live controls: approval modes, cancellation, budgets (spec 12.1).
    pub controls: CurrentControlState,
    /// Grants in force, and grants that have ended (spec 12.1).
    pub grants: GrantIndex,
    /// Received messages and what has happened to each (spec 12.3).
    pub inbox: InboxProjection,
    /// Messages this session sent (spec 14.2).
    pub outbox: Outbox,
    /// Tool, script, and background operations (spec 12.2).
    pub operations: OperationProjection,
    /// Model invocations and what is known of their dispatch (spec 13).
    pub invocations: InvocationIndex,
    /// The latest context pressure measurement (spec 10.1, 12), if any.
    pub pressure: Option<PressureMeasured>,
    /// The journal event that recorded the latest pressure measurement.
    pub pressure_event: Option<EventRef>,

    /// Scopes, by id. Filled by scope lifecycle events.
    pub scopes: ScopeIndex,
    /// Attempts, by id. Filled by scope lifecycle events.
    pub attempts: AttemptIndex,
    /// The entry tree, the live path, committed revisions, closures,
    /// outcomes, and proposals (spec 4, 5, 7). Filled by epochs, proposals,
    /// and context transitions (#97).
    pub context: ContextState,
    /// Journaled notes by identity, including facts selected by trace projections.
    pub notes: BTreeMap<NoteId, crate::outcome::Note>,
    /// Session-local learned rules and their recorded promotions (spec 11.3).
    pub learned: crate::learned::Rules,
    /// The policies the session selected (spec 17), once one is selected.
    pub policies: Option<PolicySet>,
    /// Signals raised, their resolutions, and the unwinds that carried them
    /// out (spec 8.3). Filled by `signal.*` events and unwinds (#102).
    pub signals: SignalIndex,
}

impl SessionState {
    pub(crate) fn record_pressure(&mut self, pressure: PressureMeasured, at: EventRef) {
        self.pressure = Some(pressure);
        self.pressure_event = Some(at);
    }
}

/// What the `session.*` events say about the session itself (spec 3.8).
///
/// The per-project catalog (spec 3.7) is built from the same events.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionInfo {
    /// The `session.created` event, once applied. It is the journal's first
    /// event.
    pub created_by: Option<EventRef>,
    /// The parent creation link, when this is a child session.
    pub parent: Option<SessionChildOf>,
    /// Each reserved child and the event that authorized its creation.
    pub children: BTreeMap<SessionId, (SessionChildStarted, EventRef)>,
    /// The latest project assignment. A later `session.project_assigned`
    /// corrects an earlier one, so only the latest is kept.
    pub project: Option<ProjectAssignment>,
    /// The latest title, from `session.renamed`.
    pub title: Option<String>,
    /// Whether the session is active or sealed, or `None` before
    /// `session.created` or `session.resumed`.
    pub status: Option<SessionStatus>,
    /// The predecessor this session continues, from
    /// `session.continued_from` (spec 10.4).
    pub continued_from: Option<SessionContinuedFrom>,
    /// The seal, once `session.sealed` is applied. No event follows it.
    pub sealed: Option<SealedSession>,
}

impl SessionInfo {
    /// The session's project key, from the latest assignment.
    #[must_use]
    pub fn project_id(&self) -> Option<&str> {
        self.project
            .as_ref()
            .map(|p| p.assigned.project_id.as_str())
    }

    /// The directory the session works in, from the latest assignment. It is
    /// `None` also if the recorded text is not an absolute path on this
    /// system.
    #[must_use]
    pub fn working_directory(&self) -> Option<AbsolutePath> {
        self.recorded_working_directory()
            .and_then(RecordedWorkingDirectory::path)
    }

    /// The working directory as the latest assignment recorded it.
    #[must_use]
    pub fn recorded_working_directory(&self) -> Option<&RecordedWorkingDirectory> {
        self.project
            .as_ref()
            .and_then(|p| p.assigned.working_directory.as_ref())
    }

    /// Whether the session has been sealed.
    #[must_use]
    pub const fn is_sealed(&self) -> bool {
        self.sealed.is_some()
    }
}

/// A session's derived status (spec 3.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionStatus {
    /// From `session.created` or `session.resumed`.
    Active,
    /// From `session.sealed`.
    Sealed,
}

impl SessionStatus {
    /// Every status, for parsing.
    const ALL: [Self; 2] = [Self::Active, Self::Sealed];

    /// The status as a word: `active` or `sealed`. Stores and clients write
    /// it in this form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Sealed => "sealed",
        }
    }
}

impl fmt::Display for SessionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The error from parsing a word that is not a [`SessionStatus`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown session status {0:?}")]
pub struct UnknownSessionStatus(String);

impl UnknownSessionStatus {
    /// The word as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for SessionStatus {
    type Err = UnknownSessionStatus;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|status| status.as_str() == s)
            .ok_or_else(|| UnknownSessionStatus(s.to_owned()))
    }
}

/// A project assignment, with the event that recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectAssignment {
    /// The assignment.
    pub assigned: SessionProjectAssigned,
    /// The `session.project_assigned` event.
    pub assigned_by: EventRef,
}

/// A seal, with the event that recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedSession {
    /// Why the session was sealed, and its successor if it has one.
    pub sealed: SessionSealed,
    /// The `session.sealed` event.
    pub sealed_by: EventRef,
}

/// The configuration applied to a session, in journal order (spec 3.1).
///
/// Each `config.applied` event names a layer and an immutable object holding
/// that layer's resolved values. The effective configuration is those values
/// merged in the order the events were applied, a later layer overriding an
/// earlier one. Merging needs the objects' contents, which this crate does
/// not read (it does no I/O), so the state keeps the ordered references and
/// the configuration crate performs the merge.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EffectiveConfig {
    applied: Vec<AppliedConfig>,
}

/// One applied configuration layer, with the event that applied it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedConfig {
    /// The layer and its resolved values.
    pub config: ConfigApplied,
    /// The `config.applied` event.
    pub applied_by: EventRef,
}

impl EffectiveConfig {
    /// Every applied layer, oldest first: the order to merge them in.
    pub fn applied(&self) -> impl ExactSizeIterator<Item = &AppliedConfig> {
        self.applied.iter()
    }

    /// The most recent application of `layer`, if there is one.
    #[must_use]
    pub fn latest(&self, layer: ConfigLayer) -> Option<&AppliedConfig> {
        self.applied.iter().rev().find(|a| a.config.layer == layer)
    }

    /// Whether no configuration has been applied.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.applied.is_empty()
    }

    pub(crate) fn push(&mut self, config: ConfigApplied, applied_by: EventRef) {
        self.applied.push(AppliedConfig { config, applied_by });
    }
}

/// Grants in force and grants that have ended (spec 12.1).
///
/// A grant is scoped to the session or to one attempt. A grant scoped to an
/// attempt ends when that attempt closes, including by unwind (spec 8.3);
/// [`GrantIndex::ending_with`] lists those grants for the closure to record.
/// A rewind inside the attempt neither restores nor removes a grant.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GrantIndex {
    active: BTreeMap<GrantId, Grant>,
    ended: BTreeMap<GrantId, EndedGrant>,
}

/// A grant that is no longer in force, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndedGrant {
    /// The grant as it was given.
    pub grant: Grant,
    /// Why it ended.
    pub ended: GrantEnded,
    /// The event that ended it.
    pub ended_by: EventRef,
}

impl GrantIndex {
    /// The grants in force, by id.
    pub fn active(&self) -> impl Iterator<Item = &Grant> {
        self.active.values()
    }

    /// The grant with this id, if it is in force.
    #[must_use]
    pub fn get(&self, id: GrantId) -> Option<&Grant> {
        self.active.get(&id)
    }

    /// The grant with this id, if it has ended.
    #[must_use]
    pub fn ended(&self, id: GrantId) -> Option<&EndedGrant> {
        self.ended.get(&id)
    }

    /// Whether a grant with this id was ever given.
    #[must_use]
    pub fn contains(&self, id: GrantId) -> bool {
        self.active.contains_key(&id) || self.ended.contains_key(&id)
    }

    /// The grants in force that end when `attempt` closes (spec 12.1, 8.3).
    pub fn ending_with(&self, attempt: AttemptId) -> impl Iterator<Item = &Grant> {
        self.active.values().filter(move |g| g.ends_with(attempt))
    }

    pub(crate) fn give(&mut self, grant: Grant) {
        self.active.insert(grant.id, grant);
    }

    /// Ends a grant in force. Returns `false`, and changes nothing, if the
    /// grant is not in force.
    pub(crate) fn end(&mut self, ended: GrantEnded, ended_by: EventRef) -> bool {
        match self.active.remove(&ended.grant_id) {
            Some(grant) => {
                self.ended.insert(
                    grant.id,
                    EndedGrant {
                        grant,
                        ended,
                        ended_by,
                    },
                );
                true
            }
            None => false,
        }
    }
}

/// Received messages, each with its three separate facts (spec 12.3,
/// invariant 17): receipt, presentation, and handling.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InboxProjection {
    messages: BTreeMap<MessageId, InboxMessage>,
}

/// One received message and what has happened to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxMessage {
    /// Fact 1: the message was durably received.
    pub received: MessageReceived,
    /// The `message.received` event.
    pub received_by: EventRef,
    /// Journal sequence of receipt, for stable delivery order after replay.
    pub received_seq: Seq,
    /// Fact 2: the invocations whose frozen input included the message, in
    /// the order they were prepared. Read from each invocation's
    /// `included_source_refs` (spec 12.3: the invocation record identifies
    /// exactly what was included).
    pub presented_in: Vec<InvocationId>,
    /// Fact 3: the message was answered, incorporated, superseded, or
    /// dismissed. Until this is set, the message is carried across every
    /// fold, rewind, unwind, and new epoch (spec 4.6, 12.1).
    pub handled: Option<HandledMessage>,
}

/// A recorded message disposition, with the event that recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandledMessage {
    /// The disposition and the proposal that decided it.
    pub handled: MessageHandled,
    /// The `message.disposition_recorded` event.
    pub handled_by: EventRef,
}

impl InboxMessage {
    /// Whether the message still awaits a disposition.
    #[must_use]
    pub const fn is_pending(&self) -> bool {
        self.handled.is_none()
    }
}

impl InboxProjection {
    /// Every received message, by id.
    pub fn messages(&self) -> impl Iterator<Item = &InboxMessage> {
        self.messages.values()
    }

    /// The received message with this id.
    #[must_use]
    pub fn get(&self, id: MessageId) -> Option<&InboxMessage> {
        self.messages.get(&id)
    }

    /// The messages with no recorded disposition. These are carried across
    /// every context change until one is recorded (spec 12.1).
    pub fn pending(&self) -> impl Iterator<Item = &InboxMessage> {
        self.messages.values().filter(|m| m.is_pending())
    }

    pub(crate) fn receive(
        &mut self,
        received: MessageReceived,
        received_by: EventRef,
        received_seq: Seq,
    ) {
        self.messages.insert(
            received.message_id,
            InboxMessage {
                received,
                received_by,
                received_seq,
                presented_in: Vec::new(),
                handled: None,
            },
        );
    }

    pub(crate) fn get_mut(&mut self, id: MessageId) -> Option<&mut InboxMessage> {
        self.messages.get_mut(&id)
    }
}

/// Messages this session sent to other sessions or clients (spec 14.2).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outbox {
    messages: BTreeMap<MessageId, SentMessage>,
}

/// A sent message, with the event that recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentMessage {
    /// The message.
    pub sent: MessageSent,
    /// The `message.sent` event.
    pub sent_by: EventRef,
}

impl Outbox {
    /// Every sent message, by id.
    pub fn messages(&self) -> impl Iterator<Item = &SentMessage> {
        self.messages.values()
    }

    /// The sent message with this id.
    #[must_use]
    pub fn get(&self, id: MessageId) -> Option<&SentMessage> {
        self.messages.get(&id)
    }

    pub(crate) fn contains(&self, id: MessageId) -> bool {
        self.messages.contains_key(&id)
    }

    pub(crate) fn send(&mut self, sent: MessageSent, sent_by: EventRef) {
        self.messages
            .insert(sent.message_id, SentMessage { sent, sent_by });
    }
}

/// Operations, which survive context changes (spec 12.2).
///
/// Closing an attempt needs a disposition for each outstanding operation
/// anchored to it (invariant 18);
/// [`OperationProjection::outstanding_anchored_to`] answers that directly.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OperationProjection {
    records: BTreeMap<OperationId, OperationRecord>,
    pub(crate) note_operations: BTreeMap<NoteId, OperationId>,
    pub(crate) transfers: BTreeMap<OperationId, OperationTransfer>,
    pub(crate) adoptions: BTreeSet<EventRef>,
}

impl OperationProjection {
    /// The completed operation that produced a model note, when its defining
    /// event, actor and attribution agree. Replay rebuilds this association
    /// from the event envelope (spec 3.2) without changing the note.
    #[must_use]
    pub fn for_note(&self, id: NoteId) -> Option<&OperationRecord> {
        self.get(*self.note_operations.get(&id)?)
    }

    /// The latest outgoing transfer of this operation, including the snapshot
    /// needed by its recipient. Replaying the donor reconstructs this receipt.
    #[must_use]
    pub fn transfer(&self, id: OperationId) -> Option<&OperationTransfer> {
        self.transfers.get(&id)
    }

    /// Whether this recipient already committed the adoption of the specified
    /// donor event, even if the operation has since settled or moved again.
    #[must_use]
    pub fn has_adopted(&self, transfer: EventRef) -> bool {
        self.adoptions.contains(&transfer)
    }

    /// Builds the adoption authorized by this donor's committed transfer.
    /// The receiver cites its `transferred_by` reference as an envelope cause.
    #[must_use]
    pub fn adoption_for(
        &self,
        id: OperationId,
        recipient: SessionId,
        anchor: OperationAnchor,
    ) -> Option<OperationAdopted> {
        let transfer = self.transfer(id)?;
        (self.get(id)?.state == OperationState::Transferred && transfer.recipient == recipient)
            .then(|| OperationAdopted {
                transfer: transfer.clone(),
                anchor,
            })
    }

    /// Every operation, by id.
    pub fn records(&self) -> impl Iterator<Item = &OperationRecord> {
        self.records.values()
    }

    /// The operation with this id.
    #[must_use]
    pub fn get(&self, id: OperationId) -> Option<&OperationRecord> {
        self.records.get(&id)
    }

    /// The operations whose outcomes this session still tracks.
    pub fn outstanding(&self) -> impl Iterator<Item = &OperationRecord> {
        self.records.values().filter(|r| r.state.is_outstanding())
    }

    /// The outstanding operations whose anchor is `anchor`.
    pub fn outstanding_with_anchor(
        &self,
        anchor: OperationAnchor,
    ) -> impl Iterator<Item = &OperationRecord> {
        self.outstanding().filter(move |r| r.anchor == anchor)
    }

    /// The outstanding operations anchored to `attempt`: the ones its
    /// closure must record a disposition for (spec 12.2, invariant 18).
    pub fn outstanding_anchored_to(
        &self,
        attempt: AttemptId,
    ) -> impl Iterator<Item = &OperationRecord> {
        self.records
            .values()
            .filter(move |r| r.needs_disposition_on_close(attempt))
    }

    pub(crate) fn contains(&self, id: OperationId) -> bool {
        self.records.contains_key(&id)
    }

    pub(crate) fn insert(&mut self, record: OperationRecord) {
        self.records.insert(record.id, record);
    }

    pub(crate) fn get_mut(&mut self, id: OperationId) -> Option<&mut OperationRecord> {
        self.records.get_mut(&id)
    }
}

/// Model invocations, by id (spec 13).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InvocationIndex {
    records: BTreeMap<InvocationId, InvocationRecord>,
}

impl InvocationIndex {
    /// Every invocation, by id.
    pub fn records(&self) -> impl Iterator<Item = &InvocationRecord> {
        self.records.values()
    }

    /// The invocation with this id.
    #[must_use]
    pub fn get(&self, id: InvocationId) -> Option<&InvocationRecord> {
        self.records.get(&id)
    }

    pub(crate) fn contains(&self, id: InvocationId) -> bool {
        self.records.contains_key(&id)
    }

    pub(crate) fn insert(&mut self, record: InvocationRecord) {
        self.records.insert(record.invocation_id(), record);
    }

    pub(crate) fn get_mut(&mut self, id: InvocationId) -> Option<&mut InvocationRecord> {
        self.records.get_mut(&id)
    }
}

/// Scopes, by id (spec 6.1). Filled by scope lifecycle events, which the
/// transitions work owns.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScopeIndex {
    scopes: BTreeMap<ScopeId, Scope>,
}

impl ScopeIndex {
    /// Every scope, by id.
    pub fn scopes(&self) -> impl Iterator<Item = &Scope> {
        self.scopes.values()
    }

    /// The scope with this id.
    #[must_use]
    pub fn get(&self, id: ScopeId) -> Option<&Scope> {
        self.scopes.get(&id)
    }

    /// Records a scope. For the scope lifecycle reducer.
    pub(crate) fn insert(&mut self, scope: Scope) {
        self.scopes.insert(scope.id(), scope);
    }
}

/// Attempts, by id (spec 6.1). Filled by scope lifecycle events, which the
/// transitions work owns.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AttemptIndex {
    attempts: BTreeMap<AttemptId, ScopeAttempt>,
}

impl AttemptIndex {
    /// Every attempt, by id.
    pub fn attempts(&self) -> impl Iterator<Item = &ScopeAttempt> {
        self.attempts.values()
    }

    /// The attempt with this id.
    #[must_use]
    pub fn get(&self, id: AttemptId) -> Option<&ScopeAttempt> {
        self.attempts.get(&id)
    }

    /// Records an attempt. For the scope lifecycle reducer.
    pub(crate) fn insert(&mut self, attempt: ScopeAttempt) {
        self.attempts.insert(attempt.id, attempt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_status_words_round_trip() {
        for (status, word) in [
            (SessionStatus::Active, "active"),
            (SessionStatus::Sealed, "sealed"),
        ] {
            assert_eq!(status.as_str(), word);
            assert_eq!(status.to_string(), word);
            assert_eq!(word.parse::<SessionStatus>(), Ok(status));
        }
        assert_eq!(
            "Active".parse::<SessionStatus>(),
            Err(UnknownSessionStatus("Active".to_owned()))
        );
        assert_eq!(
            UnknownSessionStatus("archived".to_owned()).to_string(),
            "unknown session status \"archived\""
        );
    }
}
