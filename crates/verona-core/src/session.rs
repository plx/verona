//! The engine's handle on one session: its journal, its objects, and the
//! state the reducer derives from them (spec 3.1, 3.2, 14.1).
//!
//! Owned by #105: Loop state machine.
//!
//! A [`Session`] is the one writer of a session's journal. It holds the
//! [`SessionState`] built by applying the journal's events in order, and it
//! changes that state only by committing new events:
//!
//! 1. [`Session::commit`] stamps each [`EventDraft`] with the session, the
//!    next sequence number, and the time.
//! 2. It applies the events to a copy of the state through the reducer, so
//!    an event the reducer refuses is never written.
//! 3. It appends them in their stored form (spec 3.2, #368) in one append
//!    that names the head it expects (#70).
//! 4. Only when the append succeeds does the copy become the session's
//!    state.
//!
//! An append whose expected head has moved fails with
//! [`SessionError::HeadMoved`], and nothing changes: not the journal, not
//! the state. The caller decides what to do. [`Session::catch_up`] applies
//! the events another writer committed, after which the caller can decide
//! again.
//!
//! [`Session::open`] rebuilds a session from its journal alone, which is how
//! a test shows that replay reproduces the live state (spec 3.5).
//!
//! # What lives here
//!
//! Beside the commit path, a session can [`create`](Session::create) its
//! journal (`session.created`, spec 3.8), start its first epoch
//! ([`Session::start_epoch`], spec 4.3), and receive a user message
//! ([`Session::receive_user_message`], spec 12.3). The agent loop that
//! prepares invocations and runs tools is `AgentLoop`, in the `loop`
//! module.

mod plan;

use std::fmt;
use std::sync::Arc;

use serde::Serialize;
use serde_json::Map;
use verona_content::item::Item;
use verona_model::apply::{AnyEvent, ApplyError, Payload};
use verona_model::entry::{Anchor, EntryBody, Retention};
use verona_model::epoch::{Epoch, EpochReason};
use verona_model::event::{Attribution, DecodeError, JournalEvent, RawEvent, SessionEvent};
use verona_model::id::{EventId, Id, IdGen, MessageId, ObjectRef, Seq, SessionId};
use verona_model::message::MessageReceived;
use verona_model::refs::{ActorRef, EventRef, SourceRef};
use verona_model::session::SessionCreated;
use verona_model::state::SessionState;
use verona_model::transition::{Append, NewEntry, TransitionError, append};
use verona_protocol::command::ClientCommandId;
use verona_store::journal::{Journal, JournalError};
use verona_store::layout::ProjectStore;
use verona_store::objects::{FsObjectStore, ObjectError, ObjectStore};
use verona_telemetry::export::{Batch, Writer};
use verona_types::MediaType;
use verona_types::time::{Clock, SystemClock};

use crate::prepare::RequestPreamble;

/// What a session needs from the world: where its events and objects go,
/// where fresh ids come from, and the time.
#[derive(Clone)]
pub struct SessionEnv {
    /// The journal the session's events are appended to.
    pub journal: Arc<dyn Journal>,
    /// The object store its content, requests, and results go to.
    pub store: Arc<dyn ObjectStore>,
    /// The source of fresh ids.
    pub ids: Arc<dyn IdGen + Send + Sync>,
    /// The time events are recorded at.
    pub clock: Arc<dyn Clock>,
}

impl SessionEnv {
    /// An environment with system ids and the system clock.
    #[must_use]
    pub fn new(journal: Arc<dyn Journal>, store: Arc<dyn ObjectStore>) -> Self {
        Self {
            journal,
            store,
            ids: Arc::new(verona_model::id::SystemIdGen),
            clock: Arc::new(SystemClock),
        }
    }

    /// An environment over one project's sessions and objects that shares
    /// the project store's id source and clock, so that the events a session
    /// commits and the lifecycle events the store commits itself
    /// (`verona_store::sessions`) take ids and times from one place.
    #[must_use]
    pub fn for_project(project: &Arc<ProjectStore>) -> Self {
        Self {
            journal: Arc::<ProjectStore>::clone(project),
            store: Arc::<FsObjectStore>::clone(project.objects()),
            ids: Arc::clone(project.ids()),
            clock: Arc::clone(project.clock()),
        }
    }

    /// The same environment with another id source.
    #[must_use]
    pub fn with_ids(mut self, ids: Arc<dyn IdGen + Send + Sync>) -> Self {
        self.ids = ids;
        self
    }

    /// The same environment with another clock.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }
}

impl fmt::Debug for SessionEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionEnv")
            .field("clock", &self.clock)
            .finish_non_exhaustive()
    }
}

/// An event to commit, before the session stamps it.
///
/// The caller chooses the event's id, because records inside the payload,
/// such as an epoch or a transition, name the event that defines them
/// ([`Session::event_ref`]). The session adds the session id, the sequence
/// number, the time, the kind, and the schema version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventDraft {
    /// The event's id.
    pub id: EventId,
    /// Who did it.
    pub actor: ActorRef,
    /// The events that caused it.
    pub caused_by: Vec<EventRef>,
    /// What it is attributed to inside the session.
    pub attribution: Option<Attribution>,
    /// The payload. Its kind is the event's kind.
    pub payload: Payload,
}

