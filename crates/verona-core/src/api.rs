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
//! check skips it.
//!
//! A [`SessionReader`] reads the journal a bounded batch of events at a time.
//! [`SessionReader::subscribe`] does so on the blocking pool. The other reads
//! block the thread that calls them, so async code runs them through
//! [`SessionReader::offload`]. Debug builds check every replay.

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
pub use crate::scheduler::{HistoricalResult, InspectionError};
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
    /// The runtime is shutting down and dropped a read it had not started.
    #[error("the session read did not finish")]
    Unfinished(#[source] tokio::task::JoinError),
}

impl From<blocking::Unfinished> for ApiError {
    fn from(error: blocking::Unfinished) -> Self {
        Self::Unfinished(error.source)
    }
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
///
/// Every read but [`Self::subscribe`] blocks the calling thread while it uses
/// the store. From async code, run it through [`Self::offload`].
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
            journal: Arc::clone(&self.env().journal),
            objects: Arc::clone(&self.env().store),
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
            journal: Arc::clone(&env.journal),
            objects: Arc::clone(&env.store),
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

    /// Runs `read` with this reader on a blocking thread, under the caller's
    /// tracing subscriber and span. Use it for every read from async code: a
    /// replay takes as long as the session is, and even a short read can wait
    /// for a commit in progress. If the caller stops waiting, the read still
    /// finishes and its result is dropped. A panic in `read` resumes in the
    /// caller.
    ///
    /// ```
    /// # use verona_core::api::{ApiError, SessionReader};
    /// # async fn show(reader: &SessionReader) -> Result<(), ApiError> {
    /// let state = reader.offload(SessionReader::state).await?;
    /// println!("{} invocations", state.invocations.records().count());
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Panics
    ///
    /// Outside a Tokio runtime.
    ///
    /// # Errors
    ///
    /// The error of `read`, or [`ApiError::Unfinished`] when the runtime is
    /// shutting down.
    pub async fn offload<T, E>(
        &self,
        read: impl FnOnce(&Self) -> Result<T, E> + Send + 'static,
    ) -> Result<T, E>
    where
        T: Send + 'static,
        E: From<ApiError> + Send + 'static,
    {
        let reader = self.clone();
        blocking::run("the session read", move || read(&reader))
            .await
            .map_err(ApiError::from)?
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
        if through == Seq::ZERO || through > self.head()? {
            return Err(self.unavailable(through));
        }
        self.reduce(through, |_| {})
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
        self.check_range(after, through)?;
        let mut rows = Vec::new();
        self.scan(after, through, |row| {
            rows.push(row);
            Ok(())
        })?;
        Ok(rows)
    }

    fn check_range(&self, after: Seq, through: Seq) -> Result<(), ApiError> {
        if after > through {
            return Err(ApiError::ReversedRange { after, through });
        }
        if through > self.head()? {
            return Err(self.unavailable(through));
        }
        Ok(())
    }

    /// Passes the events in `(after, through]` to `each`, in order. It reads
    /// at most [`BATCH`] of them at a time, so a long history is never in
    /// memory at once, and the writer can commit between two reads.
    fn scan(
        &self,
        after: Seq,
        through: Seq,
        mut each: impl FnMut(RawEvent) -> Result<(), ApiError>,
    ) -> Result<(), ApiError> {
        assert_blocking_allowed();
        let mut position = after;
        while position < through {
            let end = batch_end(position, through);
            for row in self
                .journal
                .read_events_through(&self.session, position, end)?
            {
                let expected = position.next().ok_or_else(|| self.unavailable(through))?;
                if expected != row.seq || row.session_id != self.session || row.seq > end {
                    return Err(self.unavailable(expected));
                }
                position = expected;
                each(row)?;
            }
            if position != end {
                return Err(self.unavailable(end));
            }
        }
        Ok(())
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
        // Validate even an empty interval without replaying any history.
        self.check_range(after, through)?;
        if after == through {
            return Ok(Vec::new());
        }
        let mut state = SessionState::default();
        let mut origins = ScopeTextOrigins::default();
        let mut events = Vec::new();
        // A settlement can refer to an operation started before the cursor (#672).
        // Reduce the prefix without projecting those earlier objects.
        self.scan(Seq::ZERO, through, |row| {
            let visible = row.seq > after;
            let event = transcript::project(
                self.objects.as_ref(),
                &mut state,
                &mut origins,
                row,
                visible,
            )?;
            events.extend(event);
            Ok(())
        })?;
        Ok(events)
    }

