//! Session reads and journal-backed client subscriptions (#116, #396, #661, #673, #793).
//!
//! A reader can catch up on a closed writer or follow an active session.
//! Sequence numbers always refer to the journal, including facts that do
//! not have a client-facing event.
//!
//! # Blocking work
//!
//! Store, file-lock and fsync work runs on a blocking thread, from
//! `tokio::task::spawn_blocking` or a dedicated thread, and never inline on
//! an async task. A SQLite write can wait seconds for another process's
//! lock, and a full replay reads the whole journal. On an async worker
//! that work would also stall every task scheduled there. A waiting
//! `File::lock` or `File::lock_shared` runs only on a blocking thread. A
//! `try_lock` that fails at once, such as a session's writer lease, is for
//! leases, where waiting would be wrong.
//!
//! [`Engine::open`] and an engine's session writers follow the rule. A
//! writer's turn runs as one task, and each poll of the turn runs on the
//! blocking pool, so its commits never hold a runtime worker and each still
//! finishes before the writer acts on it. Commands to an idle writer commit
//! on a blocking thread. Debug builds check the open and every commit of a
//! session an engine owns. An [`AgentLoop`](crate::loop::AgentLoop) that a
//! host runs without an engine commits wherever the host polls it, and the
//! check skips it. [`SessionReader`] replays called from async code do not
//! follow the rule yet (#793).

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
};

use futures::{StreamExt, stream, stream::BoxStream};
use tokio::sync::broadcast;
use verona_model::{
    apply::{AnyEvent, ApplyError, Payload},
    event::{DecodeError, RawEvent},
    id::{ObjectRef, OperationId, OutcomeId, ScopeId, Seq, SessionId},
    operation::OperationState,
    outcome::{Outcome, Projection},
    proposal::{ProposalKind, ProposalSurface},
    refs::{ActorRef, EventRef, SourceRef},
    scope::{Declaration, Scope},
    state::SessionState,
    transition::{ContextTransition, TransitionOperation},
};
use verona_protocol::event::ClientEvent;
use verona_store::{
    journal::{Journal, JournalError},
    objects::{Object, ObjectError, ObjectStore},
};

use crate::{
    checks,
    session::{Session, SessionEnv},
};

mod invocation;
mod preview;
mod transcript;
mod usage;
pub use invocation::FrozenInvocation;
pub use preview::{ContextPreview, PreviewError, entry_costs};
pub(crate) use usage::invocation_usage;

/// Whether a model scope tool wrote this goal and its optional brief as
/// JSON strings (#683). Identical bytes can already have a plain-text media
/// type. Check the scope's original declaration, including on a later retry.
#[must_use]
pub fn model_scope_goal(state: &SessionState, scope: &Scope) -> bool {
    matches!(
        scope.goal_authority(),
        ActorRef::Model {
            invocation_id: Some(_)
        }
    ) && state
        .context
        .proposal_committed_at(*scope.defined_by())
        .is_some_and(|proposal| {
            proposal.surface == ProposalSurface::ToolCall
                && matches!(
                    proposal.kind,
                    ProposalKind::Enter | ProposalKind::Succeed | ProposalKind::Fold
                )
                && &proposal.proposed_by == scope.goal_authority()
        })
}

/// Writers of scope text identified during a single journal replay (#1024).
/// A repair's opening and closing triggers live in the original transitions.
/// Keep their identities across later retries and transcript boundaries.
#[derive(Debug, Default)]
pub struct ScopeTextOrigins {
    checks: BTreeMap<EventRef, OperationId>,
    repairs: BTreeSet<ScopeId>,
    passed: BTreeMap<OutcomeId, OperationId>,
}