impl EventDraft {
    /// A draft with no causes and no attribution.
    #[must_use]
    pub const fn new(id: EventId, actor: ActorRef, payload: Payload) -> Self {
        Self {
            id,
            actor,
            caused_by: Vec::new(),
            attribution: None,
            payload,
        }
    }

    /// The same draft, caused by `cause` as well.
    #[must_use]
    pub fn caused_by(mut self, cause: EventRef) -> Self {
        self.caused_by.push(cause);
        self
    }

    /// The same draft with `attribution`.
    #[must_use]
    pub fn attributed(mut self, attribution: Attribution) -> Self {
        self.attribution = Some(attribution);
        self
    }
}

/// Why a session could not commit, open, or store something.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// Another writer appended to the journal since this session last read
    /// it, so nothing was appended (#70). Call [`Session::catch_up`] to
    /// apply what was written, then decide again.
    #[error("the journal's head moved: expected {expected}, but it is {actual}")]
    HeadMoved {
        /// The head this session expected.
        expected: Seq,
        /// The journal's head when the append started.
        actual: Seq,
    },
    /// The reducer refused an event, so nothing was appended.
    #[error("the reducer refused event #{seq}")]
    Refused {
        /// The event's sequence number.
        seq: Seq,
        /// Why.
        #[source]
        source: ApplyError,
    },
    /// A journal event could not be read as this version's event.
    #[error("event #{seq} could not be decoded")]
    Decode {
        /// The event's sequence number.
        seq: Seq,
        /// Why.
        #[source]
        source: DecodeError,
    },
    /// The journal holds no events for the session.
    #[error("session {0} has no events")]
    NotFound(SessionId),
    /// The session already has an epoch. A second epoch is a rebuild
    /// (spec 10.3), which this version does not start.
    #[error("the session already has epoch {0}")]
    EpochStarted(verona_model::id::EpochId),
    /// The session has no epoch yet, so nothing can enter its context.
    #[error("the session has no epoch")]
    NoEpoch,
    /// A context transition was refused.
    #[error("the transition was refused")]
    Transition(#[from] TransitionError),
    /// The selected history could not be checked for notice placement.
    #[error("could not check entry {entry} for notice placement")]
    NoticeHistory {
        /// The unreadable entry.
        entry: verona_model::id::EntryId,
        /// The materialization error.
        #[source]
        source: crate::prepare::MaterializeError,
    },
    /// The recorded message object could not be decoded.
    #[error("could not read message object {object}")]
    InputObject {
        /// The frozen object.
        object: ObjectRef,
        /// The decoding error.
        #[source]
        source: serde_json::Error,
    },
    /// A value could not be encoded.
    #[error("could not encode")]
    Encode(#[source] serde_json::Error),
    /// A successful plan operation has invalid recorded arguments.
    #[error("invalid recorded session plan")]
    Plan(#[source] verona_tools::result::ToolError),
    /// A settlement needed to recover the plan could not be decoded.
    #[error("could not recover the plan from operation {operation} (object {object})")]
    PlanRecord {
        /// The operation being replayed.
        operation: verona_model::id::OperationId,
        /// The unreadable result.
        object: ObjectRef,
        /// The decoding error.
        #[source]
        source: serde_json::Error,
    },
    /// The object store failed.
    #[error("the object store failed")]
    Store(#[from] ObjectError),
    /// The journal failed for another reason.
    #[error("the journal failed")]
    Journal(#[source] JournalError),
}

impl SessionError {
    /// Whether the error is an expected-head conflict: another writer moved
    /// the journal's head.
    #[must_use]
    pub const fn is_head_conflict(&self) -> bool {
        matches!(self, Self::HeadMoved { .. })
    }
}

/// The envelope's extension field for the client's own command id. The
/// generated `command_id` stands next to it (spec 3.2).
/// [`Session::with_command`] stamps both on each commit, and a repeated
/// command is found through this one.
pub(crate) const CLIENT_COMMAND_ID: &str = "client_command_id";

/// One session: the single writer of its journal, and the state derived
/// from it (spec 3.1, 14.1).
pub struct Session {
    pub(crate) trace: Option<Box<Writer>>,
    plan_cache: (Seq, verona_tools_session::plan::Plan),
    pub(crate) archive: Option<verona_context::archive::ArchiveTools>,
    id: SessionId,
    env: SessionEnv,
    state: SessionState,
    epoch: Option<Epoch>,
    pub(crate) notices: tokio::sync::broadcast::Sender<crate::api::Notice>,
    command: Option<(verona_model::id::CommandId, ClientCommandId)>,
    /// Set once an engine owns this writer. Its commits then run only on
    /// blocking threads, and debug builds check each one (#793).
    pub(crate) off_workers: bool,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("id", &self.id)
            .field("head", &self.head())
            .field("epoch", &self.epoch.as_ref().map(|epoch| epoch.id))
            .finish_non_exhaustive()
    }
}

impl Session {
    /// Creates a session: a fresh id and a journal whose first event is
    /// `session.created` (spec 3.8).
    ///
    /// # Errors
    ///
    /// When the event cannot be committed.
    pub fn create(env: SessionEnv) -> Result<Self, SessionError> {
        let id = SessionId::from_uuid(env.ids.next_uuid());
        let mut session = Self::empty(env, id);
        let created = session.next_id();
        session.commit(vec![EventDraft::new(
            created,
            ActorRef::Harness,
            Payload::SessionCreated(SessionCreated {}),
        )])?;
        Ok(session)
    }

    pub(crate) fn empty(env: SessionEnv, id: SessionId) -> Self {
        Self {
            trace: None,
            id,
            env,
            state: SessionState::default(),
            epoch: None,
            command: None,
            archive: None,
            plan_cache: (Seq::ZERO, verona_tools_session::plan::Plan::default()),
            notices: tokio::sync::broadcast::channel(256).0,
            off_workers: false,
        }
    }

    pub(crate) fn set_journal(&mut self, journal: Arc<dyn Journal>) {
        self.env.journal = journal;
    }

    /// Correlates a synchronous client command's commits with both the
    /// typed model command ID and the opaque ID supplied by the client.
    pub fn with_command<T>(
        &mut self,
        id: &ClientCommandId,
        apply: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let model_id = self.next_id();
        let previous = self.command.replace((model_id, id.clone()));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| apply(self)));
        self.command = previous;
        match result {
            Ok(value) => value,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// Opens a session by replaying its journal (spec 3.1).
    ///
    /// Logs one warning if the recorded working directory is not an absolute
    /// path here, because [`SessionInfo::working_directory`] then has none.
    ///
    /// [`SessionInfo::working_directory`]: verona_model::state::SessionInfo::working_directory
    ///
    /// # Errors
    ///
    /// [`SessionError::NotFound`] when the journal holds no events for the
    /// session, and otherwise as for [`Session::catch_up`].
    pub fn open(env: SessionEnv, id: SessionId) -> Result<Self, SessionError> {
        let mut session = Self::empty(env, id);
        session.catch_up()?;
        if session.state.applied_through_seq.is_none() {
            return Err(SessionError::NotFound(id));
        }
        let info = &session.state.session;
        if info.recorded_working_directory().is_some() && info.working_directory().is_none() {
            verona_log::warn!(
                "ignoring the session's recorded working directory: it is not an absolute path here";
                session = id);
        }
        Ok(session)
    }

    /// Applies every event the journal holds after this session's head, and
    /// returns how many there were.
    ///
    /// # Errors
    ///
    /// When the journal cannot be read, an event cannot be decoded, or the
    /// reducer refuses one. The state is then unchanged.
    pub fn catch_up(&mut self) -> Result<usize, SessionError> {
        let events = self
            .env
            .journal
            .read_events(&self.id, self.head())
            .map_err(SessionError::Journal)?;
        let count = events.len();
        let mut state = self.state.clone();
        let mut epoch = self.epoch.clone();
        for raw in events {
            let seq = raw.seq;
            let event =
                AnyEvent::from_raw(raw).map_err(|source| SessionError::Decode { seq, source })?;
            state
                .apply(&event)
                .map_err(|source| SessionError::Refused { seq, source })?;
            track_epoch(&mut epoch, &event);
        }
        self.state = state;
        self.epoch = epoch;
        if count != 0 {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the send fails only when nobody listens"
            )]
            let _ = self
                .notices
                .send(crate::api::Notice::Committed(self.head()));
        }
        Ok(count)
    }

    /// Commits `drafts` as consecutive events in one append (spec 3.2, 8.1).
    ///
    /// The events are applied through the reducer before they are appended,
    /// and the state changes only once the append has succeeded. Events in
    /// one call commit together or not at all.
    ///
    /// # Errors
    ///
    /// [`SessionError::HeadMoved`] when another writer moved the journal's
    /// head, [`SessionError::Refused`] when the reducer refuses an event,
    /// and otherwise when an event cannot be encoded or appended. In every
    /// case nothing is appended and the state is unchanged.
    pub fn commit(&mut self, drafts: Vec<EventDraft>) -> Result<Vec<EventRef>, SessionError> {
        Ok(self
            .commit_recorded(drafts)?
            .into_iter()
            .map(|event| self.event_ref(event.id))
            .collect())
    }

    /// The exact envelopes of a successful append, for live client delivery.
    pub(crate) fn commit_recorded(
        &mut self,
        drafts: Vec<EventDraft>,
    ) -> Result<Vec<RawEvent>, SessionError> {
        if self.off_workers {
            crate::api::assert_blocking_allowed();
        }
        let expected = self.head();
        let mut spans = Batch::default();
        if self.trace.is_some() {
            for draft in &drafts {
                spans.push(&draft.payload, draft.attribution.as_ref());
            }
        }
        let (state, epoch, stored) = self.stage(drafts)?;
        if stored.is_empty() {
            return Ok(stored);
        }
        match self.env.journal.append_events(&self.id, expected, &stored) {
            Ok(_) => {}
            Err(JournalError::HeadMismatch {
                expected, actual, ..
            }) => return Err(SessionError::HeadMoved { expected, actual }),
            Err(error) => return Err(SessionError::Journal(error)),
        }
        self.state = state;
        self.epoch = epoch;
        if let Some(trace) = &mut self.trace {
            trace.commit(spans, |key| {
                // absent-ok: a trace can leave out a counter or a label, and
                // the commit has succeeded.
                self.env.store.get(key.as_digest()).ok().map(|o| o.bytes)
            });
        }
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the send fails only when nobody listens"
        )]
        let _ = self
            .notices
            .send(crate::api::Notice::Committed(self.head()));
        Ok(stored)
    }

    /// Applies a small proposed batch to a private projection without publishing
    /// it. A subsequent draft can then refer to records earlier in the same
    /// eventual atomic append, such as a signal awaiting a resolution.
    pub(crate) fn preview(&self, drafts: &[EventDraft]) -> Result<SessionState, SessionError> {
        self.stage(drafts.to_vec()).map(|(state, _, _)| state)
    }

    fn stage(
        &self,
        drafts: Vec<EventDraft>,
    ) -> Result<(SessionState, Option<Epoch>, Vec<RawEvent>), SessionError> {
        let mut state = self.state.clone();
        let mut epoch = self.epoch.clone();
        let mut seq = self.head();
        let mut stored = Vec::with_capacity(drafts.len());
        let explicit_revocations: std::collections::BTreeSet<_> = drafts
            .iter()
            .filter_map(|draft| {
                if let Payload::GrantRevoked(ended) = &draft.payload {
                    Some(ended.grant_id)
                } else {
                    None
                }
            })
            .collect();
        let mut drafts = std::collections::VecDeque::from(drafts);
        while let Some(draft) = drafts.pop_front() {
            if let Some(active) = &epoch
                && matches!(draft.payload, Payload::EpochStarted(_))
            {
                return Err(SessionError::EpochStarted(active.id));
            }
            if let Payload::ContextTransitionCommitted(tx) = &draft.payload {
                use verona_model::control::{GrantEndReason, GrantEnded};
                // These revocations are in the same append as their closure, including an unwind.
                let mut expired = Vec::new();
                for closure in &tx.closed {
                    for grant in state.grants.ending_with(closure.attempt_id) {
                        if !explicit_revocations.contains(&grant.id) {
                            expired.push(
                                EventDraft::new(
                                    self.next_id(),
                                    ActorRef::Harness,
                                    Payload::GrantRevoked(GrantEnded {
                                        grant_id: grant.id,
                                        reason: GrantEndReason::AttemptClosed {
                                            attempt_id: closure.attempt_id,
                                        },
                                    }),
                                )
                                .caused_by(self.event_ref(draft.id)),
                            );
                        }
                    }
                }
                for revoked in expired.into_iter().rev() {
                    drafts.push_front(revoked);
                }
            }
            seq = seq
                .next()
                .ok_or(SessionError::Journal(JournalError::OutOfRange(
                    "sequence number",
                )))?;
            let mut extensions = Map::new();
            let command_id = self.command.as_ref().map(|(model, client)| {
                extensions.insert(
                    CLIENT_COMMAND_ID.into(),
                    serde_json::Value::String(client.as_str().to_owned()),
                );
                *model
            });
            let event = JournalEvent::Known(SessionEvent {
                id: draft.id,
                session_id: self.id,
                seq,
                recorded_at: self.env.clock.now(),
                occurred_at: None,
                kind: draft.payload.kind(),
                schema_version: draft.payload.current_schema_version(),
                actor: draft.actor,
                caused_by: draft.caused_by,
                attribution: draft.attribution,
                command_id,
                data: draft.payload,
                unknown_fields: extensions,
            });
            state
                .apply(&event)
                .map_err(|source| SessionError::Refused { seq, source })?;
            track_epoch(&mut epoch, &event);
            stored.push(event.to_raw().map_err(SessionError::Encode)?);
        }
        Ok((state, epoch, stored))
    }

    /// Starts the session's first epoch with `preamble` (spec 4.3): stores
    /// the preamble and commits `epoch.started`.
    ///
    /// # Errors
    ///
    /// [`SessionError::EpochStarted`] when the session already has an
    /// epoch, and otherwise when the preamble cannot be stored or the event
    /// committed.
    pub fn start_epoch(&mut self, preamble: &RequestPreamble) -> Result<Epoch, SessionError> {
        if let Some(epoch) = &self.epoch {
            return Err(SessionError::EpochStarted(epoch.id));
        }
        let bytes = preamble.to_bytes().map_err(SessionError::Encode)?;
        let preamble_ref = self.put(&MediaType::JSON, &bytes)?;
        let event = self.next_id();
        let epoch = Epoch {
            id: self.next_id(),
            session_id: self.id,
            preamble_ref,
            reason: EpochReason::SessionStart,
            rebuilt_from: None,
            defined_by: self.event_ref(event),
        };
        self.commit(vec![EventDraft::new(
            event,
            ActorRef::Harness,
            Payload::EpochStarted(epoch.clone()),
        )])?;
        Ok(epoch)
    }

    /// Receives a message from the user and puts it in the context
    /// (spec 4.6, 12.3).
    ///
    /// Commits `message.received` and, in the same append, a transition
    /// that appends the message's entry after the head. The entry is
    /// anchored to the session, so no later fold or rewind can drop it
    /// without carrying it or recording a disposition. Its source is the
    /// message, so an invocation that includes it shows the message was
    /// presented.
    ///
    /// # Errors
    ///
    /// [`SessionError::NoEpoch`] before the first epoch, and otherwise when
    /// the item cannot be stored or the events committed.
    pub fn receive_user_message(&mut self, item: &Item) -> Result<MessageId, SessionError> {
        self.receive_input(&crate::inputs::Incoming::plain(item.clone()))
    }

    pub(crate) fn receive_input(
        &mut self,
        input: &crate::inputs::Incoming,
    ) -> Result<MessageId, SessionError> {
        // An earlier run may have stopped after acknowledging queued input.
        self.include_queued_messages()?;
        let (message, receipt) = self.receipt(input)?;
        let entry = self.message_entries(&[(message.clone(), self.event_ref(receipt.id))])?;
        self.commit(vec![receipt, entry])?;
        Ok(message.message_id)
    }

    pub(crate) fn queue_input(
        &mut self,
        input: &crate::inputs::Incoming,
    ) -> Result<MessageId, SessionError> {
        let (message, draft) = self.receipt(input)?;
        self.commit(vec![draft])?;
        Ok(message.message_id)
    }

    pub(crate) fn receipt(
        &self,
        input: &crate::inputs::Incoming,
    ) -> Result<(MessageReceived, EventDraft), SessionError> {
        if self.epoch.is_none() {
            return Err(SessionError::NoEpoch);
        }
        let message = MessageReceived {
            message_id: self.next_id(),
            from: input.actor.clone(),
            target_session_id: self.id,
            target_attempt_id: None,
            origin: None,
            in_reply_to: None,
            content_ref: input.freeze(self)?,
        };
        let receipt = EventDraft::new(
            self.next_id(),
            input.actor.clone(),
            Payload::MessageReceived(message.clone()),
        );
        Ok((message, receipt))
    }

    /// Selects queued messages in receipt order at a legal input boundary.
    /// The inbox is reconstructed on reopen. Presentation itself is derived
    /// later, from the frozen invocation input.
    pub(crate) fn include_queued_messages(&mut self) -> Result<bool, SessionError> {
        let mut pending: Vec<_> = self
            .state
            .inbox
            .pending()
            .filter(|message| message.presented_in.is_empty())
            .collect();
        if pending.is_empty() {
            return Ok(false);
        }
        let included: std::collections::HashSet<_> = self
            .state
            .context
            .head()
            .into_iter()
            .flat_map(|head| head.entries())
            .filter_map(|entry| match &entry.body {
                EntryBody::Content { source_refs, .. } => Some(source_refs),
                _ => None,
            })
            .flatten()
            .filter_map(|source| match source {
                SourceRef::Message { message_id } => Some(*message_id),
                _ => None,
            })
            .collect();
        pending.retain(|message| !included.contains(&message.received.message_id));
        if pending.is_empty() {
            return Ok(false);
        }
        if pending.iter().any(|m| m.received.from == ActorRef::Harness)
            && !crate::inputs::ready_for_notice(self)?
        {
            return Ok(false);
        }
        pending.sort_unstable_by_key(|message| message.received_seq);
        let entries: Vec<_> = pending
            .iter()
            .map(|m| (m.received.clone(), m.received_by))
            .collect();
        // The defining transition supplies an entry's actor. Keep adjacent
        // messages from the same actor together without relabelling a user
        // message that arrived beside a host notice.
        for group in entries.chunk_by(|left, right| left.0.from == right.0.from) {
            let draft = self.message_entries(group)?;
            self.commit(vec![draft])?;
        }
        Ok(true)
    }

    fn message_entries(
        &self,
        messages: &[(MessageReceived, EventRef)],
    ) -> Result<EventDraft, SessionError> {
        let committed = self.next_id();
        let added = messages
            .iter()
            .map(|(message, _)| {
                let mut sources = vec![SourceRef::Message {
                    message_id: message.message_id,
                }];
                let metadata = crate::inputs::metadata(self, message.content_ref)?;
                if let Some(operation_id) = metadata.hook_operation_id {
                    sources.push(SourceRef::Operation { operation_id });
                }
                sources.extend(
                    metadata
                        .input_sources
                        .into_iter()
                        .map(|object| SourceRef::Object { object }),
                );
                Ok(NewEntry::new(
                    self.next_id(),
                    EntryBody::Content {
                        content_ref: message.content_ref,
                        source_refs: sources,
                        origin_attempt_id: None,
                        protocol_group_id: None,
                    },
                )
                .with_retention(Retention::Anchored {
                    anchor: Anchor::Session,
                }))
            })
            .collect::<Result<_, SessionError>>()?;
        let transition = append(
            &self.state,
            Append {
                expected_head: self.state.head_revision_id,
                revision_id: self.next_id(),
                added,
                defined_by: self.event_ref(committed),
            },
        )?;
        let mut draft = EventDraft::new(
            committed,
            messages[0].0.from.clone(),
            Payload::ContextTransitionCommitted(Box::new(transition)),
        );
        draft
            .caused_by
            .extend(messages.iter().map(|(_, cause)| *cause));
        Ok(draft)
    }

    /// The session's id.
    #[must_use]
    pub const fn id(&self) -> SessionId {
        self.id
    }

    /// The state the reducer derived from the journal.
    #[must_use]
    pub const fn state(&self) -> &SessionState {
        &self.state
    }

    /// The current epoch's record, once one is started.
    #[must_use]
    pub const fn epoch(&self) -> Option<&Epoch> {
        self.epoch.as_ref()
    }

    /// The sequence number of the last event applied, or [`Seq::ZERO`] for
    /// a session with no events.
    #[must_use]
    pub fn head(&self) -> Seq {
        self.state.applied_through_seq.unwrap_or(Seq::ZERO)
    }

    /// The session's environment.
    #[must_use]
    pub const fn env(&self) -> &SessionEnv {
        &self.env
    }

    /// The object store.
    #[must_use]
    pub fn store(&self) -> &dyn ObjectStore {
        &*self.env.store
    }

    /// A fresh id.
    #[must_use]
    pub fn next_id<I: Id>(&self) -> I {
        I::from_uuid(self.env.ids.next_uuid())
    }

    /// A reference to the event with `id` in this session.
    #[must_use]
    pub const fn event_ref(&self, id: EventId) -> EventRef {
        EventRef {
            session_id: self.id,
            event_id: id,
        }
    }

    /// Stores `bytes` and returns their reference.
    ///
    /// # Errors
    ///
    /// When the store fails.
    pub fn put(&self, media_type: &MediaType, bytes: &[u8]) -> Result<ObjectRef, SessionError> {
        let outcome = self.env.store.put(media_type, bytes)?;
        Ok(outcome.meta.object_ref())
    }

    /// Stores the JSON of `value` and returns its reference.
    ///
    /// # Errors
    ///
    /// When the value cannot be encoded or the store fails.
    pub fn put_json(&self, value: &impl Serialize) -> Result<ObjectRef, SessionError> {
        let bytes = serde_json::to_vec(value).map_err(SessionError::Encode)?;
        self.put(&MediaType::JSON, &bytes)
    }
}