    fn unavailable(&self, through: Seq) -> ApiError {
        ApiError::Unavailable {
            session: self.session,
            through,
        }
    }

    fn state_observing(&self, observe: impl FnMut(&AnyEvent)) -> Result<SessionState, ApiError> {
        self.reduce(self.head()?, observe)
    }

    fn reduce(
        &self,
        through: Seq,
        mut observe: impl FnMut(&AnyEvent),
    ) -> Result<SessionState, ApiError> {
        let mut state = SessionState::default();
        self.scan(Seq::ZERO, through, |row| {
            let event = AnyEvent::from_raw(row)?;
            state.apply(&event)?;
            observe(&event);
            Ok(())
        })?;
        Ok(state)
    }

    /// Present a prior checked result without launching a tool, reading its
    /// original inputs, or changing the session. Decide access for the caller
    /// in this session before any historical lookup. A tool or object name
    /// supplied by a model cannot serve as authorization.
    ///
    /// `selector` must accept the recorded success contract. It may select a
    /// different renderer. Use [`Self::invocation_at`] for the original bytes
    /// and [`Self::offload`] to perform either read from async code.
    ///
    /// # Errors
    ///
    /// Returns a refusal, a missing or incompatible result, or a storage error.
    pub fn inspect_result(
        &self,
        operation: OperationId,
        selector: crate::prepare::views::ResultView<'_>,
        scheduler: &crate::scheduler::SchedulerConfig,
        authorize: impl FnOnce(SessionId, OperationId) -> bool,
    ) -> Result<HistoricalResult, InspectionError> {
        if !authorize(self.session, operation) {
            return Err(InspectionError::Refused);
        }
        crate::scheduler::historical(
            self,
            Arc::clone(&self.objects),
            operation,
            selector,
            scheduler,
        )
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
    /// The subscription follows the writer from the first poll of this
    /// future. An event committed or previewed after it resolves is in the
    /// stream. Both the future and the stream read the store on the blocking
    /// pool, so poll them inside a Tokio runtime.
    ///
    /// # Errors
    ///
    /// When the initial frontier or a subsequent journal fact cannot be read.
    pub async fn subscribe(
        &self,
        after: Seq,
    ) -> Result<BoxStream<'static, Result<ClientEvent, ApiError>>, ApiError> {
        Ok(self
            .subscribe_frames(after)
            .await?
            .filter_map(|frame| async move {
                match frame {
                    Ok(CursorUpdate::Event(event)) => Some(Ok(*event)),
                    Ok(CursorUpdate::PreviewGap) => None,
                    Err(error) => Some(Err(error)),
                }
            })
            .boxed())
    }

    async fn subscribe_frames(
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
        let target = self.offload(Self::head).await?;
        let cursor = Cursor {
            live,
            target,
            replay: Box::new(Replay {
                reader: self.clone(),
                after,
                state: SessionState::default(),
                origins: ScopeTextOrigins::default(),
            }),
            ready: VecDeque::new(),
        };
        Ok(stream::try_unfold(cursor, Cursor::next).boxed())
    }
}

/// The most journal events that a replay or a subscription reads at a time.
/// It bounds what one read holds in memory and how long it keeps the
/// session's connection, not what the caller receives.
const BATCH: u64 = 256;