impl ScopeTextOrigins {
    /// Observe each event just after applying it, including the history before
    /// a requested cursor. No object reads are needed.
    pub fn observe(&mut self, state: &SessionState, event: &AnyEvent) {
        let AnyEvent::Known(event) = event else {
            return;
        };
        let Some(attribution) = &event.attribution else {
            return;
        };
        let Some(id) = attribution.operation_id else {
            return;
        };
        if event.actor != ActorRef::Harness
            || attribution.invocation_id.is_some()
            || attribution.policy_id.as_ref() != Some(&checks::policy_id())
        {
            return;
        }
        match &event.data {
            Payload::OperationCompleted(done) | Payload::OperationFailed(done)
                if id == done.operation_id =>
            {
                self.checks.insert(event.event_ref(), id);
            }
            Payload::ContextTransitionCommitted(t)
                if t.revision.defined_by == event.event_ref() =>
            {
                self.transition(state, t, id);
            }
            _ => {}
        }
    }

    fn transition(&mut self, state: &SessionState, t: &ContextTransition, id: OperationId) {
        let Some(trigger) = &t.trigger else { return };
        let [settled] = trigger.evidence.as_slice() else {
            return;
        };
        let Some(op) = state.operations.get(id) else {
            return;
        };
        if self.checks.get(settled) != Some(&id)
            || op.origin_invocation_id.is_some()
            || op.session_id != t.revision.defined_by.session_id
        {
            return;
        }
        match (t.operation, trigger.kind.as_str(), op.state) {
            (TransitionOperation::Enter, checks::CHECK_FAILED, OperationState::Failed)
                if let [scope] = t.scopes.as_slice()
                    && scope.declared() == Declaration::Upfront
                    && scope.defined_by() == &t.revision.defined_by
                    && checks::is_repair_scope(scope) =>
            {
                self.repairs.insert(scope.id());
            }
            (TransitionOperation::Finish, checks::CHECK_PASSED, OperationState::Completed)
                if let [outcome] = t.outcomes.as_slice()
                    && outcome.defined_by == t.revision.defined_by
                    && outcome.source_refs
                        == [SourceRef::Operation {
                            operation_id: op.id,
                        }]
                    && let Some(attempt) = state.attempts.get(outcome.attempt_id)
                    && self.repairs.contains(&attempt.scope_id)
                    && op.origin_attempt_id == Some(attempt.id) =>
            {
                self.passed.insert(outcome.id, op.id);
            }
            _ => {}
        }
    }

    /// Whether the original writer stored this goal and brief as JSON strings.
    #[must_use]
    pub fn goal(&self, state: &SessionState, scope: &Scope) -> bool {
        self.repairs.contains(&scope.id()) || model_scope_goal(state, scope)
    }

    /// Whether this projection was written as a canonical user item alongside
    /// the outcome's JSON narrative. Later projections have their own encoding.
    #[must_use]
    pub fn projection(&self, outcome: &Outcome, projection: &Projection) -> bool {
        projection.first_hand
            && projection.defined_by == outcome.defined_by
            && match (&projection.authored_by, outcome.source_refs.as_slice()) {
                (
                    ActorRef::Model {
                        invocation_id: Some(author),
                    },
                    [SourceRef::Invocation { invocation_id }],
                ) => author == invocation_id,
                (ActorRef::Harness, [SourceRef::Operation { operation_id }]) => {
                    self.passed.get(&outcome.id) == Some(operation_id)
                }
                _ => false,
            }
    }
}

/// A durable frontier or a preview belonging to that frontier. Both pass
/// through the same channel on the writer's thread in commit order.
#[derive(Debug, Clone)]
pub(crate) enum Notice {
    Committed(Seq),
    Preview { at: Seq, event: Arc<ClientEvent> },
}