/// Keeps the latest epoch record. The reducer keeps only the epoch's id, and
/// preparing an invocation needs its preamble reference (spec 4.3). Call it
/// for each event of a replay, in order.
pub fn track_epoch(epoch: &mut Option<Epoch>, event: &AnyEvent) {
    let JournalEvent::Known(event) = event else {
        return;
    };
    let started = match &event.data {
        Payload::EpochStarted(started) => Some(started),
        Payload::ContextTransitionCommitted(t) => t.rebuild.as_ref().map(|r| &r.epoch),
        _ => None,
    };
    if let Some(started) = started {
        *epoch = Some(started.clone());
    }
}

#[cfg(test)]
pub(crate) mod rebuild_tests;

#[cfg(test)]
mod tests {
    use verona_content::item::Role;
    use verona_model::id::SequentialIdGen;
    use verona_model::session::SessionRenamed;
    use verona_store::journal::SqliteJournal;
    use verona_store::objects::MemoryObjectStore;

    use super::*;

    pub(super) fn env() -> SessionEnv {
        let journal = SqliteJournal::open_in_memory().expect("journal");
        SessionEnv::new(Arc::new(journal), Arc::new(MemoryObjectStore::new()))
            .with_ids(Arc::new(SequentialIdGen::new()))
    }