/// Where a batch that starts after `position` ends, on the way to `through`.
fn batch_end(position: Seq, through: Seq) -> Seq {
    through.min(Seq::new(position.get().saturating_add(BATCH)))
}

enum CursorUpdate {
    Event(Box<ClientEvent>),
    PreviewGap,
}

struct Cursor {
    live: Option<broadcast::Receiver<Notice>>,
    target: Seq,
    replay: Box<Replay>,
    /// The projected events of the last batch, in journal order.
    ready: VecDeque<Result<ClientEvent, ApiError>>,
}

impl Cursor {
    /// Delivers every durable event up to the target before it looks at the
    /// writer's next notice.
    async fn next(mut self) -> Result<Option<(CursorUpdate, Self)>, ApiError> {
        loop {
            if let Some(event) = self.ready.pop_front() {
                return Ok(Some((CursorUpdate::Event(Box::new(event?)), self)));
            }
            if self.replay.position() < self.target {
                let (mut replay, target) = (self.replay, self.target);
                (self.replay, self.ready) = blocking::run("the session read", move || {
                    let ready = replay.batch(target);
                    (replay, ready)
                })
                .await?;
                continue;
            }
            let Some(live) = &mut self.live else {
                return Ok(None);
            };
            match live.recv().await {
                Ok(Notice::Committed(head)) => self.target = self.target.max(head),
                Ok(Notice::Preview { at, event })
                    if at >= self.target && at >= self.replay.after =>
                {
                    let event = CursorUpdate::Event(Box::new((*event).clone()));
                    return Ok(Some((event, self)));
                }
                Ok(Notice::Preview { .. }) => return Ok(Some((CursorUpdate::PreviewGap, self))),
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    *live = live.resubscribe();
                    self.target = self.replay.reader.offload(SessionReader::head).await?;
                    return Ok(Some((CursorUpdate::PreviewGap, self)));
                }
                Err(broadcast::error::RecvError::Closed) => {
                    self.live = None;
                    self.target = self.replay.reader.offload(SessionReader::head).await?;
                }
            }
        }
    }
}

/// The history that a subscription has reduced so far. Its reads block, so
/// [`Cursor`] lends it to a blocking thread for each batch.
struct Replay {
    reader: SessionReader,
    after: Seq,
    state: SessionState,
    origins: ScopeTextOrigins,
}

impl Replay {
    fn position(&self) -> Seq {
        self.state.applied_through_seq.unwrap_or(Seq::ZERO)
    }

    /// Reduces the next events, at most [`BATCH`] and none past `target`,
    /// and returns the client events among them. An error is the last item,
    /// after every event before the one that failed.
    fn batch(&mut self, target: Seq) -> VecDeque<Result<ClientEvent, ApiError>> {
        let position = self.position();
        let end = batch_end(position, target);
        let mut ready = VecDeque::new();
        let read = self.reader.scan(position, end, |row| {
            let visible = row.seq > self.after;
            let event = transcript::project(
                self.reader.objects.as_ref(),
                &mut self.state,
                &mut self.origins,
                row,
                visible,
            )?;
            ready.extend(event.map(Ok));
            Ok(())
        });
        ready.extend(read.err().map(Err));
        ready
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
    NewSession, SessionHandle,
};
pub(crate) use engine::{
    apply_child_profile, blocking, child_permission_ceiling, child_policy, recorded_child_ceiling,
};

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
    #[expect(
        clippy::disallowed_methods,
        reason = "the test awaits the task and reads its panic"
    )]
    async fn an_async_worker_may_not_block() {
        let check = tokio::spawn(async { super::assert_blocking_allowed() });
        let panic = check.await.unwrap_err().into_panic();
        assert_eq!(
            panic.downcast_ref::<&str>(),
            Some(&"blocking store work ran on an async worker; run it in spawn_blocking")
        );
    }

    #[cfg(debug_assertions)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test awaits each task and reads its panic"
    )]
    async fn a_replay_may_not_run_on_an_async_worker() {
        use super::*;
        use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};

        type Replay = fn(&SessionReader) -> Result<(), ApiError>;
        let journal = Arc::new(SqliteJournal::open_in_memory().unwrap());
        let env = SessionEnv::new(journal, Arc::new(MemoryObjectStore::new()));
        let session = Session::create(env).unwrap();
        let replays: [Replay; 5] = [
            |reader| reader.state().map(drop),
            |reader| reader.state_at(Seq::new(1)).map(drop),
            |reader| reader.events(Seq::ZERO, Seq::new(1)).map(drop),
            |reader| reader.transcript(Seq::ZERO, Seq::new(1)).map(drop),
            |reader| reader.usage().map(drop),
        ];
        for replay in replays {
            let reader = session.reader();
            reader.offload(replay).await.unwrap();
            let check = tokio::spawn(async move { replay(&reader) });
            let panic = check.await.unwrap_err().into_panic();
            assert_eq!(
                panic.downcast_ref::<&str>(),
                Some(&"blocking store work ran on an async worker; run it in spawn_blocking")
            );
        }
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
        let mut frames = reader.subscribe_frames(Seq::ZERO).await.unwrap();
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