/// Failure reading the session journal or materializing a recorded fact.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    /// The session does not exist.
    #[error("session {0} has no events")]
    Missing(SessionId),
    /// The requested position does not identify a committed event in this session.
    #[error("session {session} has no event at sequence {through}")]
    Unavailable {
        /// The session the reader follows.
        session: SessionId,
        /// The unavailable journal position.
        through: Seq,
    },
    /// The lower bound of a journal range exceeds its upper bound.
    #[error("cannot read events after {after} through the earlier sequence {through}")]
    ReversedRange {
        /// The exclusive lower bound.
        after: Seq,
        /// The inclusive upper bound.
        through: Seq,
    },
    /// The journal could not be read.
    #[error(transparent)]
    Journal(#[from] JournalError),
    /// The journal envelope could not be decoded.
    #[error(transparent)]
    Decode(#[from] DecodeError),
    /// A recorded event was refused by the reducer.
    #[error(transparent)]
    Apply(#[from] ApplyError),
    /// An immutable object could not be read.
    #[error(transparent)]
    Object(#[from] ObjectError),
    /// An immutable object did not match its recorded type.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// A text object's bytes were invalid.
    #[error(transparent)]
    Text(#[from] std::string::FromUtf8Error),
    /// A recorded value cannot be represented by this client protocol version.
    #[error("unsupported {0}")]
    Unsupported(&'static str),
}

/// Why the settings at a journal position could not be reconstructed.
#[derive(Debug, thiserror::Error)]
pub enum SettingsReadError {
    /// The position is unavailable or its history could not be reduced.
    #[error(transparent)]
    Read(#[from] ApiError),
    /// A recorded layer or original parent task could not be interpreted.
    #[error(transparent)]
    Settings(#[from] crate::controls::SettingsError),
}

/// Read handle to a session. Clones can follow the same writer with
/// independent cursors. Keeping a reader alive does not keep the writer alive.
#[derive(Clone)]
pub struct SessionReader {
    session: SessionId,
    journal: Arc<dyn Journal>,
    objects: Arc<dyn ObjectStore>,
    live: Option<broadcast::WeakSender<Notice>>,
}

impl std::fmt::Debug for SessionReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionReader")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl Session {
    /// Reads the committed state and follows this writer's future commits
    /// and provider previews.
    #[must_use]
    pub fn reader(&self) -> SessionReader {
        SessionReader {
            session: self.id(),
            journal: self.env().journal.clone(),
            objects: self.env().store.clone(),
            live: Some(self.notices.downgrade()),
        }
    }
}

impl SessionReader {
    /// Opens the durable history without starting a writer.
    ///
    /// # Errors
    ///
    /// When the session is missing or its journal cannot be read.
    pub fn open(env: &SessionEnv, session: SessionId) -> Result<Self, ApiError> {
        let reader = Self {
            session,
            journal: env.journal.clone(),
            objects: env.store.clone(),
            live: None,
        };
        if reader.head()? == Seq::ZERO {
            return Err(ApiError::Missing(session));
        }
        Ok(reader)
    }

    /// The session this handle reads.
    #[must_use]
    pub const fn id(&self) -> SessionId {
        self.session
    }

    /// The complete reduced state at a single journal frontier, including
    /// context paths and revisions, scopes and attempts, and invocation records.
    ///
    /// # Errors
    ///
    /// When the journal cannot be read or reduced.
    pub fn state(&self) -> Result<SessionState, ApiError> {
        self.state_observing(|_| {})
    }

    /// Returns the effective session settings through the named event, inclusive.
    ///
    /// Uses the same recorded values as [`Session::settings`], including
    /// user overrides and the original parent task's permission ceiling.
    /// For layer sources and control state, call [`Self::state_at`] at the
    /// same position and inspect `config.applied()` and `controls`.
    ///
    /// # Errors
    ///
    /// When the position is unavailable or a required event or object
    /// cannot be read or interpreted.
    pub fn settings_at(
        &self,
        through: Seq,
    ) -> Result<crate::controls::SessionSettings, SettingsReadError> {
        let state = self.state_at(through)?;
        Ok(crate::controls::SessionSettings::recorded(
            &state,
            self.objects.as_ref(),
        )?)
    }

    /// Reconstructs the session through the named event, inclusive.
    ///
    /// Use a previously observed position, such as [`ContextPreview::as_of_seq`],
    /// to inspect the controls, scopes and invocations that existed at that
    /// point even after the writer has advanced. This never resumes the session.
    ///
    /// # Errors
    ///
    /// When `through` is zero, is unavailable or the prefix cannot be reduced.
    pub fn state_at(&self, through: Seq) -> Result<SessionState, ApiError> {
        if through == Seq::ZERO {
            return Err(self.unavailable(through));
        }
        Self::reduce(self.events(Seq::ZERO, through)?, |_| {})
    }

    /// Reads the journal in sequence order, excluding `after` and including
    /// `through`. Use [`Seq::ZERO`] to start before the first event.
    ///
    /// Includes durable facts with no corresponding [`ClientEvent`] and
    /// preserves unknown versions. Live previews are absent. Equal positions
    /// within the journal give an empty result.
    ///
    /// # Errors
    ///
    /// When the range is reversed, extends past the journal head, or a
    /// selected envelope cannot be read.
    pub fn events(&self, after: Seq, through: Seq) -> Result<Vec<RawEvent>, ApiError> {
        if after > through {
            return Err(ApiError::ReversedRange { after, through });
        }
        if through > self.head()? {
            return Err(self.unavailable(through));
        }
        if after == through {
            return Ok(Vec::new());
        }
        let rows = self
            .journal
            .read_events_through(&self.session, after, through)?;
        let mut position = after;
        for row in &rows {
            let expected = position.next().ok_or_else(|| self.unavailable(through))?;
            if expected != row.seq || row.session_id != self.session || row.seq > through {
                return Err(self.unavailable(expected));
            }
            position = expected;
        }
        if position != through {
            return Err(self.unavailable(through));
        }
        Ok(rows)
    }

    /// Returns durable client events in journal order, excluding `after`
    /// and including `through`. Use [`Seq::ZERO`] to start at the beginning.
    ///
    /// This is the durable projection used by [`Self::subscribe`], without
    /// live previews or waiting for more events. Positions are journal
    /// sequences. Even a nonempty range can have no client events. Use
    /// [`Self::events`] to read the underlying facts.
    ///
    /// # Errors
    ///
    /// When the range is reversed or extends past the head, the required
    /// history cannot be reduced, or a selected event cannot be materialized.
    pub fn transcript(&self, after: Seq, through: Seq) -> Result<Vec<ClientEvent>, ApiError> {
        if after >= through {
            // Validate even an empty interval without replaying any history.
            self.events(after, through)?;
            return Ok(Vec::new());
        }
        let mut state = SessionState::default();
        let mut origins = ScopeTextOrigins::default();
        let mut events = Vec::new();
        // A settlement can refer to an operation started before the cursor (#672).
        // Reduce the prefix without projecting those earlier objects.
        for row in self.events(Seq::ZERO, through)? {
            let visible = row.seq > after;
            if let Some(event) = transcript::project(
                self.objects.as_ref(),
                &mut state,
                &mut origins,
                row,
                visible,
            )? {
                events.push(event);
            }
        }
        Ok(events)
    }

    fn unavailable(&self, through: Seq) -> ApiError {
        ApiError::Unavailable {
            session: self.session,
            through,
        }
    }

    fn state_observing(&self, observe: impl FnMut(&AnyEvent)) -> Result<SessionState, ApiError> {
        Self::reduce(self.journal.read_events(&self.session, Seq::ZERO)?, observe)
    }

    fn reduce(
        rows: Vec<RawEvent>,
        mut observe: impl FnMut(&AnyEvent),
    ) -> Result<SessionState, ApiError> {
        let mut state = SessionState::default();
        for row in rows {
            let event = AnyEvent::from_raw(row)?;
            state.apply(&event)?;
            observe(&event);
        }
        Ok(state)
    }

    /// Reads an immutable object referenced by the state, including exact
    /// request bytes, context items, scope goals, or invocation output.
    ///
    /// # Errors
    ///
    /// When the object is missing or corrupt.
    pub fn object(&self, reference: ObjectRef) -> Result<Object, ApiError> {
        Ok(self.objects.get(reference.as_digest())?)
    }

    /// The last committed journal sequence number.
    ///
    /// # Errors
    ///
    /// When the journal cannot be read.
    pub fn head(&self) -> Result<Seq, ApiError> {
        Ok(self.journal.head(&self.session)?)
    }

    /// Replays durable client events strictly after `after`, then (on a
    /// live reader) follows the writer. A slow subscriber recovers from
    /// the journal. Previews are live only. The stream ends when the writer
    /// closes and all remaining durable events have been delivered.
    ///
    /// # Errors
    ///
    /// When the initial frontier or a subsequent journal fact cannot be read.
    pub fn subscribe(
        &self,
        after: Seq,
    ) -> Result<BoxStream<'static, Result<ClientEvent, ApiError>>, ApiError> {
        Ok(self
            .subscribe_frames(after)?
            .filter_map(|frame| async move {
                match frame {
                    Ok(CursorUpdate::Event(event)) => Some(Ok(*event)),
                    Ok(CursorUpdate::PreviewGap) => None,
                    Err(error) => Some(Err(error)),
                }
            })
            .boxed())
    }

    fn subscribe_frames(
        &self,
        after: Seq,
    ) -> Result<BoxStream<'static, Result<CursorUpdate, ApiError>>, ApiError> {
        let live = self
            .live
            .as_ref()
            .and_then(broadcast::WeakSender::upgrade)
            .map(|tx| tx.subscribe());
        // Install the receiver before taking the snapshot so an append
        // concurrent with subscription cannot fall between these operations.
        let target = self.head()?;
        let cursor = Cursor {
            reader: self.clone(),
            live,
            after,
            target,
            state: SessionState::default(),
            origins: ScopeTextOrigins::default(),
            rows: VecDeque::new(),
        };
        Ok(stream::try_unfold(cursor, |mut cursor| async move {
            Ok(cursor.next().await?.map(|event| (event, cursor)))
        })
        .boxed())
    }
}

enum CursorUpdate {
    Event(Box<ClientEvent>),
    PreviewGap,
}

struct Cursor {
    reader: SessionReader,
    live: Option<broadcast::Receiver<Notice>>,
    after: Seq,
    target: Seq,
    state: SessionState,
    origins: ScopeTextOrigins,
    rows: VecDeque<RawEvent>,
}

impl Cursor {
    async fn next(&mut self) -> Result<Option<CursorUpdate>, ApiError> {
        loop {
            let seq = self.state.applied_through_seq.unwrap_or(Seq::ZERO);
            if seq < self.target {
                if self.rows.is_empty() {
                    self.rows = self
                        .reader
                        .journal
                        .read_events(&self.reader.session, seq)?
                        .into();
                }
                let row = self
                    .rows
                    .pop_front()
                    .ok_or(ApiError::Missing(self.reader.session))?;
                let visible = row.seq > self.after;
                if let Some(event) = transcript::project(
                    self.reader.objects.as_ref(),
                    &mut self.state,
                    &mut self.origins,
                    row,
                    visible,
                )? {
                    return Ok(Some(CursorUpdate::Event(Box::new(event))));
                }
                continue;
            }
            let Some(live) = &mut self.live else {
                return Ok(None);
            };
            match live.recv().await {
                Ok(Notice::Committed(head)) => self.target = self.target.max(head),
                Ok(Notice::Preview { at, event }) if at >= self.target && at >= self.after => {
                    return Ok(Some(CursorUpdate::Event(Box::new((*event).clone()))));
                }
                Ok(Notice::Preview { .. }) => return Ok(Some(CursorUpdate::PreviewGap)),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    *live = live.resubscribe();
                    self.target = self.reader.head()?;
                    return Ok(Some(CursorUpdate::PreviewGap));
                }
                Err(broadcast::error::RecvError::Closed) => {
                    self.live = None;
                    self.target = self.reader.head()?;
                }
            }
        }
    }
}

/// Panics in a debug build when called on an async worker, where blocking
/// store, file-lock and fsync work must not run. A blocking thread and a
/// thread outside any runtime pass. Release builds skip the check.
pub(crate) fn assert_blocking_allowed() {
    #[cfg(debug_assertions)]
    {
        // Dropping a runtime panics where blocking is not allowed. reqwest's
        // blocking client checks the same way.
        #[expect(
            clippy::expect_used,
            reason = "a current-thread runtime with no I/O or time driver opens no OS resources, so building it does not fail"
        )]
        let probe = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("build a runtime to probe the current thread");
        let dropped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(probe)));
        assert!(
            dropped.is_ok(),
            "blocking store work ran on an async worker; run it in spawn_blocking"
        );
    }
}