    #[test]
    fn a_created_session_opens_to_the_same_state() {
        let env = env();
        let mut session = Session::create(env.clone()).expect("create");
        session
            .start_epoch(&RequestPreamble::default())
            .expect("epoch");
        session
            .receive_user_message(&Item::text(Role::User, "Hello."))
            .expect("message");
        assert_eq!(session.head(), Seq::new(4));

        let opened = Session::open(env, session.id()).expect("open");
        assert_eq!(opened.state(), session.state());
        assert_eq!(opened.epoch(), session.epoch());
    }

    /// Hosts can have recorded such a path before #770, and a session can come
    /// from another operating system.
    #[test]
    fn a_working_directory_that_is_no_absolute_path_replays_with_one_warning() {
        use crate::diagnostics::tests::{ALL_EVENTS, observe};
        use serde_json::json;
        use verona_model::session::RecordedWorkingDirectory;

        for (dirs, warns) in [
            (&["private/work"][..], true),
            (&["private/work", "private/other"], true),
            (&["C:\\private\\work"], true),
            (&["private/work", "/work"], false),
            (&["/work"], false),
            (&[], false),
        ] {
            let env = env();
            let mut session = Session::create(env.clone()).unwrap();
            for dir in dirs {
                let assigned = json!({
                    "project_id": "p", "basis": "declared", "working_directory": dir,
                });
                let assigned = serde_json::from_value(assigned).unwrap();
                let event = EventDraft::new(
                    session.next_id(),
                    ActorRef::Harness,
                    Payload::SessionProjectAssigned(assigned),
                );
                session.commit(vec![event]).unwrap();
            }
            let title = "Later".to_owned();
            let event = EventDraft::new(
                session.next_id(),
                ActorRef::User,
                Payload::SessionRenamed(SessionRenamed { title }),
            );
            session.commit(vec![event]).unwrap();

            let check = observe(ALL_EVENTS, "verona_core::session", "WARN");
            let mut reopened = Session::open(env, session.id()).unwrap();
            assert_eq!(reopened.catch_up().unwrap(), 0);
            let warning = json!({
                "message": "ignoring the session's recorded working directory: \
                            it is not an absolute path here",
                "session": session.id(),
            });
            check(
                if warns {
                    std::slice::from_ref(&warning)
                } else {
                    &[]
                },
                &["private"],
            );

            assert_eq!(reopened.state(), session.state());
            let info = &reopened.state().session;
            assert_eq!(info.title.as_deref(), Some("Later"));
            let recorded = info
                .recorded_working_directory()
                .map(RecordedWorkingDirectory::as_str);
            assert_eq!(recorded, dirs.last().copied());
            assert_eq!(info.working_directory().is_none(), warns || dirs.is_empty());
        }
    }