#[cfg(test)]
mod subscription_tests {
    use std::{
        sync::{Mutex, mpsc},
        time::Duration,
    };

    use super::*;
    use crate::session::EventDraft;
    use futures::TryStreamExt;
    use verona_model::{id::SequentialIdGen, session::SessionResumed};
    use verona_protocol::{
        command::Control,
        event::{Ephemeral, EphemeralEvent},
    };
    use verona_store::{
        journal::{Appended, NewEvent, SqliteJournal, StoredEvent, WithinAppend},
        objects::MemoryObjectStore,
    };

    /// A journal that records the range of each bounded read. A read waits
    /// while the test holds it.
    struct Observed {
        inner: SqliteJournal,
        ranges: Mutex<Vec<(Seq, Seq)>>,
        held: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl Journal for Observed {
        fn head(&self, session: &SessionId) -> Result<Seq, JournalError> {
            self.inner.head(session)
        }

        fn read(&self, session: &SessionId, after: Seq) -> Result<Vec<StoredEvent>, JournalError> {
            self.inner.read(session, after)
        }

        #[expect(
            clippy::unwrap_in_result,
            reason = "a test double fails the test instead of returning an error to the code under test"
        )]
        fn read_events_through(
            &self,
            session: &SessionId,
            after: Seq,
            through: Seq,
        ) -> Result<Vec<RawEvent>, JournalError> {
            let held = self.held.lock().expect("the held read").take();
            if let Some(held) = held {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "a sender that is gone and a wait that is over both release the read"
                )]
                let _ = held.recv_timeout(Duration::from_secs(10));
            }
            self.ranges
                .lock()
                .expect("the ranges")
                .push((after, through));
            self.inner.read_events_through(session, after, through)
        }

        fn append_with(
            &self,
            session: &SessionId,
            expected_head: Seq,
            events: &[NewEvent],
            within: &mut WithinAppend<'_>,
        ) -> Result<Appended, JournalError> {
            self.inner
                .append_with(session, expected_head, events, within)
        }
    }

    /// A session whose journal holds its creation and `resumes` more events.
    fn session(resumes: usize) -> (Arc<Observed>, Session) {
        let journal = Arc::new(Observed {
            inner: SqliteJournal::open_in_memory().unwrap(),
            ranges: Mutex::default(),
            held: Mutex::default(),
        });
        let env = SessionEnv::new(
            Arc::<Observed>::clone(&journal),
            Arc::new(MemoryObjectStore::new()),
        )
        .with_ids(Arc::new(SequentialIdGen::new()));
        let mut session = Session::create(env).unwrap();
        resume(&mut session, resumes);
        (journal, session)
    }

    fn resume(session: &mut Session, times: usize) {
        let drafts = (0..times)
            .map(|_| {
                EventDraft::new(
                    session.next_id(),
                    ActorRef::Harness,
                    Payload::SessionResumed(SessionResumed {}),
                )
            })
            .collect();
        session.commit(drafts).unwrap();
    }

    fn preview(session: &Session, text: &str) {
        let event = Ephemeral::TextDelta {
            invocation: session.next_id(),
            index: verona_types::BlockIndex::FIRST,
            text: text.into(),
        };
        let notice = Notice::Preview {
            at: session.head(),
            event: Arc::new(EphemeralEvent::new(session.id(), event).into()),
        };
        session.notices.send(notice).unwrap();
    }

    #[tokio::test]
    async fn a_long_history_is_read_in_bounded_batches() {
        let (journal, session) = session(600);
        let reader = session.reader();
        drop(session);
        let after = Seq::new(300);
        let events: Vec<_> = reader
            .subscribe(after)
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        let seen: Vec<_> = events
            .iter()
            .map(|event| event.seq().unwrap().get())
            .collect();
        assert_eq!(seen, (301..=601).collect::<Vec<_>>());
        let batches = [(0, 256), (256, 512), (512, 601)]
            .map(|(after, through)| (Seq::new(after), Seq::new(through)));
        assert_eq!(
            std::mem::take(&mut *journal.ranges.lock().unwrap()),
            batches
        );
        let state = reader.offload(SessionReader::state).await.unwrap();
        assert_eq!(state.applied_through_seq, Some(Seq::new(601)));
        assert_eq!(*journal.ranges.lock().unwrap(), batches);
    }

    #[tokio::test]
    async fn the_events_before_an_unreadable_one_arrive_before_its_error() {
        let (journal, mut session) = session(1);
        session
            .set_control(Control::Role {
                role: "lost".into(),
            })
            .unwrap();
        // The same journal without the object that records the control.
        let env = SessionEnv::new(journal, Arc::new(MemoryObjectStore::new()));
        let reader = SessionReader {
            objects: Arc::clone(&env.store),
            live: None,
            ..session.reader()
        };
        let mut events = reader.subscribe(Seq::ZERO).await.unwrap();
        for kind in ["session_started", "session_resumed"] {
            assert_eq!(events.next().await.unwrap().unwrap().kind(), kind);
        }
        assert!(matches!(
            events.next().await,
            Some(Err(ApiError::Object(ObjectError::NotFound(_))))
        ));
        assert!(events.next().await.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test awaits the subscriber, and the other task only sends to it"
    )]
    async fn a_batch_that_waits_leaves_the_worker_free_and_keeps_the_order() {
        let (journal, mut session) = session(1);
        let (release, held) = mpsc::channel();
        *journal.held.lock().unwrap() = Some(held);
        let events = session.reader().subscribe(Seq::ZERO).await.unwrap();
        // The subscriber runs on the only worker, and its first read waits.
        let events = tokio::spawn(events.try_collect::<Vec<_>>());
        while journal.held.lock().unwrap().is_some() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let (free, ran) = mpsc::channel();
        tokio::spawn(async move { free.send(()) });
        ran.recv_timeout(Duration::from_secs(5))
            .expect("a waiting read held the only worker");
        // The writer goes on. The subscriber gets all of it in this order.
        preview(&session, "before the commit");
        resume(&mut session, 1);
        preview(&session, "after the commit");
        drop(session);
        release.send(()).unwrap();
        let seen: Vec<_> = events
            .await
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|event| match event {
                ClientEvent::Durable(event) => event.seq.to_string(),
                ClientEvent::Ephemeral(EphemeralEvent {
                    event: Ephemeral::TextDelta { text, .. },
                    ..
                }) => text,
                other => panic!("unexpected event {other:?}"),
            })
            .collect();
        assert_eq!(
            seen,
            ["1", "2", "before the commit", "3", "after the commit"]
        );
    }
}