mod approvals;
mod engine;
pub use engine::{
    ChildLimits, ChildResult, ChildRole, ChildSession, ChildStatus, Engine, EngineBuilder,
    SessionHandle,
};
pub(crate) use engine::{apply_child_profile, child_permission_ceiling, recorded_child_ceiling};

#[cfg(test)]
mod blocking_tests {
    #[test]
    fn a_thread_outside_any_runtime_may_block() {
        super::assert_blocking_allowed();
    }

    #[tokio::test]
    async fn a_blocking_thread_may_block() {
        tokio::task::spawn_blocking(super::assert_blocking_allowed)
            .await
            .unwrap();
    }

    #[cfg(debug_assertions)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn an_async_worker_may_not_block() {
        let check = tokio::spawn(async { super::assert_blocking_allowed() });
        let panic = check.await.unwrap_err().into_panic();
        assert_eq!(
            panic.downcast_ref::<&str>(),
            Some(&"blocking store work ran on an async worker; run it in spawn_blocking")
        );
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;
    use verona_model::id::{IdGen, SequentialIdGen};
    use verona_protocol::event::{Ephemeral, EphemeralEvent};
    use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};

    #[tokio::test]
    async fn a_lagged_reader_reports_a_gap_before_any_later_text_delta() {
        let ids = SequentialIdGen::new();
        let session = ids.next_id();
        let invocation = ids.next_id();
        let (tx, _) = broadcast::channel(2);
        let reader = SessionReader {
            session,
            journal: Arc::new(SqliteJournal::open_in_memory().unwrap()),
            objects: Arc::new(MemoryObjectStore::new()),
            live: Some(tx.downgrade()),
        };
        let send = |text: &str| {
            tx.send(Notice::Preview {
                at: Seq::ZERO,
                event: Arc::new(ClientEvent::Ephemeral(EphemeralEvent::new(
                    session,
                    Ephemeral::TextDelta {
                        invocation,
                        index: verona_types::BlockIndex::FIRST,
                        text: text.into(),
                    },
                ))),
            })
            .unwrap();
        };
        let mut frames = reader.subscribe_frames(Seq::ZERO).unwrap();
        send("first");
        assert!(matches!(
            frames.next().await,
            Some(Ok(CursorUpdate::Event(_)))
        ));
        for text in ["missed", "also missed", "later"] {
            send(text);
        }
        assert!(matches!(
            frames.next().await,
            Some(Ok(CursorUpdate::PreviewGap))
        ));
        send("after the gap");
        let Some(Ok(CursorUpdate::Event(event))) = frames.next().await else {
            panic!("expected a later preview");
        };
        assert!(matches!(*event,ClientEvent::Ephemeral(frame)
            if matches!(&frame.event, Ephemeral::TextDelta {text,..} if text=="after the gap")));
    }
}