    #[test]
    fn targeted_cancellation_is_written_at_its_own_version_and_replays_on_reopen() {
        use verona_model::control::{CancellationRequested, CancellationTarget};

        let env = env();
        let mut session = Session::create(env.clone()).unwrap();
        let target = CancellationTarget::Invocation {
            invocation_id: session.next_id(),
        };
        session
            .commit(vec![EventDraft::new(
                session.next_id(),
                ActorRef::User,
                Payload::CancellationRequested(CancellationRequested {
                    target: Some(target),
                    reason_ref: None,
                }),
            )])
            .unwrap();
        let rows = env.journal.read_events(&session.id(), Seq::ZERO).unwrap();
        assert_eq!(rows[0].schema_version, 1);
        assert_eq!(rows[1].schema_version, 2);
        assert_eq!(
            rows[1].data["target"],
            serde_json::to_value(target).unwrap()
        );
        let reopened = Session::open(env, session.id()).unwrap();
        assert_eq!(reopened.state().controls.cancellation_target, Some(target));
    }

    #[test]
    fn a_user_message_is_received_and_anchored_to_the_session() {
        let mut session = Session::create(env()).expect("create");
        session
            .start_epoch(&RequestPreamble::default())
            .expect("epoch");
        let message_id = session
            .receive_user_message(&Item::text(Role::User, "Do not touch the tests."))
            .expect("message");

        let state = session.state();
        assert!(state.inbox.get(message_id).is_some());
        let path = state.context.head().expect("live path");
        let [entry] = path.entries()[..] else {
            panic!("one entry");
        };
        assert_eq!(
            entry.base.retention,
            Retention::Anchored {
                anchor: Anchor::Session
            }
        );
        assert!(matches!(
            &entry.body,
            EntryBody::Content { source_refs, .. }
                if source_refs == &[SourceRef::Message { message_id }]
        ));
    }

    proptest::proptest! {
        #[test]
        fn queued_input_keeps_receipt_order_across_boundaries_and_reopens(
            steps in proptest::collection::vec(0u8..4, 1..25)
        ) {
            // Use random UUIDs: message IDs and receipt order are independent.
            let env = SessionEnv::new(Arc::new(SqliteJournal::open_in_memory().unwrap()), Arc::new(MemoryObjectStore::new()));
            let mut session = Session::create(env.clone()).unwrap();
            session.start_epoch(&RequestPreamble::default()).unwrap();
            let mut expected = Vec::new();
            for (i, step) in steps.into_iter().enumerate() {
                let item = Item::text(Role::User, i.to_string());
                match step {
                    0 => expected.push(session.queue_input(&crate::inputs::Incoming::plain(item)).unwrap()),
                    1 => expected.push(session.receive_user_message(&item).unwrap()),
                    2 => { session.include_queued_messages().unwrap(); }
                    _ => session = Session::open(env.clone(), session.id()).unwrap(),
                }
            }
            session.include_queued_messages().unwrap();
            proptest::prop_assert!(!session.include_queued_messages().unwrap());
            let actual: Vec<_> = session.state.context.head().unwrap().entries().iter()
                .flat_map(|entry| match &entry.body {
                    EntryBody::Content {source_refs,..} => source_refs.as_slice(),
                    _ => &[],
                }).filter_map(|source| match source { SourceRef::Message {message_id} => Some(*message_id), _ => None }).collect();
            proptest::prop_assert_eq!(actual, expected);
            proptest::prop_assert!(session.state.inbox.messages().all(|m| m.presented_in.is_empty() && m.handled.is_none()));
        }
    }

    #[test]
    fn local_spans_skip_conflicting_appends_and_catch_up() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use verona_model::operation::{OperationRecord, OperationSettled};
        use verona_telemetry::LogConfig;

        let writes = Arc::new(AtomicUsize::new(0));
        let memory = opentelemetry_sdk::trace::InMemorySpanExporter::default();
        let exporter = verona_telemetry::export::Exporter::new(
            opentelemetry_sdk::trace::SdkTracerProvider::builder()
                .with_simple_exporter(memory.clone())
                .build(),
        );
        let count = Arc::clone(&writes);
        let dispatch = LogConfig {
            filter: Some("verona_telemetry::span=info".into()),
            ..LogConfig::default()
        }
        .build_with_writer(
            move || {
                count.fetch_add(1, Ordering::SeqCst);
                std::io::sink()
            },
            None,
        )
        .unwrap();
        tracing::dispatcher::with_default(&dispatch, || {
            let env = env();
            let mut session = Session::create(env.clone()).unwrap();
            let mut other = Session::open(env, session.id()).unwrap();
            session.trace =
                Writer::for_session(Some(&exporter), session.id(), ["read"].into_iter())
                    .map(Box::new);
            assert!(session.trace.is_some());

            let request = session
                .put_json(&serde_json::json!({"name":"read"}))
                .unwrap();
            let batch = |s: &Session| {
                let operation_id = s.next_id();
                [
                    Payload::OperationRequested(OperationRecord::requested(
                        operation_id,
                        s.id(),
                        None,
                        None,
                        request,
                    )),
                    Payload::OperationCancelled(OperationSettled {
                        operation_id,
                        result_ref: None,
                    }),
                ]
                .map(|payload| EventDraft::new(s.next_id(), ActorRef::Harness, payload))
                .to_vec()
            };
            other.commit(batch(&other)).unwrap();
            let pending = batch(&session);
            assert!(
                session
                    .commit(pending.clone())
                    .unwrap_err()
                    .is_head_conflict()
            );
            assert_eq!(session.catch_up().unwrap(), 2);
            assert_eq!(writes.load(Ordering::SeqCst), 0);
            assert_eq!(memory.get_finished_spans().unwrap().len(), 0);
            session.commit(pending).unwrap();
            assert_eq!(writes.load(Ordering::SeqCst), 1);
            let spans = memory.get_finished_spans().unwrap();
            assert_eq!(spans.len(), 1);
            assert_eq!(spans[0].name, "execute_tool read");
        });
    }

    #[cfg(debug_assertions)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[expect(clippy::disallowed_methods, reason = "the test awaits each task")]
    async fn an_engine_session_commits_only_where_blocking_is_allowed() {
        fn rename(session: &mut Session, title: &str) {
            session
                .commit(vec![EventDraft::new(
                    session.next_id(),
                    ActorRef::User,
                    Payload::SessionRenamed(SessionRenamed {
                        title: title.into(),
                    }),
                )])
                .unwrap();
        }
        let session = Session::create(env()).unwrap();
        // The check skips a session no engine owns.
        let mut session = tokio::spawn(async move {
            let mut session = session;
            rename(&mut session, "On a worker");
            session
        })
        .await
        .unwrap();
        session.off_workers = true;
        let mut session = tokio::task::spawn_blocking(move || {
            rename(&mut session, "On a blocking thread");
            session
        })
        .await
        .unwrap();
        let panic = tokio::spawn(async move { rename(&mut session, "On a worker again") })
            .await
            .unwrap_err()
            .into_panic();
        assert_eq!(
            panic.downcast_ref::<&str>(),
            Some(&"blocking store work ran on an async worker; run it in spawn_blocking")
        );
    }

    #[test]
    fn a_moved_head_is_surfaced_and_changes_nothing() {
        let env = env();
        let mut session = Session::create(env.clone()).expect("create");
        let mut other = Session::open(env.clone(), session.id()).expect("open");
        let renamed = other.next_id();
        other
            .commit(vec![EventDraft::new(
                renamed,
                ActorRef::User,
                Payload::SessionRenamed(SessionRenamed {
                    title: "Elsewhere".into(),
                }),
            )])
            .expect("the other writer commits");

        let before = session.state().clone();
        let error = session
            .start_epoch(&RequestPreamble::default())
            .expect_err("the head moved");
        assert!(error.is_head_conflict(), "{error}");
        assert!(matches!(
            error,
            SessionError::HeadMoved { expected, actual }
                if expected == Seq::new(1) && actual == Seq::new(2)
        ));
        assert_eq!(session.state(), &before);
        assert!(session.epoch().is_none());
        assert_eq!(env.journal.head(&session.id()).ok(), Some(Seq::new(2)));

        assert_eq!(session.catch_up().expect("catch up"), 1);
        assert_eq!(session.state().session.title.as_deref(), Some("Elsewhere"));
        session
            .start_epoch(&RequestPreamble::default())
            .expect("epoch after catching up");
    }

    #[test]
    fn an_event_the_reducer_refuses_is_never_appended() {
        let env = env();
        let mut session = Session::create(env.clone()).expect("create");
        let again = session.next_id();
        let error = session
            .commit(vec![EventDraft::new(
                again,
                ActorRef::Harness,
                Payload::SessionCreated(SessionCreated {}),
            )])
            .expect_err("created twice");
        assert!(matches!(error, SessionError::Refused { .. }), "{error}");
        assert_eq!(env.journal.head(&session.id()).ok(), Some(Seq::new(1)));
    }

    #[test]
    fn a_second_epoch_is_refused() {
        let mut session = Session::create(env()).expect("create");
        let epoch = session
            .start_epoch(&RequestPreamble::default())
            .expect("epoch");
        assert!(matches!(
            session.start_epoch(&RequestPreamble::default()),
            Err(SessionError::EpochStarted(id)) if id == epoch.id
        ));
    }

    #[test]
    fn ids_come_from_the_environment() {
        let ids = SequentialIdGen::new();
        let expected: SessionId = ids.next_id();
        let session = Session::create(env()).expect("create");
        assert_eq!(session.id(), expected);
    }
}
