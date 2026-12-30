//! The agent loop on the journal: one head and one active invocation per
//! session (spec 13, 14.1).
//!
//! Owned by #105: Loop state machine.
//!
//! [`AgentLoop::run`] drives one session from its current context until the
//! model ends its turn. Each step moves the loop through its [`LoopState`]s:
//!
//! 1. **Preparing.** Select the live path, lower it, and freeze the input
//!    ([`crate::prepare`]). Commit `invocation.prepared` and, before anything
//!    is sent, `invocation.dispatched` with the intent to dispatch
//!    (spec 13.1).
//! 2. **Streaming.** Send the lowered request and rebuild the response from
//!    the provider's events.
//! 3. **Committing.** Store the response and commit `invocation.completed`
//!    with it. In the same append, a transition adds the model's output as
//!    one content entry, attached to its invocation: the entry's source is
//!    the invocation, and the transition expects the revision the input was
//!    prepared from (spec 14.3). A failed stream commits `invocation.failed`
//!    instead, and the loop stops with the error.
//! 4. **Running operations.** Each tool call in the output becomes an
//!    operation (spec 12.2): `operation.requested` and `operation.started`,
//!    then the tool runs, then `operation.completed` or `operation.failed`
//!    together with a transition that appends the result entry. The call's
//!    entry and its results share a protocol group, so no later cut can
//!    divide them (spec 4.4). The scheduler checks permissions and runs
//!    adjacent reads together. Results are committed in call order.
//!
//! Then the loop prepares the next invocation. It stops when the model ends
//! its turn, when the model stops for another reason, or when the iteration
//! guard is reached ([`LoopConfig::max_iterations`]). Whatever stops it, it
//! returns to [`LoopState::Idle`].
//!
//! # Every change is a journal event
//!
//! The loop holds no state of its own that a replay would lose. Everything
//! it does is an event committed through [`Session::commit`]: applied by the
//! reducer and appended with an expected-head check. When another writer has
//! moved the journal's head, the commit fails and the loop returns
//! [`LoopError::Session`] with [`SessionError::HeadMoved`]. It does not retry
//! or reread on its own: [`LoopError::is_head_conflict`] tells the caller,
//! who can [`Session::catch_up`] and run again.
//!
//! Scoped preparation measures the resolved request with its finishing
//! notice (#621). A retry sends the same frozen bytes, unless they offer
//! hosted web search that is no longer allowed. A fallback selects a new
//! model and measures again before dispatch.

mod catalog;
mod client_error;
#[cfg(unix)]
mod login;

use std::num::NonZeroUsize;
use std::sync::Arc;

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use verona_config::load::Config;
use verona_content::block::{ContentBlock, ImageBlock, MediaSource, ToolCallBlock};
use verona_content::item::Item;
use verona_context::cache::CachePlan;
use verona_hooks::HandlerName;
use verona_model::apply::Payload;
use verona_model::entry::EntryBody;
use verona_model::event::Attribution;
use verona_model::id::{AttemptId, InvocationId, OperationId, ProtocolGroupId};
use verona_model::invocation::{
    DispatchStatus, InvocationInput, InvocationProgress, InvocationProgressed,
};
use verona_model::pressure::{PressureMeasured, PressureTier};
use verona_model::refs::{ActorRef, EventRef, SourceRef};
use verona_model::state::SessionState;
use verona_model::transition::{Append, NewEntry, TransitionError, append};
use verona_protocol::event::{ClientEvent, ErrorInfo, ErrorKind, InvocationOutcome};
use verona_provider::adapter::{Credentials, LoweredRequest, ProviderAdapter, WireDialect};
use verona_provider::error::{DATA_RETENTION_REQUIRED, EventSequenceError, ProviderError};
use verona_provider::event::{DecodedResponse, ProviderEvent, ResponseAccumulator, StopReason};
use verona_roles::prefs::DataPolicy;
use verona_roles::resolve::Resolution;
use verona_tokens::endpoint::InputEstimate;
use verona_tools::context::EnvironmentHandle;
use verona_tools::registry::ToolRegistry;
use verona_tools::result::{ToolContent, ToolResult};
use verona_types::BuiltinTool;

use crate::controls::{SessionSettings, SettingsError, read_object};
use crate::interrupt::{RunInput, Waited};
use crate::prepare::{
    CachePlacement, MaterializeError, ModelConfig, PrepareError, PrepareInput, PreparedInvocation,
    RequestPreamble, build_request, freeze_selection,
};
use crate::roles::{RecordedResolution, RoleError, RoleProvider, RoleProviders, model_config};
use crate::scheduler::{Offer, ScheduleError, SchedulerConfig, Sent, ToolChange};
use crate::session::{EventDraft, Session, SessionError};
use crate::stream::{self, InvocationEvents};
use crate::structured::{OutputContract, OutputError};
use verona_tools::validate::{CompiledSchema, SchemaCache};
use verona_tools_patch::selection::EditStyle;

/// The frozen intent being sent, including the tool or compaction policy
/// that owns any auxiliary response. A role alone cannot identify its audience.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Dispatch {
    pub(crate) invocation: InvocationId,
    pub(crate) operation: Option<OperationId>,
    compaction: bool,
    pub(crate) intent: EventRef,
    pub(crate) deadline: ToolDeadline,
}

/// The same monotonic deadline bounds all waits owned by one tool,
/// including provider retries. Ordinary model dispatches have no tool timer.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ToolDeadline(Option<tokio::time::Instant>);

impl ToolDeadline {
    pub(crate) fn new(start: tokio::time::Instant, limit: std::time::Duration) -> Self {
        Self(start.checked_add(limit))
    }

    pub(crate) fn elapsed(self) -> bool {
        self.0.is_some_and(|at| tokio::time::Instant::now() >= at)
    }

    pub(crate) async fn wait<T>(self, work: impl Future<Output = T>) -> Option<T> {
        let Some(at) = self.0 else {
            return Some(work.await);
        };
        if self.elapsed() {
            return None;
        }
        tokio::time::timeout_at(at, work).await.ok()
    }
}

/// Where the loop is (#105).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, verona_log::Loggable)]
pub enum LoopState {
    /// Not running. Waiting for input or for [`AgentLoop::run`].
    #[default]
    Idle,
    /// Selecting the context, lowering it, and freezing the input.
    Preparing,
    /// Waiting on the model's response.
    Streaming,
    /// Running the operations the model asked for.
    RunningOperations,
    /// Recording the model's output, or its failure.
    Committing,
}

/// The default iteration guard: how many invocations one run may make.
pub const DEFAULT_MAX_ITERATIONS: NonZeroUsize = match NonZeroUsize::new(50) {
    Some(max) => max,
    None => NonZeroUsize::MIN,
};

/// How the loop runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopConfig {
    /// The request parameters for every invocation.
    pub model: ModelConfig,
    /// The iteration guard: the most invocations one [`AgentLoop::run`]
    /// makes before it stops.
    pub max_iterations: NonZeroUsize,
    /// The JSON Schema and correction budget for final responses (#259).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_contract: Option<OutputContract>,
}

impl LoopConfig {
    /// A configuration for `model` with the default iteration guard.
    #[must_use]
    pub const fn new(model: ModelConfig) -> Self {
        Self {
            model,
            max_iterations: DEFAULT_MAX_ITERATIONS,
            output_contract: None,
        }
    }

    /// Require a validated JSON value at the end of each turn.
    #[must_use]
    pub fn with_output_contract(mut self, contract: OutputContract) -> Self {
        self.output_contract = Some(contract);
        self
    }

    /// The same configuration with another iteration guard.
    #[must_use]
    pub const fn with_max_iterations(mut self, max_iterations: NonZeroUsize) -> Self {
        self.max_iterations = max_iterations;
        self
    }
}

/// What the loop runs against, besides the session.
#[derive(Clone)]
pub struct LoopSetup {
    /// The provider adapter that lowers and sends requests.
    pub adapter: Arc<dyn ProviderAdapter>,
    /// The credentials for every request. Never recorded (spec 3.6).
    pub credentials: Credentials,
    /// The tools the model can call.
    pub tools: Arc<ToolRegistry>,
    /// The epoch's preamble. A session with no epoch starts its first with
    /// this preamble.
    pub preamble: RequestPreamble,
    /// The execution environment every tool call gets, through its
    /// [`ToolContext`](verona_tools::context::ToolContext). Tools that touch files or run commands read it.
    pub environment: Option<EnvironmentHandle>,
    /// How the loop runs.
    pub config: LoopConfig,
}

impl std::fmt::Debug for LoopSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoopSetup")
            .field("adapter", &self.adapter)
            .field("tools", &self.tools)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// Why a run stopped without an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopStop {
    /// The model ended its turn, or generated a stop sequence, with a final
    /// answer.
    EndTurn,
    /// The client interrupted this run. Any accepted calls have results.
    Interrupted,
    /// The model stopped for another reason, such as its output limit or a
    /// refusal, and made no tool call. It never holds a reason that ends the
    /// turn ([`StopReason::ends_turn`]): those return [`Self::EndTurn`].
    Stopped(StopReason),
    /// The iteration guard was reached. The context is still valid: every
    /// tool call made has its result.
    IterationLimit,
    /// A configured session or scope budget stopped further work.
    BudgetLimit(crate::budgets::BudgetStop),
}

/// What one [`AgentLoop::run`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    /// Why it stopped.
    pub stop: LoopStop,
    /// The invocations it made, in order.
    pub invocations: Vec<InvocationId>,
    /// The operations it ran, in order.
    pub operations: Vec<OperationId>,
    /// The validated final result when this run completed under an output contract.
    pub structured_output: Option<serde_json::Value>,
}

/// Why a run stopped with an error. The loop is idle again.
#[derive(Debug, thiserror::Error)]
pub enum LoopError {
    /// The requested hook lifecycle change conflicts with the session state.
    #[error("cannot change the session lifecycle: {0}")]
    HookLifecycle(&'static str),
    /// A previous shutdown did not record this handler's outcome.
    #[error(
        "end handler {handler} has an unknown outcome for {operation_id:?}. Verify the effect and call reconcile_end_handler"
    )]
    InterruptedEndHandler {
        /// The operation to reconcile.
        operation_id: OperationId,
        /// The registered handler that was interrupted.
        handler: HandlerName,
    },
    /// The context cannot be compacted into a valid, fitting continuation.
    /// Clients read the reason, so it holds fixed words only.
    #[error("could not compact working context: {0}")]
    Compaction(&'static str),
    /// The context to compact could not be read.
    #[error("could not compact working context")]
    CompactionInput(#[source] MaterializeError),
    /// The shared provider-dispatch lock could not be used.
    #[error("could not lock the session family budget")]
    BudgetLock(#[source] std::io::Error),
    /// Cross-session accounting could not verify the journaled links.
    /// Clients read the reason, so it holds fixed words only.
    #[error("invalid session family budget: {0}")]
    BudgetFamily(&'static str),
    /// The versioned budget notice could not be rendered.
    #[error(transparent)]
    BudgetNotice(#[from] verona_prompt::template::TemplateError),
    /// Usage history or a referenced price/response could not be read.
    #[error("could not read budget history")]
    BudgetHistory(#[from] crate::api::ApiError),
    /// A note selected as a stated fact could not be read.
    #[error("could not read trace note {note}")]
    TraceNote {
        /// The selected note.
        note: verona_model::id::NoteId,
        /// The object read or decoding failure.
        #[source]
        source: crate::api::ApiError,
    },
    /// A cumulative budget stopped further dispatch.
    #[error("{0}")]
    BudgetReached(crate::budgets::BudgetStop),
    /// The final output contract was invalid or the correction budget was exhausted.
    #[error(transparent)]
    Output(#[from] OutputError),
    /// The tool scheduler could not prepare its policy or record a result.
    #[error(transparent)]
    Schedule(#[from] ScheduleError),
    /// The session has no epoch.
    #[error("the session has no epoch")]
    NoEpoch,
    /// The context has no revision yet, so there is nothing to send.
    #[error("the context is empty")]
    EmptyContext,
    /// The session has no control revision to prepare under (spec 12.1):
    /// no control has changed and `session.created` was never applied.
    #[error("the session has no control revision")]
    NoControlRevision,
    /// The invocation's role could not be resolved or configured.
    #[error(transparent)]
    Role(#[from] RoleError),
    /// An explicitly selected static reference could not be installed.
    #[error(transparent)]
    Manual(#[from] crate::capabilities::ManualBindingError),
    /// A session configuration could not be recorded or replayed.
    #[error(transparent)]
    Settings(#[from] SettingsError),
    /// Another invocation of the session is still active. A session has at
    /// most one (spec 14.1). An invocation left active by a crash needs
    /// reconciliation first.
    #[error("invocation {0} is still active")]
    InvocationActive(InvocationId),
    /// A commit failed. [`SessionError::HeadMoved`] is an expected-head
    /// conflict.
    #[error(transparent)]
    Session(#[from] SessionError),
    /// The invocation could not be prepared. Nothing was sent.
    #[error("the invocation could not be prepared")]
    Prepare(#[from] PrepareError),
    /// A context transition was refused, such as an output whose input was
    /// prepared from a revision that is no longer selected (spec 14.3).
    #[error("the transition was refused")]
    Transition(#[from] TransitionError),
    /// The model's response failed. It was recorded as `invocation.failed`.
    #[error("invocation {invocation} failed")]
    Invocation {
        /// The invocation.
        invocation: InvocationId,
        /// Why it failed.
        #[source]
        reason: InvocationFailure,
    },
}

impl LoopError {
    /// Whether the error is an expected-head conflict: another writer moved
    /// the journal's head, and nothing this run tried to commit was
    /// appended.
    #[must_use]
    pub const fn is_head_conflict(&self) -> bool {
        matches!(self, Self::Session(error) | Self::Settings(SettingsError::Session(error)) if error.is_head_conflict())
    }
}

/// Why a model response could not be accepted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvocationFailure {
    /// The operation that requested this invocation exhausted its execution allowance.
    #[error("the tool execution deadline elapsed")]
    ToolTimeout,
    /// The provider reported an error.
    #[error(transparent)]
    Provider(ProviderError),
    /// The provider does not serve the model to an organization that keeps no
    /// data with it (#1258).
    #[error("{}", retention_hint(provider))]
    DataRetention {
        /// The provider that refused.
        provider: verona_types::ProviderId,
        /// What it reported.
        #[source]
        error: Box<ProviderError>,
    },
    /// The provider's events broke the stream contract.
    #[error("the response stream broke its contract")]
    Sequence(#[source] EventSequenceError),
    /// The stream ended before the response was complete.
    #[error("the response ended before it was complete")]
    Incomplete,
    /// The request offers hosted web search, which the user has since ruled
    /// out. It was not sent, or was stopped before its answer started
    /// (#1222). The loop prepares another request.
    #[error("hosted web search is no longer allowed")]
    SearchWithdrawn,
}

/// How a new session avoids the models that `provider` refuses to an
/// organization without data retention.
fn retention_hint(provider: &verona_types::ProviderId) -> String {
    format!(
        "the provider must keep data to serve this model; a new session avoids such models \
         when your user configuration sets {} = \"zero\", unless {} lists them",
        DataPolicy::key(provider, DataPolicy::RETENTION),
        DataPolicy::key(provider, DataPolicy::ZERO_RETENTION_MODELS)
    )
}

impl InvocationFailure {
    /// The failure that `error` from `provider` amounts to.
    fn reported(provider: &verona_types::ProviderId, error: ProviderError) -> Self {
        let code = error.detail().and_then(|detail| detail.code.as_deref());
        if code == Some(DATA_RETENTION_REQUIRED) {
            Self::DataRetention {
                provider: provider.clone(),
                error: Box::new(error),
            }
        } else {
            Self::Provider(error)
        }
    }

    /// The provider's own error, if it reported one.
    pub(crate) fn provider_error(&self) -> Option<&ProviderError> {
        match self {
            Self::Provider(error) => Some(error),
            Self::DataRetention { error, .. } => Some(error),
            Self::ToolTimeout | Self::Sequence(_) | Self::Incomplete | Self::SearchWithdrawn => {
                None
            }
        }
    }

    pub(crate) fn stopped(interrupted: bool) -> Self {
        if interrupted {
            Self::Provider(ProviderError::Cancelled)
        } else {
            Self::ToolTimeout
        }
    }

    /// `provider`, if the next request must go to another one. A withdrawn
    /// request says nothing about its provider.
    pub(crate) fn failed_provider(
        &self,
        provider: verona_types::ProviderId,
    ) -> Option<verona_types::ProviderId> {
        (!matches!(self, Self::SearchWithdrawn)).then_some(provider)
    }
}

/// The object an `invocation.failed` event's `error_ref` names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureRecord {
    /// The failure, as text.
    pub message: String,
    /// The failure category shown to clients. Older records omit it.
    #[serde(default = "provider_failure_kind")]
    pub kind: ErrorKind,
    /// The provider request id, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<verona_types::ProviderRequestId>,
    /// A user interruption ended this invocation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interrupted: bool,
    /// What was decoded before the failure, if anything was.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partial: Option<DecodedResponse>,
}

/// Why an OAuth account gave no access token. No [`OAuthError`] holds a token,
/// a URL or the keychain's own message, so the text can keep its causes (#791).
///
/// [`OAuthError`]: verona_credentials::oauth::OAuthError
fn oauth_failure(error: &verona_credentials::oauth::OAuthError) -> ProviderError {
    use verona_credentials::oauth::OAuthError;
    use verona_provider::error::ErrorDetail;
    match error {
        OAuthError::Transport(_) => ProviderError::Network {
            detail: ErrorDetail::new("OAuth connection failed"),
            should_retry: None,
        },
        OAuthError::Unavailable => ProviderError::Server {
            detail: ErrorDetail::new("OAuth issuer temporarily unavailable"),
            should_retry: None,
        },
        OAuthError::Expired | OAuthError::Refresh | OAuthError::Denied => ProviderError::Auth(
            ErrorDetail::new("OAuth authorization expired or was rejected; sign in again"),
        ),
        OAuthError::Proxy(_)
        | OAuthError::Storage(_)
        | OAuthError::Record
        | OAuthError::Endpoint(_)
        | OAuthError::Configuration
        | OAuthError::Exchange
        | OAuthError::Callback(_)
        | OAuthError::Presentation
        | OAuthError::Timeout
        | OAuthError::Cancelled => ProviderError::InvalidRequest(ErrorDetail::new(format!(
            "could not use the configured OAuth account: {}",
            verona_types::error::ErrorChain::new(error)
        ))),
    }
}

const fn provider_failure_kind() -> ErrorKind {
    ErrorKind::Provider
}

impl FailureRecord {
    pub(crate) fn outcome(&self) -> InvocationOutcome {
        if self.interrupted {
            InvocationOutcome::Interrupted
        } else {
            InvocationOutcome::Failed {
                error: ErrorInfo {
                    kind: self.kind,
                    message: self.message.clone(),
                    request_id: self.request_id.clone(),
                },
            }
        }
    }

    pub(crate) fn of(failure: &InvocationFailure, partial: Option<DecodedResponse>) -> Self {
        let partial = match failure {
            InvocationFailure::Provider(ProviderError::StreamInterrupted { decoded, .. }) => {
                Some((**decoded).clone())
            }
            InvocationFailure::Provider(_)
            | InvocationFailure::DataRetention { .. }
            | InvocationFailure::ToolTimeout
            | InvocationFailure::Sequence(_)
            | InvocationFailure::Incomplete
            | InvocationFailure::SearchWithdrawn => partial,
        };
        let ErrorInfo {
            kind,
            message,
            request_id,
        } = stream::failure_info(failure);
        Self {
            message,
            kind,
            request_id,
            interrupted: false,
            partial,
        }
    }
}

pub use crate::scope_tools::materialize::StoreMaterializer;

/// A failed stream: why, and what was decoded before the failure.
pub(crate) struct StreamFailure {
    pub(crate) reason: InvocationFailure,
    pub(crate) partial: Option<DecodedResponse>,
}

impl StreamFailure {
    fn new(reason: InvocationFailure, partial: Option<DecodedResponse>) -> Box<Self> {
        Box::new(Self { reason, partial })
    }
}

/// The model output a run accepted into the context.
struct Accepted {
    /// The tool calls it made, in order.
    calls: Vec<ToolCallBlock>,
    /// The protocol group its entry and the calls' results share.
    group: Option<ProtocolGroupId>,
    /// The last event that accepted it.
    at: EventRef,
}

/// What preparing a request at one state gives.
enum PreparedAt {
    /// A frozen request, its transport and the cache breakpoints it placed.
    Ready(Box<(PreparedInvocation, RoleProvider, Option<CachePlan>)>),
    /// Nothing yet. The request's tools need a change first.
    ToolsChanged(ToolChange),
}

impl PreparedAt {
    fn ready(
        prepared: PreparedInvocation,
        provider: RoleProvider,
        plan: Option<CachePlan>,
    ) -> Self {
        Self::Ready(Box::new((prepared, provider, plan)))
    }
}

pub(crate) struct TurnInput {
    pub(crate) prepared: PreparedInvocation,
    pub(crate) provider: RoleProvider,
    pub(crate) estimate: InputEstimate,
    pub(crate) hard: Option<PressureMeasured>,
}

/// The agent loop for one session (#105).
#[derive(Debug)]
pub struct AgentLoop {
    catalogs: Arc<ToolRegistry>,
    pub(crate) hooks: crate::hooks::Hooks,
    pub(crate) skill_catalog: Option<Arc<verona_skills::load::LoadSkill>>,
    pub(crate) session: Session,
    pub(crate) setup: LoopSetup,
    pub(crate) scheduler: SchedulerConfig,
    pub(crate) approval_shadow: Option<crate::decisions::shadow::Queue>,
    pub(crate) turn_shadow: Option<crate::decisions::turn::Queue>,
    pub(crate) file_watch: Option<verona_tools_fs::watch::FileWatch>,
    /// Paths that file tools have used since the last request. The instruction
    /// files that apply there load before the next one (#797).
    pub(crate) reached: std::collections::BTreeSet<std::path::PathBuf>,
    pub(crate) providers: RoleProviders,
    pub(crate) steering: RunInput,
    pub(crate) questions: Arc<crate::questions::Broker>,
    pub(crate) budgets: crate::budgets::Meter,
    pub(crate) request_counts: crate::prepare::RequestCounter,
    pub(crate) search_offers: Sent<Offer>,
    pub(crate) edit_styles: Sent<Option<EditStyle>>,
    pub(crate) family: crate::budgets::family::Family,
    state: LoopState,
    output_schema: Option<CompiledSchema>,
    /// Compiled tool input schemas for checking tool call arguments (#796).
    pub(crate) argument_schemas: SchemaCache,
    cache_plan: Option<(verona_types::ProviderId, verona_types::ModelId, CachePlan)>,
    pub(crate) events: InvocationEvents,
}

impl AgentLoop {
    /// Starts a loop on `session`. A session with no epoch starts its first
    /// epoch with the setup's preamble.
    ///
    /// # Errors
    ///
    /// When the epoch cannot be started.
    pub fn start(session: Session, setup: LoopSetup) -> Result<Self, LoopError> {
        Self::start_configured(session, setup, None)
    }

    /// Starts with a snapshot of the loaded configuration. An existing
    /// session reuses its recorded settings and epoch preamble. Call
    /// [`Session::apply_config`] to explicitly apply new ambient settings.
    ///
    /// # Errors
    ///
    /// When configuration cannot be recorded or replayed, or the epoch
    /// cannot be started.
    pub fn start_configured(
        session: Session,
        setup: LoopSetup,
        ambient: Option<&Config>,
    ) -> Result<Self, LoopError> {
        Starting::configured(session, &setup, ambient)?.start(setup)
    }

    /// Starts with the adapters and catalog that may serve a role. Also
    /// registers the setup's default transport when it is absent. Supply the
    /// fully loaded configuration, including its defaults. With no supplied
    /// configuration, a new session snapshots the bundled role definitions,
    /// preferences and priority as its default layer.
    ///
    /// # Errors
    ///
    /// As for [`Self::start_configured`].
    pub fn start_with_providers(
        session: Session,
        setup: LoopSetup,
        ambient: Option<&Config>,
        providers: RoleProviders,
    ) -> Result<Self, LoopError> {
        Starting::with_providers(session, &setup, ambient, providers)?.start(setup)
    }
}

/// A session with recorded settings, whose loop can start. Those settings
/// choose the model of a new session, so the engine picks its preamble here,
/// before the epoch freezes it (#1294, #1329).
pub(crate) struct Starting {
    pub(crate) session: Session,
    pub(crate) providers: RoleProviders,
    contract: Option<OutputContract>,
    output_schema: Option<CompiledSchema>,
}

impl Starting {
    /// The first half of [`AgentLoop::start_configured`].
    pub(crate) fn configured(
        session: Session,
        setup: &LoopSetup,
        ambient: Option<&Config>,
    ) -> Result<Self, LoopError> {
        let catalog = verona_catalog::snapshot::bundled().map_err(RoleError::from)?;
        Self::registered(session, setup, ambient, RoleProviders::new(catalog))
    }

    /// The first half of [`AgentLoop::start_with_providers`].
    pub(crate) fn with_providers(
        session: Session,
        setup: &LoopSetup,
        ambient: Option<&Config>,
        providers: RoleProviders,
    ) -> Result<Self, LoopError> {
        if let Some(config) = ambient {
            return Self::registered(session, setup, Some(config), providers);
        }
        let table = verona_roles::defaults::builtin_table().map_err(RoleError::from)?;
        let defaults = verona_config::load::Loader::new()
            .defaults(table)
            .load()
            .map_err(RoleError::from)?;
        Self::registered(session, setup, Some(&defaults), providers)
    }

    fn registered(
        mut session: Session,
        setup: &LoopSetup,
        ambient: Option<&Config>,
        mut providers: RoleProviders,
    ) -> Result<Self, LoopError> {
        let primary = crate::roles::primary_provider(&setup.adapter.info().id);
        if providers.get(&primary).is_none() {
            providers.register(
                primary.clone(),
                Arc::clone(&setup.adapter),
                setup.credentials.clone(),
            );
        }
        providers.restore_health(&session)?;
        let recorded = session.settings()?;
        let contract = recorded
            .loop_config()
            .unwrap_or(&setup.config)
            .output_contract
            .clone();
        let output_schema = contract.as_ref().map(OutputContract::compile).transpose()?;
        let mut catalog_ref = recorded.catalog_ref;
        if let Some(reference) = catalog_ref {
            let bytes = session
                .store()
                .get(reference.as_digest())
                .map_err(SettingsError::from)?
                .bytes;
            // Roles resolve against the catalog the session recorded. Bound
            // adapters, such as OpenAI's, lower against it as well.
            providers.set_catalog(Arc::new(
                verona_catalog::model::Catalog::thaw(&bytes).map_err(RoleError::from)?,
            ));
        } else if recorded.loop_config().is_err() {
            let frozen = providers.catalog.freeze().map_err(RoleError::from)?;
            catalog_ref = Some(session.put(&verona_types::MediaType::JSON, &frozen)?);
        }
        session.initialize_settings(primary, &setup.config, ambient, catalog_ref)?;
        Ok(Self {
            session,
            providers,
            contract,
            output_schema,
        })
    }

    /// Starts the loop. A session with no epoch starts its first epoch with
    /// the setup's preamble.
    pub(crate) fn start(self, mut setup: LoopSetup) -> Result<AgentLoop, LoopError> {
        let Self {
            mut session,
            providers,
            contract,
            output_schema,
        } = self;
        let hooks = crate::hooks::Hooks::new(session.epoch().is_none());
        if let Some(epoch) = session.epoch() {
            let configured = setup.preamble.web_search;
            let frozen = read_object(&session, epoch.preamble_ref)?;
            setup.restrict_scripts(&frozen);
            setup.preamble = frozen;
            // A changed or revoked route cannot inherit permission from the
            // old epoch. Leave its original prefix intact in the store.
            if configured != setup.preamble.web_search {
                Arc::make_mut(&mut setup.tools).unregister(BuiltinTool::WebSearch.name());
            }
        } else if let Some(contract) = contract {
            setup.preamble.base.system.push(contract.instruction());
        }
        if let Some(archive) = &session.archive {
            archive
                .install(
                    &mut setup.preamble.base,
                    &mut setup.tools,
                    session.epoch().is_none(),
                )
                .map_err(ScheduleError::from)?;
        }
        crate::scheduler::install_spill_reader(&mut setup, session.epoch().is_none())
            .map_err(ScheduleError::from)?;
        let policy = crate::api::child_policy(&session)?;
        let skill_catalog = crate::scheduler::install_skill_tool(
            &session,
            &mut setup,
            policy.allows(BuiltinTool::LoadSkill.name()),
        )?;
        if session.epoch().is_none() {
            verona_context::tool_search::declare(&mut setup.preamble.base, &setup.tools);
        }
        crate::api::apply_child_profile(policy, &session, &mut setup);
        verona_context::tool_search::install(
            &setup.preamble.base,
            setup.preamble.deferred_tools(),
            &mut setup.tools,
        )
        .map_err(ScheduleError::from)?;
        catalog::record(&mut session, &setup.tools, setup.tools.source_origins())?;
        let catalogs = Arc::clone(&setup.tools);
        if session.epoch().is_none() {
            if let Some(load) = &setup.preamble.instructions {
                crate::scheduler::record_start(&mut session, load)?;
            }
            session.start_epoch(&setup.preamble)?;
        } else {
            catalog::restrict_to_epoch(&mut setup);
        }
        let scheduler = SchedulerConfig::default();
        providers.register_secrets(&scheduler.secrets);
        Ok(AgentLoop {
            catalogs,
            hooks,
            skill_catalog,
            session,
            setup,
            providers,
            state: LoopState::Idle,
            output_schema,
            argument_schemas: SchemaCache::new(),
            cache_plan: None,
            events: InvocationEvents::new(),
            scheduler,
            approval_shadow: None,
            turn_shadow: None,
            file_watch: None,
            reached: std::collections::BTreeSet::new(),
            steering: RunInput::default(),
            questions: Arc::default(),
            budgets: crate::budgets::Meter::default(),
            request_counts: crate::prepare::RequestCounter::default(),
            search_offers: Sent::default(),
            edit_styles: Sent::default(),
            family: crate::budgets::family::Family::default(),
        })
    }
}

impl AgentLoop {
    /// Subscribes to subsequent live invocation events. A slow receiver gets
    /// a lag notification when it falls behind the bounded channel. The
    /// journal retains invocation boundaries and the coalesced output.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<ClientEvent> {
        self.events.subscribe()
    }

    /// Where the loop is.
    #[must_use]
    pub const fn state(&self) -> LoopState {
        self.state
    }

    /// The session.
    #[must_use]
    pub const fn session(&self) -> &Session {
        &self.session
    }

    /// The session, to commit or catch up outside a run.
    pub const fn session_mut(&mut self) -> &mut Session {
        &mut self.session
    }

    /// Ends the loop and returns its session.
    #[must_use]
    pub fn into_session(self) -> Session {
        self.session
    }

    /// Receives a user message into the context. See
    /// [`Session::receive_user_message`].
    ///
    /// # Errors
    ///
    /// When the message cannot be committed.
    pub fn submit(&mut self, item: &Item) -> Result<verona_model::id::MessageId, LoopError> {
        Ok(self.session.receive_user_message(item)?)
    }

    /// Runs the loop from the current context until the model ends its turn,
    /// stops for another reason, or reaches the iteration guard.
    ///
    /// A client gets one event for an error: the end of the failed invocation,
    /// or otherwise an [`Ephemeral::Error`](verona_protocol::event::Ephemeral).
    ///
    /// # Errors
    ///
    /// A [`LoopError`] when an invocation cannot be prepared, the model's
    /// response fails, or a commit fails. What was committed before the
    /// error stays committed. A commit that fails while operations run can
    /// leave a tool call in the context without its result, and its
    /// operation outstanding; the next invocation cannot be prepared until
    /// that is reconciled, which is crash recovery's work (#257).
    pub async fn run(&mut self) -> Result<RunOutcome, LoopError> {
        let mut invocations = Vec::new();
        let mut operations = Vec::new();
        let mut structured_output = None;
        let mut stops = crate::hooks::Stops::default();
        let stop = self
            .iterate(
                &mut invocations,
                &mut operations,
                &mut structured_output,
                &mut stops,
            )
            .await;
        self.family.permit = None;
        // Drain committed observations before retiring the active steering
        // channel, including tools that hit the iteration limit.
        let stop = match stop {
            Ok(reason) if !self.steering.interrupted() => {
                self.observe_hook_events().await.map(|()| {
                    if self.steering.interrupted() {
                        LoopStop::Interrupted
                    } else {
                        reason
                    }
                })
            }
            other => other,
        };
        if let Some(queue) = &mut self.approval_shadow {
            if self.steering.interrupted() {
                queue.cancel();
            }
            queue.poll(&mut self.session);
        }
        if let Some(queue) = &mut self.turn_shadow {
            queue.poll(&mut self.session, self.steering.interrupted());
        }
        let stop = match (
            self.steering.budget_stop.take(),
            self.steering.timer_failure.take(),
            stop,
        ) {
            (_, Some(error), Ok(LoopStop::Interrupted)) => Err(error),
            (Some(reason), _, Ok(LoopStop::Interrupted))
            | (_, _, Err(LoopError::BudgetReached(reason))) => Ok(LoopStop::BudgetLimit(reason)),
            (_, _, result) => result,
        };
        self.steering = RunInput::default();
        self.enter(LoopState::Idle);
        let stop = match stop {
            Ok(stop) => {
                let observed = self.observe_stop(&mut stops, &stop, None, 0).await;
                observed.map(|_| stop)
            }
            Err(error) => Err(error),
        };
        if let Err(error) = &stop
            && !error.is_journaled()
        {
            self.report(self.client_error(error));
        }
        let stop = stop?;
        Ok(RunOutcome {
            stop,
            invocations,
            operations,
            structured_output,
        })
    }

    async fn iterate(
        &mut self,
        invocations: &mut Vec<InvocationId>,
        operations: &mut Vec<OperationId>,
        structured_output: &mut Option<serde_json::Value>,
        stops: &mut crate::hooks::Stops,
    ) -> Result<LoopStop, LoopError> {
        let settings = self.session.settings()?;
        let config = settings.loop_config()?;
        let limit = config.max_iterations.get();
        let mut corrections = config.output_contract.as_ref().map_or(0, |c| c.max_retries);
        #[cfg(unix)]
        self.bind_login().await?;
        while invocations.len() < limit {
            self.steering.drain(&mut self.session, None);
            self.refresh_catalogs().await?;
            if self.steering.interrupted() {
                return Ok(LoopStop::Interrupted);
            }
            self.queue_file_changes().await?;
            self.observe_hook_events().await?;
            if self.steering.interrupted() {
                return Ok(LoopStop::Interrupted);
            }
            self.load_reached_instructions().await?;
            self.session.include_queued_messages()?;
            let Some((input, output, attempt, policy)) = self
                .invoke_with_retry(invocations, operations, limit)
                .await?
            else {
                return Ok(if self.steering.interrupted() {
                    LoopStop::Interrupted
                } else {
                    LoopStop::IterationLimit
                });
            };
            let invocation_id = input.invocation_id;
            let response = output.response;
            let accepted = self.accept(&input, &response, output.output_ref, attempt)?;
            self.family.permit = None;
            if !accepted.calls.is_empty() {
                if let Some(reason) = self.check_budgets()? {
                    self.steering.stop_for_budget(reason);
                }
                self.enter(LoopState::RunningOperations);
                operations.extend(
                    self.run_operations(
                        &accepted.calls,
                        invocations,
                        invocation_id,
                        accepted.group,
                        accepted.at,
                        policy,
                    )
                    .await?,
                );
                if self.steering.interrupted() {
                    return Ok(LoopStop::Interrupted);
                }
                continue;
            }
            self.steering.drain(&mut self.session, Some(invocation_id));
            if self.steering.interrupted() {
                return Ok(LoopStop::Interrupted);
            }
            self.queue_file_changes().await?;
            let pending = self.session.include_queued_messages()?;
            if let Some(reason) = self.check_budgets()? {
                return Ok(LoopStop::BudgetLimit(reason));
            }
            if response.stop.as_ref().is_some_and(StopReason::ends_turn)
                && let Some(schema) = &self.output_schema
            {
                if pending {
                    continue;
                }
                match crate::structured::validate(schema, &response) {
                    Ok(value) => *structured_output = Some(value),
                    Err(error) if corrections > 0 && invocations.len() < limit => {
                        corrections -= 1;
                        self.request_correction(invocation_id, accepted.at, &error)?;
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            // A stop sequence ends the turn as `EndTurn` does, so queued user
            // input, stop hooks and the stop-check shadow all see it.
            match response.stop {
                Some(reason) if reason.ends_turn() && pending => {}
                Some(reason) if reason.ends_turn() => {
                    let left = limit - invocations.len();
                    if let Some(stop) = self
                        .end_turn(stops, invocation_id, accepted.at, left, structured_output)
                        .await?
                    {
                        return Ok(stop);
                    }
                }
                Some(StopReason::Pause) => {}
                Some(reason) => return Ok(LoopStop::Stopped(reason)),
                None => return Ok(LoopStop::Stopped(StopReason::Other("none".into()))),
            }
        }
        Ok(LoopStop::IterationLimit)
    }

    /// Only expose the candidate's structured value and final stop to
    /// observers when all checks have accepted this turn ending.
    async fn end_turn(
        &mut self,
        stops: &mut crate::hooks::Stops,
        invocation_id: InvocationId,
        source: EventRef,
        left: usize,
        structured_output: &mut Option<serde_json::Value>,
    ) -> Result<Option<LoopStop>, LoopError> {
        let resume = self
            .observe_stop(stops, &LoopStop::EndTurn, Some(source), left)
            .await?;
        if self.steering.interrupted() || resume {
            *structured_output = None;
            return Ok(self.steering.interrupted().then_some(LoopStop::Interrupted));
        }
        if let Some(queue) = &mut self.turn_shadow {
            queue.stop(&mut self.session, invocation_id, &self.scheduler.secrets);
        }
        Ok(Some(LoopStop::EndTurn))
    }

    pub(crate) fn enter(&mut self, state: LoopState) {
        if self.state != state {
            verona_log::debug!("loop state"; session = self.session.id(), from = self.state, to = state);
            self.state = state;
        }
    }

    /// The attempt on top of the live stack, which output and operations
    /// belong to.
    pub(crate) fn top_attempt(&self) -> Result<Option<AttemptId>, LoopError> {
        Ok(self
            .session
            .state()
            .context
            .stack()?
            .top()
            .map(|frame| frame.attempt_id))
    }

    pub(crate) fn attribution(
        &self,
        invocation_id: InvocationId,
        operation_id: Option<OperationId>,
    ) -> Result<Attribution, LoopError> {
        Ok(Attribution {
            attempt_id: self.top_attempt()?,
            invocation_id: Some(invocation_id),
            operation_id,
            policy_id: None,
        })
    }

    /// Prepares an invocation from the live path (#100).
    pub(crate) fn prepare(
        &mut self,
        choice: &Resolution,
        settings: &SessionSettings,
        compaction: Option<&crate::compaction::Pending>,
    ) -> Result<TurnInput, LoopError> {
        let state = self.session.state();
        if let Some(active) = state
            .invocations
            .records()
            .find(|record| is_active(record.status))
        {
            return Err(LoopError::InvocationActive(active.invocation_id()));
        }
        let scoped = compaction.is_none()
            && crate::scope_tools::command(&self.setup, BuiltinTool::ScopeFinish.name()).is_some()
            && !state.context.stack()?.is_empty();
        // First measure the live path. If the status changed, include the
        // proposed entry in the estimate too. Its own cost can promote fits
        // to soft, so replace that draft before committing either version.
        let mut notice = None;
        let mut shown = None;
        loop {
            let preview = notice
                .as_ref()
                .map(|draft| self.session.preview(std::slice::from_ref(draft)))
                .transpose()?;
            let (mut prepared, provider, plan) = match self.prepare_at(
                choice,
                settings,
                compaction,
                preview.as_ref().unwrap_or(state),
            )? {
                PreparedAt::Ready(ready) => *ready,
                PreparedAt::ToolsChanged(change) => {
                    self.apply_tool_change(change)?;
                    // A new epoch holds only copies, so this request replays
                    // nothing that could need another one. After a notice, no
                    // paused turn ends the context.
                    return self.prepare(choice, settings, compaction);
                }
            };
            let (estimate, pressure) = self.measure_input(
                &prepared,
                &choice.provider,
                &provider.adapter.info(),
                compaction.is_some(),
            )?;
            let tier = pressure.map(|m| m.tier);
            let hard = pressure.filter(|m| m.tier == PressureTier::Hard);
            if hard.is_some() && compaction.is_some() {
                return Err(LoopError::Compaction(
                    "the calibrated compaction request exceeds the role's input budget",
                ));
            }
            if scoped && hard.is_none() && (notice.is_none() || shown != tier) {
                if notice.is_some() && shown != Some(PressureTier::Fits) {
                    return Err(PrepareError::Fit(crate::prepare::FitFailure::new(
                        "scope status cannot be rendered at a stable pressure tier",
                    ))
                    .into());
                }
                notice = crate::scope_tools::notice(&self.session, tier, notice.is_some())?;
                shown = tier;
                if notice.is_some() {
                    continue;
                }
            }
            if scoped {
                crate::scope_tools::commit_inputs(
                    &mut self.session,
                    &mut prepared.input,
                    notice,
                    pressure.filter(|m| m.tier.can_prepare()),
                )?;
            }
            if compaction.is_none() {
                self.cache_plan =
                    plan.map(|plan| (choice.provider.clone(), choice.model.clone(), plan));
            }
            return Ok(TurnInput {
                prepared,
                provider,
                estimate,
                hard,
            });
        }
    }

    fn prepare_at(
        &self,
        choice: &Resolution,
        settings: &SessionSettings,
        compaction: Option<&crate::compaction::Pending>,
        state: &SessionState,
    ) -> Result<PreparedAt, LoopError> {
        let session = &self.session;
        let epoch = session.epoch().ok_or(LoopError::NoEpoch)?;
        let path = state.context.head().ok_or(LoopError::NoEpoch)?;
        let context_revision_id = state.head_revision_id.ok_or(LoopError::EmptyContext)?;
        // Before any control changes, the controls are the defaults the
        // session was created with.
        let control = state
            .controls
            .revision
            .or(state.session.created_by)
            .ok_or(LoopError::NoControlRevision)?;
        #[expect(
            clippy::expect_used,
            reason = "the resolver chooses only among registered providers"
        )]
        let provider = self
            .providers
            .get(&choice.provider)
            .expect("the resolver selected a registered transport")
            .clone();
        let adapter_id = provider.adapter.info().id;
        let mut model = model_config(&settings.loop_config()?.model, choice, &*provider.adapter)?;
        let dialect = provider.adapter.dialect(&model.model);
        if let Some(pending) = compaction {
            pending.configure(
                &mut model,
                &self.providers.catalog,
                choice,
                &dialect.extras_key(&adapter_id),
            );
        } else if self.providers.supports_structured_output(choice) {
            model.output_schema = self.output_schema.as_ref().map(|s| s.schema().clone());
        }
        let resolution_ref = RecordedResolution::record(session, choice)?;
        let input = PrepareInput {
            session_id: session.id(),
            invocation_id: session.next_id(),
            context_revision_id,
            observed_through_seq: session.head(),
            control_revision_ref: &control,
            epoch,
            preamble: &self.setup.preamble,
            path,
            config: &model,
        };
        let placement = match &self.cache_plan {
            Some((last_provider, last_model, previous))
                if last_provider == &choice.provider && last_model == &choice.model =>
            {
                CachePlacement::new().with_previous(previous)
            }
            _ => CachePlacement::new(),
        };
        // The lifetime is a Messages `cache_control` field, so it applies to
        // every Messages adapter. As of December 2026, Bedrock accepts the
        // 1-hour lifetime for every Claude model its catalog maps, and Vertex
        // AI for every Claude model except some Claude 3 models, which reject
        // it. The setting is opt-in, so the host chooses it per deployment.
        let placement = match dialect {
            WireDialect::Messages => {
                placement.with_ttl(crate::controls::recorded_cache_ttl(&settings.ambient)?)
            }
            WireDialect::Responses | WireDialect::ChatCompletions | WireDialect::Gemini => {
                placement
            }
        };
        if let Some(pending) = compaction {
            let catalog_model = self
                .providers
                .catalog
                .get(&choice.provider, &choice.model)
                .ok_or_else(|| {
                    LoopError::Compaction("the selected compaction model has no catalog limits")
                })?;
            let selection =
                pending.selection(self, &input, &provider.adapter.info(), catalog_model)?;
            let prepared = freeze_selection(
                &input,
                selection,
                &crate::prepare::NoHooks,
                &*provider.adapter,
                session.store(),
                Some(resolution_ref),
            )?;
            return Ok(PreparedAt::ready(prepared, provider, None));
        }
        let mut selection = build_request(
            &input,
            &StoreMaterializer::new(session.store())
                .with_state(state)
                .with_dialect(dialect),
        )?;
        let changed = self.select_tools(&mut selection, &input, choice, &provider, state)?;
        if let Some(change) = changed {
            return Ok(PreparedAt::ToolsChanged(change));
        }
        let prepared = freeze_selection(
            &input,
            selection,
            &placement,
            &*provider.adapter,
            session.store(),
            Some(resolution_ref),
        )?;
        Ok(PreparedAt::ready(prepared, provider, placement.into_plan()))
    }

    /// Commits the frozen input and the intent to dispatch it, before
    /// anything is sent (spec 13.1).
    pub(crate) fn record_prepared(
        &mut self,
        prepared: &PreparedInvocation,
        resolution: &Resolution,
        cause: Option<EventRef>,
        operation: Option<OperationId>,
        compaction: bool,
    ) -> Result<Dispatch, LoopError> {
        let invocation_id = prepared.input.invocation_id;
        let attribution = self.attribution(invocation_id, operation)?;
        let prepared_id = self.session.next_id();
        let intent_id = self.session.next_id();
        let mut frozen = EventDraft::new(prepared_id, ActorRef::Harness, prepared.payload())
            .attributed(attribution.clone());
        frozen.caused_by.extend(cause);
        let rows = self.session.commit_recorded(vec![
            frozen,
            EventDraft::new(
                intent_id,
                ActorRef::Harness,
                Payload::InvocationDispatched(InvocationProgressed {
                    invocation_id,
                    progress: InvocationProgress::DispatchIntended,
                }),
            )
            .caused_by(self.session.event_ref(prepared_id))
            .attributed(attribution.clone()),
        ])?;
        self.events.durable(&rows[0], || {
            stream::started(prepared, attribution.attempt_id, resolution)
        });
        // Observe only a frozen normal input. Pressure can replace the
        // path and a fallback can include new messages. Retransmitting
        // these same bytes is still one routing observation (#281).
        if !compaction
            && operation.is_none()
            && let Some(queue) = &mut self.turn_shadow
        {
            queue.route(&mut self.session, &self.scheduler.secrets);
        }
        Ok(Dispatch {
            invocation: invocation_id,
            operation,
            compaction,
            intent: self.session.event_ref(intent_id),
            deadline: ToolDeadline::default(),
        })
    }

    /// The credentials for one dispatch, within its deadline.
    async fn dispatch_credentials(
        &mut self,
        dispatch: Dispatch,
        provider_id: &verona_types::ProviderId,
        provider: &RoleProvider,
    ) -> Result<Credentials, Box<StreamFailure>> {
        let credentials = dispatch
            .deadline
            .wait(self.stream_credentials(dispatch.invocation, provider_id, provider))
            .await
            .ok_or_else(|| StreamFailure::new(InvocationFailure::ToolTimeout, None))?
            .map_err(|error| StreamFailure::new(InvocationFailure::Provider(error), None))?;
        if dispatch.deadline.elapsed() {
            return Err(StreamFailure::new(InvocationFailure::ToolTimeout, None));
        }
        Ok(credentials)
    }

    /// Resolves a registered OAuth account again immediately before dispatch.
    async fn stream_credentials(
        &mut self,
        invocation: InvocationId,
        provider_id: &verona_types::ProviderId,
        provider: &RoleProvider,
    ) -> Result<Credentials, ProviderError> {
        let Some(account) = self.providers.oauth_account(provider_id) else {
            return Ok(provider.credentials.clone());
        };
        let refresh = tokio::task::spawn_blocking(move || account.access_token());
        #[expect(
            clippy::map_err_ignore,
            reason = "the worker's error says that it panicked or that the runtime stops, and a panic can hold any text"
        )]
        let token = self
            .steering
            .wait(&mut self.session, Some(invocation), refresh)
            .await
            .ok_or(ProviderError::Cancelled)?
            .map_err(|_| ProviderError::Server {
                detail: verona_provider::error::ErrorDetail::new("OAuth credential worker stopped"),
                should_retry: None,
            })?
            .map_err(|error| oauth_failure(&error))?
            .ok_or_else(|| {
                ProviderError::Auth(verona_provider::error::ErrorDetail::new(
                    "OAuth authorization is unavailable; sign in again",
                ))
            })?;
        self.scheduler.secrets.add_credential(&token);
        Ok(Credentials::BearerToken(token))
    }

    /// Sends the request and rebuilds the response. On failure, returns why
    /// and what was decoded before it.
    ///
    /// The user can rule out hosted search while the request waits for its
    /// credentials, and also later, because an adapter can hold it back, for
    /// example in its rate-limit queue. So a request that offers hosted search
    /// is checked before it goes to the adapter, and then after each command
    /// until its answer starts (#1222).
    ///
    /// A call that a tool call started passes that call's token as `owner`.
    /// The stream then listens on a child of it, so cancelling the tool call
    /// also stops its model call, while stopping the stream leaves the tool
    /// call's token alone.
    pub(crate) async fn stream(
        &mut self,
        dispatch: Dispatch,
        lowered: LoweredRequest,
        provider_id: &verona_types::ProviderId,
        provider: &RoleProvider,
        owner: Option<&CancellationToken>,
    ) -> Result<Result<DecodedResponse, Box<StreamFailure>>, LoopError> {
        let invocation = dispatch.invocation;
        let withdrawn = || {
            Ok(Err(StreamFailure::new(
                InvocationFailure::SearchWithdrawn,
                None,
            )))
        };
        let credentials = match self
            .dispatch_credentials(dispatch, provider_id, provider)
            .await
        {
            Ok(credentials) => credentials,
            Err(failure) => return Ok(Err(failure)),
        };
        if self.search_withdrawn(invocation)? {
            return withdrawn();
        }
        let cancel = owner.map_or_else(CancellationToken::new, CancellationToken::child_token);
        let mut events = provider
            .adapter
            .stream(lowered, credentials, cancel.clone());
        let mut accumulator = ResponseAccumulator::new();
        let mut answered = false;
        loop {
            let decoded = |accumulator: &ResponseAccumulator| {
                let snapshot = accumulator.snapshot();
                (snapshot != DecodedResponse::default()).then_some(snapshot)
            };
            let Some(waited) = dispatch
                .deadline
                .wait(
                    self.steering
                        .step(&mut self.session, Some(invocation), events.next()),
                )
                .await
                .flatten()
            else {
                cancel.cancel();
                return Ok(Err(StreamFailure::new(
                    InvocationFailure::stopped(self.steering.interrupted()),
                    decoded(&accumulator),
                )));
            };
            let event = match waited {
                Waited::Done(event) => event,
                Waited::Command => {
                    if !answered && self.search_withdrawn(invocation)? {
                        cancel.cancel();
                        return withdrawn();
                    }
                    continue;
                }
            };
            let Some(event) = event else { break };
            answered = true;
            let event = match event {
                Ok(event) => event,
                Err(error) => {
                    return Ok(Err(StreamFailure::new(
                        InvocationFailure::reported(provider_id, error),
                        decoded(&accumulator),
                    )));
                }
            };
            if let Err(error) = accumulator.apply(&event) {
                return Ok(Err(StreamFailure::new(
                    InvocationFailure::Sequence(error),
                    decoded(&accumulator),
                )));
            }
            // Only the tool can validate and publish its model's output.
            if dispatch.operation.is_none() || matches!(event, ProviderEvent::Usage(_)) {
                self.events
                    .update(&self.session, invocation, &event, accumulator.usage());
            }
        }
        let response = accumulator.finish();
        Ok(if response.is_complete() {
            Ok(response)
        } else {
            Err(StreamFailure::new(
                InvocationFailure::Incomplete,
                Some(response),
            ))
        })
    }

    /// Commits `invocation.failed` with a record of why.
    ///
    /// When the provider started a response before the failure, the
    /// provider received the request, so `invocation.dispatched` with the
    /// acknowledgment is committed first, in the same append (spec 13.1,
    /// 13.3). The failure does not erase that evidence.
    pub(crate) fn record_failure(
        &mut self,
        dispatch: Dispatch,
        record: &FailureRecord,
        error_ref: verona_model::id::ObjectRef,
        observed: EventRef,
    ) -> Result<EventRef, LoopError> {
        let invocation_id = dispatch.invocation;
        let started = record
            .partial
            .as_ref()
            .is_some_and(|partial| partial.started);
        let mut attribution = self.attribution(invocation_id, dispatch.operation)?;
        let mut drafts = Vec::new();
        let mut cause = observed;
        if started {
            let acknowledged = self.session.next_id();
            drafts.push(
                EventDraft::new(
                    acknowledged,
                    ActorRef::Harness,
                    Payload::InvocationDispatched(InvocationProgressed {
                        invocation_id,
                        progress: InvocationProgress::Acknowledged,
                    }),
                )
                .caused_by(cause)
                .attributed(attribution.clone()),
            );
            cause = self.session.event_ref(acknowledged);
        }
        // A failed stream can still carry partial output. Keep its owner
        // consistent with finish_compaction even when no handoff is built.
        if dispatch.compaction {
            attribution.policy_id = Some(verona_context::compaction::policy());
        }
        let failed = self.session.next_id();
        drafts.push(
            EventDraft::new(
                failed,
                ActorRef::Harness,
                Payload::InvocationFailed(InvocationProgressed {
                    invocation_id,
                    progress: InvocationProgress::Failed { error_ref },
                }),
            )
            .caused_by(cause)
            .attributed(attribution),
        );
        let rows = self.session.commit_recorded(drafts)?;
        self.events.durable(&rows[rows.len() - 1], || {
            stream::finished(
                invocation_id,
                dispatch.operation,
                record.outcome(),
                record.partial.as_ref(),
            )
        });
        Ok(self.session.event_ref(failed))
    }

    /// Records the response against its invocation and accepts its output
    /// into the context (spec 13.1, 14.3).
    ///
    /// The output entry is appended only if the revision the input was
    /// prepared from is still selected. If it is not, the response is still
    /// recorded, and the refused transition is returned as the error.
    fn accept(
        &mut self,
        input: &InvocationInput,
        response: &DecodedResponse,
        output_ref: verona_model::id::ObjectRef,
        observed: EventRef,
    ) -> Result<Accepted, LoopError> {
        let invocation_id = input.invocation_id;
        let attribution = self.attribution(invocation_id, None)?;
        let completed_id = self.session.next_id();
        let completed_at = self.session.event_ref(completed_id);
        let completed = EventDraft::new(
            completed_id,
            ActorRef::Harness,
            Payload::InvocationCompleted(InvocationProgressed {
                invocation_id,
                progress: InvocationProgress::OutputReceived { output_ref },
            }),
        )
        .caused_by(observed)
        .attributed(attribution.clone());

        let calls: Vec<ToolCallBlock> = response
            .blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolCall(call) => Some(call.clone()),
                _ => None,
            })
            .collect();
        if response.blocks.is_empty() {
            self.commit_completion(vec![completed], invocation_id, response)?;
            return Ok(Accepted {
                calls,
                group: None,
                at: completed_at,
            });
        }

        let group = (!calls.is_empty()).then(|| self.session.next_id());
        let content_ref = self
            .session
            .put_json(&Item::assistant(response.blocks.clone()))?;
        let committed = self.session.next_id();
        let transition = append(
            self.session.state(),
            Append {
                expected_head: Some(input.context_revision_id),
                revision_id: self.session.next_id(),
                added: vec![NewEntry::new(
                    self.session.next_id(),
                    EntryBody::Content {
                        content_ref,
                        source_refs: vec![SourceRef::Invocation { invocation_id }],
                        origin_attempt_id: attribution.attempt_id,
                        protocol_group_id: group,
                    },
                )],
                defined_by: self.session.event_ref(committed),
            },
        );
        let transition = match transition {
            Ok(transition) => transition,
            Err(error) => {
                self.commit_completion(vec![completed], invocation_id, response)?;
                return Err(error.into());
            }
        };
        self.commit_completion(
            vec![
                completed,
                EventDraft::new(
                    committed,
                    ActorRef::Model {
                        invocation_id: Some(invocation_id),
                    },
                    Payload::ContextTransitionCommitted(Box::new(transition)),
                )
                .caused_by(completed_at)
                .attributed(attribution.clone()),
            ],
            invocation_id,
            response,
        )?;
        Ok(Accepted {
            calls,
            group,
            at: self.session.event_ref(committed),
        })
    }

    pub(crate) fn commit_completion(
        &mut self,
        drafts: Vec<EventDraft>,
        invocation: InvocationId,
        response: &DecodedResponse,
    ) -> Result<(), LoopError> {
        let rows = self.session.commit_recorded(drafts)?;
        if let Some(stop) = &response.stop {
            self.events.durable(&rows[0], || {
                let operation = rows[0].attribution.as_ref().and_then(|a| a.operation_id);
                stream::finished(
                    invocation,
                    operation,
                    stream::completed(stop),
                    Some(response),
                )
            });
        }
        Ok(())
    }
}

/// Whether an invocation in this status may still produce output: it was
/// prepared or dispatched and has neither responded nor failed.
pub(crate) const fn is_active(status: DispatchStatus) -> bool {
    matches!(
        status,
        DispatchStatus::Prepared
            | DispatchStatus::DispatchIntended
            | DispatchStatus::DispatchAttempted
            | DispatchStatus::Acknowledged
    )
}

/// The content blocks a tool result shows the model. A result with no
/// content but a structured value shows the value as JSON text.
pub(crate) fn result_blocks(result: &ToolResult) -> Vec<ContentBlock> {
    let mut blocks: Vec<ContentBlock> = result
        .content
        .iter()
        .map(|content| match content {
            ToolContent::Text { text } => ContentBlock::text(text.clone()),
            ToolContent::Image { media_type, data } => ContentBlock::Image(ImageBlock {
                source: MediaSource::Base64 {
                    media_type: media_type.clone(),
                    data: data.clone(),
                },
            }),
            ToolContent::Document {
                media_type,
                data,
                title,
            } => ContentBlock::Document(verona_content::block::DocumentBlock {
                source: MediaSource::Base64 {
                    media_type: media_type.clone(),
                    data: data.clone(),
                },
                title: Some(title.clone()),
                context: None,
                enable_citations: false,
            }),
        })
        .collect();
    if blocks.is_empty()
        && let Some(structured) = &result.structured
    {
        blocks.push(ContentBlock::text(structured.to_string()));
    }
    blocks
}

/// The credential that [`every_tool_output`] puts in each text field and in
/// the image's decoded bytes.
#[cfg(test)]
pub(crate) const FIXTURE_SECRET: &str = "fixture_secret";

/// Tool results that together hold every `ToolContent` and `ClientRendering`
/// variant: one result per rendering, each with one block of every content
/// kind.
#[cfg(test)]
pub(crate) fn every_tool_output() -> Vec<ToolResult> {
    use base64::prelude::{BASE64_STANDARD, Engine as _};
    use verona_tools::result::{ClientRendering, FileDiff};

    let content = vec![
        ToolContent::text(format!("text {FIXTURE_SECRET}")),
        ToolContent::image(
            verona_types::MediaType::IMAGE_PNG,
            BASE64_STANDARD.encode(format!("image {FIXTURE_SECRET}")),
        ),
        ToolContent::Document {
            media_type: verona_types::MediaType::TEXT_PLAIN,
            data: BASE64_STANDARD.encode("plain document"),
            title: format!("{FIXTURE_SECRET}.txt"),
        },
    ];
    let renderings = vec![
        ClientRendering::Text {
            text: format!("text {FIXTURE_SECRET}"),
        },
        ClientRendering::Markdown {
            text: format!("*{FIXTURE_SECRET}*"),
        },
        ClientRendering::Diff {
            files: vec![FileDiff::new(
                format!("{FIXTURE_SECRET}.rs"),
                format!("+{FIXTURE_SECRET}\n"),
            )],
        },
    ];
    // These patterns stop being irrefutable when a variant is added, so the
    // lists above must grow with it.
    for part in &content {
        let (ToolContent::Text { .. } | ToolContent::Image { .. } | ToolContent::Document { .. }) =
            part;
    }
    for rendering in &renderings {
        let (ClientRendering::Text { .. }
        | ClientRendering::Markdown { .. }
        | ClientRendering::Diff { .. }) = rendering;
    }
    renderings
        .into_iter()
        .map(|rendering| ToolResult::new(content.clone()).with_rendering(rendering))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use crate::prepare::load_item;
    use async_trait::async_trait;
    use serde_json::{Value, json};
    use verona_content::block::ToolResultBlock;
    use verona_content::item::Role;
    use verona_model::apply::AnyEvent;
    use verona_model::id::{IdGen as _, Seq, SequentialIdGen, SessionId};
    use verona_model::operation::OperationState;
    use verona_model::session::SessionRenamed;
    use verona_provider::error::ErrorDetail;
    use verona_provider::request::{
        Preamble, PreambleSource, RequestSourceRef, SystemBlock, ToolDefinition,
    };
    use verona_store::journal::SqliteJournal;
    use verona_store::objects::MemoryObjectStore;
    use verona_testkit::scripted::{Matcher, Script, ScriptedProvider, Turn};
    use verona_tools::context::ToolContext;
    use verona_tools::meta::ToolMeta;
    use verona_tools::registry::ToolOrigin;
    use verona_tools::result::ToolError;
    use verona_tools::tool::Tool;
    use verona_types::error::ErrorChain;
    use verona_types::{BilledTokens, BlockIndex};

    use super::*;
    use crate::session::SessionEnv;

    /// The journal's record and the client's error keep the bytes they had
    /// when the request id was a plain string.
    #[test]
    fn a_request_id_keeps_its_text_in_the_journal_and_for_the_client() {
        let failure = InvocationFailure::Provider(ProviderError::Overloaded {
            detail: ErrorDetail {
                request_id: Some("req_1".into()),
                ..ErrorDetail::new("busy")
            },
            retry_after: None,
            should_retry: None,
        });
        let stored =
            r#"{"message":"provider overloaded: busy","kind":"overloaded","request_id":"req_1"}"#;
        let record = FailureRecord::of(&failure, None);
        assert_eq!(serde_json::to_string(&record).unwrap(), stored);
        let read: FailureRecord = serde_json::from_str(stored).unwrap();
        assert_eq!(read, record);
        let InvocationOutcome::Failed { error } = read.outcome() else {
            panic!("expected a failure");
        };
        assert_eq!(
            serde_json::to_string(&error).unwrap(),
            r#"{"kind":"overloaded","message":"provider overloaded: busy","request_id":"req_1"}"#
        );

        // A failure without an id writes no key, and reads back without one.
        let bare = r#"{"message":"provider overloaded: busy","kind":"overloaded"}"#;
        let read: FailureRecord = serde_json::from_str(bare).unwrap();
        assert_eq!(read.request_id, None);
        assert_eq!(serde_json::to_string(&read).unwrap(), bare);
    }

    /// Reads a file that always says hello, in the environment the loop
    /// supplies.
    struct Read;

    #[async_trait]
    impl Tool for Read {
        fn name(&self) -> &'static str {
            "read"
        }

        fn description(&self) -> &'static str {
            "Read a file."
        }

        fn input_schema(&self) -> Value {
            json!({"type": "object", "properties": {"path": {"type": "string"}}})
        }

        fn meta(&self) -> ToolMeta {
            ToolMeta::read_only()
        }

        async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
            assert_eq!(ctx.environment_as::<String>()?, "/workspace");
            let path = args["path"]
                .as_str()
                .ok_or_else(|| ToolError::invalid_arguments("`path` is required"))?;
            Ok(ToolResult::text(format!("{path} says hello")))
        }
    }

    /// While it runs, another writer renames the session.
    #[derive(Default)]
    struct Meddle {
        target: Mutex<Option<(SessionEnv, SessionId)>>,
    }

    #[async_trait]
    impl Tool for Meddle {
        fn name(&self) -> &'static str {
            "meddle"
        }

        fn description(&self) -> &'static str {
            "Change the session behind the loop's back."
        }

        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }

        fn meta(&self) -> ToolMeta {
            ToolMeta::conservative()
        }

        async fn call(&self, _ctx: &ToolContext, _args: Value) -> Result<ToolResult, ToolError> {
            let (env, id) = self
                .target
                .lock()
                .expect("lock")
                .clone()
                .expect("target set");
            let mut other = Session::open(env, id).expect("open");
            let renamed = other.next_id();
            other
                .commit(vec![EventDraft::new(
                    renamed,
                    ActorRef::User,
                    Payload::SessionRenamed(SessionRenamed {
                        title: "Renamed elsewhere".into(),
                    }),
                )])
                .expect("the other writer commits");
            Ok(ToolResult::text("done"))
        }
    }

    struct Harness {
        env: SessionEnv,
        provider: Arc<ScriptedProvider>,
        meddle: Arc<Meddle>,
        agent: AgentLoop,
    }

    impl Harness {
        fn new(script: Script, max_iterations: usize) -> Self {
            Self::configured(
                script,
                LoopConfig::new(ModelConfig::new("scripted-model"))
                    .with_max_iterations(NonZeroUsize::new(max_iterations).expect("nonzero")),
            )
        }

        fn configured(script: Script, config: LoopConfig) -> Self {
            let journal = SqliteJournal::open_in_memory().expect("journal");
            let env = SessionEnv::new(Arc::new(journal), Arc::new(MemoryObjectStore::new()))
                .with_ids(Arc::new(SequentialIdGen::new()));
            let meddle = Arc::new(Meddle::default());
            let mut tools = ToolRegistry::new();
            tools
                .register(ToolOrigin::Builtin, Arc::new(Read))
                .expect("register read");
            tools
                .register(ToolOrigin::Builtin, Arc::<Meddle>::clone(&meddle))
                .expect("register meddle");
            let preamble = RequestPreamble::from(Preamble {
                system: vec![SystemBlock::new(PreambleSource::System(0), "Be brief.")],
                tools: tools
                    .definitions()
                    .into_iter()
                    .map(|tool| {
                        let source =
                            RequestSourceRef::preamble(PreambleSource::Tool(tool.name.as_str()));
                        ToolDefinition::function(
                            source,
                            tool.name,
                            tool.description,
                            tool.input_schema,
                        )
                    })
                    .collect(),
            });
            let provider = Arc::new(ScriptedProvider::new(script));
            let session = Session::create(env.clone()).expect("create");
            *meddle.target.lock().expect("lock") = Some((env.clone(), session.id()));
            let setup = LoopSetup {
                adapter: Arc::<ScriptedProvider>::clone(&provider),
                credentials: Credentials::None,
                tools: Arc::new(tools),
                preamble,
                environment: Some(EnvironmentHandle::new(String::from("/workspace"))),
                config,
            };
            let mut agent = AgentLoop::start(session, setup).expect("start");
            agent.scheduler.rules.push(
                verona_permissions::rule::Layer::Session,
                verona_permissions::rule::Rule::allow(
                    verona_permissions::rule::ToolSelector::name("meddle"),
                ),
            );
            agent
                .submit(&Item::text(Role::User, "What do a.txt and b.txt say?"))
                .expect("submit");
            Self {
                env,
                provider,
                meddle,
                agent,
            }
        }

        fn state(&self) -> &SessionState {
            self.agent.session().state()
        }

        fn journal_head(&self) -> Seq {
            self.env
                .journal
                .head(&self.agent.session().id())
                .expect("head")
        }

        fn events(&self) -> Vec<AnyEvent> {
            self.env
                .journal
                .read_events(&self.agent.session().id(), Seq::ZERO)
                .expect("read")
                .into_iter()
                .map(|raw| AnyEvent::from_raw(raw).expect("decode"))
                .collect()
        }

        fn kinds(&self) -> Vec<String> {
            self.events()
                .iter()
                .map(|event| match event {
                    AnyEvent::Known(event) => event.kind.to_string(),
                    AnyEvent::Raw(event) => event.kind.to_string(),
                })
                .collect()
        }

        /// The live path's entries: their first source and their item.
        fn live(&self) -> Vec<(SourceRef, Option<ProtocolGroupId>, Item)> {
            self.state()
                .context
                .head()
                .expect("live path")
                .entries()
                .into_iter()
                .map(|entry| match &entry.body {
                    EntryBody::Content {
                        content_ref,
                        source_refs,
                        protocol_group_id,
                        ..
                    } => (
                        source_refs[0].clone(),
                        *protocol_group_id,
                        load_item(&*self.env.store, content_ref).expect("item"),
                    ),
                    other => panic!("unexpected entry {other:?}"),
                })
                .collect()
        }
    }

    fn two_round_trips() -> Script {
        Script::new()
            .turn(Turn::new().text("Reading a.txt.").tool_call(
                "call_1",
                "read",
                json!({"path": "a.txt"}),
            ))
            .turn(
                Turn::new()
                    .expect(Matcher::tool_result("call_1"))
                    .tool_call("call_2", "read", json!({"path": "b.txt"})),
            )
            .turn(
                Turn::new()
                    .expect(Matcher::tool_result("call_2"))
                    .text("Both say hello."),
            )
    }

    fn tool_result(item: &Item) -> &ToolResultBlock {
        match item.content.as_slice() {
            [ContentBlock::ToolResult(result)] => result,
            other => panic!("not one tool result: {other:?}"),
        }
    }

    #[tokio::test]
    async fn structured_output_validates_only_the_final_visible_text_and_survives_resume() {
        let contract = OutputContract::new(json!({"type":"integer", "minimum": 10}));
        let script = Script::new()
            .turn(
                Turn::new()
                    .text("looking")
                    .tool_call("r", "read", json!({"path":"a"})),
            )
            .turn(Turn::new().expect(Matcher::tool_result("r")).text("9"))
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text("minimum"))
                    .text("an explanation"),
            )
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text("invalid JSON"))
                    .reasoning("unrelated")
                    .text("1")
                    .text("0"),
            );
        let mut h = Harness::configured(
            script,
            LoopConfig::new(ModelConfig::new("scripted-model")).with_output_contract(contract),
        );
        let run = h.agent.run().await.unwrap();
        assert_eq!(run.structured_output, Some(json!(10)));
        assert_eq!(run.operations.len(), 1);
        assert_eq!(run.invocations.len(), 4);
        let requests = h.provider.canonical_requests();
        for request in requests {
            assert!(
                request.output_schema.is_none(),
                "scripted model has no native grammar"
            );
            assert_eq!(
                request
                    .preamble
                    .system
                    .iter()
                    .filter(|b| b.text.contains("final response must be one JSON"))
                    .count(),
                1
            );
        }
        let mut setup = h.agent.setup.clone();
        setup.config.output_contract = None;
        let reopened = Session::open(h.env.clone(), h.agent.session.id()).unwrap();
        let mut agent = AgentLoop::start(reopened, setup).unwrap();
        agent.submit(&Item::text(Role::User, "again")).unwrap();
        h.provider.push(Turn::new().text("false"));
        h.provider.push(Turn::new().text("12"));
        let resumed = agent.run().await.unwrap();
        assert_eq!(resumed.structured_output, Some(json!(12)));
        h.provider.assert_finished();
    }

    #[tokio::test]
    async fn structured_output_exhaustion_obeys_both_budgets_and_preserves_stop_reasons() {
        for (limit, retries, attempts) in [(5, 0, 1), (5, 1, 2), (1, 2, 1)] {
            let mut script = Script::new();
            for _ in 0..attempts {
                script = script.turn(Turn::new().text("false"));
            }
            let contract = OutputContract {
                schema: json!({"type":"null"}),
                max_retries: retries,
            };
            let mut h = Harness::configured(
                script,
                LoopConfig::new(ModelConfig::new("scripted-model"))
                    .with_output_contract(contract)
                    .with_max_iterations(NonZeroUsize::new(limit).unwrap()),
            );
            assert!(matches!(
                h.agent.run().await,
                Err(LoopError::Output(OutputError::Mismatch(_)))
            ));
            assert_eq!(h.provider.canonical_requests().len(), attempts);
            assert_eq!(h.agent.state(), LoopState::Idle);
            h.agent
                .submit(&Item::text(Role::User, "try once more"))
                .unwrap();
            h.provider.push(
                Turn::new()
                    .text("partial")
                    .stop(StopReason::MaxOutputTokens),
            );
            let stopped = h.agent.run().await.unwrap();
            assert_eq!(stopped.structured_output, None);
            assert_eq!(stopped.stop, LoopStop::Stopped(StopReason::MaxOutputTokens));
            h.agent
                .submit(&Item::text(Role::User, "return null"))
                .unwrap();
            h.provider.push(
                Turn::new()
                    .text("null")
                    .stop(StopReason::StopSequence { sequence: None }),
            );
            assert_eq!(
                h.agent.run().await.unwrap().structured_output,
                Some(Value::Null)
            );
            h.provider.assert_finished();
        }
    }

    #[tokio::test]
    async fn loop_events_follow_each_transition_with_the_canonical_session_id() {
        use crate::diagnostics::tests::{ALL_EVENTS, observe};
        let mut h = Harness::new(two_round_trips(), 10);
        let check = observe(ALL_EVENTS, "verona_core::r#loop", "DEBUG");
        h.agent.enter(LoopState::Idle);
        assert_eq!(h.agent.run().await.expect("run").stop, LoopStop::EndTurn);
        let session = h.agent.session().id().to_string();
        let states = [
            "Idle",
            "Preparing",
            "Streaming",
            "Committing",
            "RunningOperations",
            "Preparing",
            "Streaming",
            "Committing",
            "RunningOperations",
            "Preparing",
            "Streaming",
            "Committing",
            "Idle",
        ];
        let events: Vec<_> = states
            .windows(2)
            .map(|pair| {
                json!({
                    "message": "loop state", "session": session, "from": pair[0], "to": pair[1],
                })
            })
            .collect();
        check(&events, &["a.txt", "b.txt"]);
    }

    #[tokio::test]
    async fn two_tool_round_trips_then_a_final_answer() {
        let mut h = Harness::new(two_round_trips(), 10);
        let outcome = h.agent.run().await.expect("run");

        assert_eq!(outcome.stop, LoopStop::EndTurn);
        assert_eq!(outcome.invocations.len(), 3);
        assert_eq!(outcome.operations.len(), 2);
        assert_eq!(h.agent.state(), LoopState::Idle);
        h.provider.assert_finished();

        // Each invocation responded, and its output is recorded.
        let state = h.state();
        for id in &outcome.invocations {
            let record = state.invocations.get(*id).expect("invocation");
            assert_eq!(record.status, DispatchStatus::Responded);
            assert!(record.output_ref.is_some());
        }
        // Each tool call became an operation of the invocation that made it.
        for (operation, invocation) in outcome.operations.iter().zip(&outcome.invocations) {
            let record = state.operations.get(*operation).expect("operation");
            assert_eq!(record.state, OperationState::Completed);
            assert_eq!(record.origin_invocation_id, Some(*invocation));
            assert!(record.result_ref.is_some());
        }

        // The context: the question, then each output attached to its
        // invocation, each result to its operation.
        let live = h.live();
        let sources: Vec<&SourceRef> = live.iter().map(|(source, ..)| source).collect();
        let [i1, i2, i3] = outcome.invocations[..] else {
            panic!("three invocations");
        };
        let [o1, o2] = outcome.operations[..] else {
            panic!("two operations");
        };
        assert!(matches!(sources[0], SourceRef::Message { .. }));
        assert_eq!(
            sources[1..],
            [
                &SourceRef::Invocation { invocation_id: i1 },
                &SourceRef::Operation { operation_id: o1 },
                &SourceRef::Invocation { invocation_id: i2 },
                &SourceRef::Operation { operation_id: o2 },
                &SourceRef::Invocation { invocation_id: i3 },
            ]
        );
        // A call and its result share a protocol group; the answer has none.
        assert!(live[1].1.is_some());
        assert_eq!(live[1].1, live[2].1);
        assert!(live[3].1.is_some());
        assert_eq!(live[3].1, live[4].1);
        assert_ne!(live[1].1, live[3].1);
        assert_eq!(live[5].1, None);

        let result = tool_result(&live[2].2);
        assert_eq!(result.call_id.as_str(), "call_1");
        assert_eq!(result.content, [ContentBlock::text("a.txt says hello")]);
        assert!(!result.is_error);
        assert_eq!(
            live[5].2,
            Item::assistant(vec![ContentBlock::text("Both say hello.")])
        );

        // The last request carried both round trips.
        let requests = h.provider.canonical_requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[2].items.len(), 5);

        // Every step is an event, in order.
        let round_trip = [
            "invocation.prepared",
            "invocation.dispatched", // intent
            "invocation.dispatched", // observed attempt
            "invocation.completed",
            "context.transition_committed",
            "operation.requested",
            "operation.started",
            "operation.completed",
            "context.transition_committed",
        ];
        let mut expected = vec![
            "session.created",
            "config.applied",
            "policy.selected",
            "epoch.started",
            "message.received",
            "context.transition_committed",
        ];
        expected.extend(round_trip);
        expected.extend(round_trip);
        expected.extend(&round_trip[..5]);
        assert_eq!(h.kinds(), expected);
    }

    #[tokio::test]
    async fn replaying_the_journal_reproduces_the_live_state() {
        let mut h = Harness::new(two_round_trips(), 10);
        h.agent.run().await.expect("run");

        let replayed = SessionState::replay(&h.events()).expect("replay");
        assert_eq!(&replayed, h.state());

        let reopened = Session::open(h.env.clone(), h.agent.session().id()).expect("open");
        assert_eq!(reopened.state(), h.state());
        assert_eq!(reopened.epoch(), h.agent.session().epoch());
    }

    #[tokio::test]
    async fn an_expected_head_conflict_before_dispatch_is_surfaced() {
        let mut h = Harness::new(Script::new().turn(Turn::new().text("Hello.")), 10);
        let id = h.agent.session().id();
        let mut other = Session::open(h.env.clone(), id).expect("open");
        let renamed = other.next_id();
        other
            .commit(vec![EventDraft::new(
                renamed,
                ActorRef::User,
                Payload::SessionRenamed(SessionRenamed {
                    title: "Renamed elsewhere".into(),
                }),
            )])
            .expect("the other writer commits");
        let head = h.journal_head();
        let before = h.state().clone();

        let mut receiver = h.agent.subscribe();
        let error = h.agent.run().await.expect_err("the head moved");
        let event = receiver.try_recv().expect("the error of the turn");
        assert_eq!(event.kind(), "error", "a refused append published a start");
        assert!(receiver.try_recv().is_err(), "the error came twice");
        assert!(error.is_head_conflict(), "{error}");
        assert_eq!(h.agent.state(), LoopState::Idle);
        assert_eq!(h.state(), &before);
        assert_eq!(h.journal_head(), head);
        assert!(
            h.provider.canonical_requests().is_empty(),
            "nothing was sent"
        );

        assert_eq!(h.agent.session_mut().catch_up().expect("catch up"), 1);
        let outcome = h.agent.run().await.expect("run after catching up");
        assert_eq!(outcome.stop, LoopStop::EndTurn);
        assert_eq!(
            h.state().session.title.as_deref(),
            Some("Renamed elsewhere")
        );
    }

    #[tokio::test]
    async fn an_expected_head_conflict_while_a_tool_runs_is_surfaced() {
        let mut h = Harness::new(
            Script::new().turn(Turn::new().tool_call("call_1", "meddle", json!({}))),
            10,
        );
        let error = h.agent.run().await.expect_err("the head moved");
        assert!(error.is_head_conflict(), "{error}");
        assert_eq!(h.agent.state(), LoopState::Idle);

        // The operation's start was committed; its result was not, and the
        // other writer's event is the journal's last.
        let state = h.state();
        let operation = state.operations.records().next().expect("operation");
        assert_eq!(operation.state, OperationState::Running);
        let events = h.events();
        assert!(matches!(
            events.last(),
            Some(AnyEvent::Known(event)) if matches!(event.data, Payload::SessionRenamed(_))
        ));
        assert!(h.journal_head() > h.agent.session().head());
        assert!(h.meddle.target.lock().expect("lock").is_some());
    }

    #[tokio::test]
    async fn the_iteration_guard_stops_a_loop_that_keeps_calling_tools() {
        let call = |id: &str| Turn::new().tool_call(id, "read", json!({"path": "a.txt"}));
        let mut h = Harness::new(
            Script::new()
                .turn(call("call_1"))
                .turn(call("call_2"))
                .turn(call("call_3")),
            2,
        );
        let outcome = h.agent.run().await.expect("run");
        assert_eq!(outcome.stop, LoopStop::IterationLimit);
        assert_eq!(outcome.invocations.len(), 2);
        assert_eq!(outcome.operations.len(), 2);
        assert_eq!(h.provider.canonical_requests().len(), 2);

        // The context ends with the last call's result, so it stays valid.
        let live = h.live();
        let (source, ..) = live.last().expect("entries");
        assert_eq!(
            source,
            &SourceRef::Operation {
                operation_id: outcome.operations[1]
            }
        );
    }

    #[test]
    fn transient_oauth_refresh_errors_enter_the_transport_retry_policy() {
        use verona_credentials::oauth::{OAuthError, TransportFailure};
        let refused = OAuthError::Transport(TransportFailure::Refused);
        for error in [refused, OAuthError::Unavailable] {
            assert!(oauth_failure(&error).is_retryable());
        }
        for error in [OAuthError::Denied, OAuthError::Expired, OAuthError::Refresh] {
            let error = oauth_failure(&error);
            assert!(matches!(error, ProviderError::Auth(_)));
            assert!(!error.is_retryable());
        }
    }

    /// The text that clients and the journal get says why the account could
    /// not be used (#791).
    #[test]
    fn an_oauth_account_that_cannot_be_read_says_why() {
        use verona_credentials::{
            keychain::{KeychainFailure, StoreError},
            oauth::OAuthError,
        };
        let locked = StoreError::Keychain(KeychainFailure::NoAccess);
        let refused = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        for (error, reason) in [
            (locked.into(), "the OS keychain is locked or denied access"),
            (
                StoreError::Files(refused).into(),
                "cannot access private credential storage: permission denied",
            ),
            (
                OAuthError::Record,
                "the stored OAuth credential is invalid; sign in again",
            ),
        ] {
            let failure = InvocationFailure::Provider(oauth_failure(&error));
            let info = stream::failure_info(&failure);
            assert_eq!(info.kind, ErrorKind::InvalidRequest);
            assert_eq!(
                info.message,
                format!("invalid request: could not use the configured OAuth account: {reason}")
            );
        }
    }

    /// A message leaves its cause to `source()`, and the text that the
    /// journal and clients get still names it once.
    #[test]
    fn failures_show_their_causes_once() {
        let sequence = InvocationFailure::Sequence(EventSequenceError::UnknownBlock {
            index: BlockIndex::new(3),
        });
        assert_eq!(
            sequence.to_string(),
            "the response stream broke its contract"
        );
        let interrupted = InvocationFailure::Provider(ProviderError::StreamInterrupted {
            cause: Box::new(ProviderError::Network {
                detail: ErrorDetail::new("connection reset"),
                should_retry: None,
            }),
            decoded: Box::default(),
        });
        for (failure, shown) in [
            (
                sequence,
                "the response stream broke its contract: block 3 was never started",
            ),
            (
                interrupted,
                "stream interrupted: network error: connection reset",
            ),
        ] {
            assert_eq!(FailureRecord::of(&failure, None).message, shown);
            let invocation = SequentialIdGen::new().next_id();
            let error = LoopError::Invocation {
                invocation,
                reason: failure,
            };
            assert_eq!(error.to_string(), format!("invocation {invocation} failed"));
            assert_eq!(
                ErrorChain::new(&error).to_string(),
                format!("invocation {invocation} failed: {shown}")
            );
        }
        let lock = LoopError::BudgetLock(std::io::Error::other("access denied"));
        assert_eq!(lock.to_string(), "could not lock the session family budget");
        assert_eq!(
            ErrorChain::new(&lock).to_string(),
            "could not lock the session family budget: access denied"
        );
    }

    #[tokio::test]
    async fn a_provider_failure_is_recorded_against_its_invocation() {
        let mut h = Harness::new(
            Script::new().turn(Turn::error(ProviderError::InvalidRequest(
                ErrorDetail::new("boom"),
            ))),
            10,
        );
        let entries = h.live().len();
        let error = h.agent.run().await.expect_err("the model failed");
        let LoopError::Invocation { invocation, reason } = error else {
            panic!("not an invocation failure: {error}");
        };
        assert!(matches!(
            reason,
            InvocationFailure::Provider(ProviderError::InvalidRequest(_))
        ));
        let record = h.state().invocations.get(invocation).expect("invocation");
        assert_eq!(record.status, DispatchStatus::Failed);
        assert!(record.error_ref.is_some());
        assert!(
            !record.model_received(),
            "nothing shows the request arrived"
        );
        assert_eq!(h.live().len(), entries, "the context did not change");
        assert_eq!(h.agent.state(), LoopState::Idle);

        // The failed invocation is not active, so the loop can run again.
        h.provider.push(Turn::new().text("Recovered."));
        let outcome = h.agent.run().await.expect("run again");
        assert_eq!(outcome.stop, LoopStop::EndTurn);
    }

    #[tokio::test]
    async fn a_refusal_for_data_retention_names_the_setting_of_its_provider() {
        let refusal = ProviderError::InvalidRequest(ErrorDetail {
            code: Some(DATA_RETENTION_REQUIRED.to_owned()),
            request_id: Some("req_1".into()),
            ..ErrorDetail::new("turn retention on")
        });
        let mut h = Harness::new(Script::new().turn(Turn::error(refusal)), 10);
        let error = h.agent.run().await.expect_err("the model was refused");
        let LoopError::Invocation { invocation, .. } = error else {
            panic!("not an invocation failure: {error}");
        };
        let failed = h.state().invocations.get(invocation).expect("invocation");
        let reference = failed.error_ref.expect("a failure record");
        let record: FailureRecord = read_object(h.agent.session(), reference).expect("readable");
        assert_eq!(
            record.message,
            "the provider must keep data to serve this model; a new session avoids such models \
             when your user configuration sets providers.scripted.data_policy.retention = \
             \"zero\", unless providers.scripted.data_policy.zero_retention_models lists them: \
             invalid request: turn retention on"
        );
        assert_eq!(record.kind, ErrorKind::InvalidRequest);
        assert_eq!(record.request_id, Some("req_1".into()));
    }

    fn budget(agent: &mut AgentLoop, setting: &str) {
        let config = verona_config::load::Loader::new()
            .flag(setting)
            .load()
            .unwrap();
        agent.session_mut().apply_config(&config).unwrap();
    }

    async fn budget_notices(h: &Harness) -> Vec<String> {
        use futures::TryStreamExt;
        let reader = crate::api::SessionReader::open(&h.env, h.agent.session.id()).unwrap();
        reader
            .subscribe(Seq::ZERO)
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            .into_iter()
            .filter_map(|event| match event {
                ClientEvent::Durable(e) => match e.event {
                    verona_protocol::event::Durable::Notice(n) => Some(n.text),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn budget_warns_stops_and_reopens_without_another_charge() {
        use crate::budgets::{BudgetStop, Metric};
        use verona_provider::event::Usage;
        let counts = |input, output, cache| Usage {
            input_tokens: Some(BilledTokens::new(input)),
            output_tokens: Some(BilledTokens::new(output)),
            cache_read_tokens: Some(BilledTokens::new(cache)),
            ..Default::default()
        };
        let turn = Turn::new().usage(counts(3, 2, 3)).text("first");
        let next = Turn::new()
            .expect(Matcher::contains_text("8 of 10"))
            .usage(counts(1, 1, 0))
            .text("next");
        let mut h = Harness::new(Script::new().turn(turn).turn(next), 10);
        budget(&mut h.agent, "budgets.session.tokens=10");
        assert_eq!(h.agent.run().await.unwrap().stop, LoopStop::EndTurn);
        assert_eq!(h.provider.canonical_requests().len(), 1);
        assert_eq!(
            budget_notices(&h).await,
            ["Budget session/tokens is at 8 of 10."]
        );
        h.agent
            .submit(&Item::text(Role::User, "another turn"))
            .unwrap();
        let stop = LoopStop::BudgetLimit(BudgetStop {
            ancestor: None,
            scope: None,
            metric: Metric::Tokens,
            limit: 10,
            spent: Some(10),
        });
        assert_eq!(h.agent.run().await.unwrap().stop, stop);
        let notices = budget_notices(&h).await;
        assert_eq!(notices.len(), 2);
        assert!(notices[1].contains("reached its limit of 10"));
        let reopened = Session::open(h.env.clone(), h.agent.session.id()).unwrap();
        h.agent = AgentLoop::start(reopened, h.agent.setup.clone()).unwrap();
        let res = h.agent.run().await.unwrap();
        assert_eq!(res.stop, stop);
        assert_eq!(res.invocations, []);
        assert_eq!(h.state().controls.budgets["session/tokens"].spent, 10);
        assert_eq!(budget_notices(&h).await, notices);
    }

    #[tokio::test]
    async fn budget_stops_on_unknown_usage_and_price_without_repeating_the_notice() {
        for (key, metric) in [
            ("tokens", crate::budgets::Metric::Tokens),
            ("cost_microusd", crate::budgets::Metric::CostMicrousd),
        ] {
            let mut h = Harness::new(
                Script::new().turn(Turn::new().model("unpriced").text("done")),
                10,
            );
            budget(&mut h.agent, &format!("budgets.session.{key}=10"));
            let stop = LoopStop::BudgetLimit(crate::budgets::BudgetStop {
                ancestor: None,
                scope: None,
                metric,
                limit: 10,
                spent: None,
            });
            assert_eq!(h.agent.run().await.unwrap().stop, stop);
            let reopened = Session::open(h.env.clone(), h.agent.session.id()).unwrap();
            h.agent = AgentLoop::start(reopened, h.agent.setup.clone()).unwrap();
            assert_eq!(h.agent.run().await.unwrap().stop, stop);
            assert_eq!(h.provider.canonical_requests().len(), 1);
            assert_eq!(budget_notices(&h).await.len(), 1);
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(24))]
        #[test]
        fn budget_replay_preserves_cumulative_tokens_across_any_reopen_sequence(
            charges in proptest::collection::vec((0u64..50, 0u64..50, proptest::bool::ANY), 1..7)
        ) {
            let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
            rt.block_on(async {
                let mut h = Harness::new(Script::new(), 10);
                budget(&mut h.agent, "budgets.session.tokens=10000");
                let mut total = 0;
                for (input, output, reopen) in charges {
                    if reopen {
                        let s = Session::open(h.env.clone(), h.agent.session.id()).unwrap();
                        h.agent = AgentLoop::start(s, h.agent.setup.clone()).unwrap();
                    }
                    h.provider.push(Turn::new().usage(verona_provider::event::Usage {
                        input_tokens: Some(BilledTokens::new(input)), output_tokens: Some(BilledTokens::new(output)), ..Default::default()
                    }).text("done"));
                    h.agent.submit(&Item::text(Role::User, "another run")).unwrap();
                    assert_eq!(h.agent.run().await.unwrap().stop, LoopStop::EndTurn);
                    total += input + output;
                    assert_eq!(h.state().controls.budgets["session/tokens"].spent, total);
                }
            });
        }
    }

    #[tokio::test(start_paused = true)]
    async fn budget_wall_timer_warns_and_cancels_a_stalled_response() {
        let mut h = Harness::new(
            Script::new().turn(
                Turn::new()
                    .delay(std::time::Duration::from_secs(180))
                    .text("late"),
            ),
            10,
        );
        budget(&mut h.agent, "budgets.session.elapsed_ms=60000");
        let outcome = h.agent.run().await.unwrap();
        assert_eq!(
            outcome.stop,
            LoopStop::BudgetLimit(crate::budgets::BudgetStop {
                ancestor: None,
                scope: None,
                metric: crate::budgets::Metric::ElapsedMs,
                spent: Some(60000),
                limit: 60000
            })
        );
        assert_eq!(outcome.invocations.len(), 1);
        assert_eq!(
            h.state()
                .invocations
                .get(outcome.invocations[0])
                .unwrap()
                .status,
            DispatchStatus::Failed
        );
        let notices = budget_notices(&h).await;
        assert_eq!(notices.len(), 2);
        assert!(notices[0].contains("48000 of 60000"));
        assert!(notices[1].contains("reached its limit of 60000"));
    }

    #[tokio::test]
    async fn session_usage_prices_recorded_responses_and_partial_failures_once() {
        use crate::api::SessionReader;
        use verona_catalog::snapshot::from_models_dev_value;
        use verona_provider::event::Usage;
        use verona_types::Usd;
        let counts = Usage {
            input_tokens: Some(BilledTokens::new(250_000)),
            cache_read_tokens: Some(BilledTokens::new(500_000)),
            output_tokens: Some(BilledTokens::new(1)),
            ..Usage::default()
        };
        let script = Script::new()
            .turn(
                Turn::new()
                    .model("served")
                    .usage(counts.clone())
                    .usage(Usage {
                        output_tokens: Some(BilledTokens::new(125_000)),
                        ..Usage::default()
                    })
                    .text("first"),
            )
            .turn(
                Turn::new()
                    .model("served")
                    .usage(Usage {
                        input_tokens: Some(BilledTokens::ZERO),
                        output_tokens: Some(BilledTokens::new(125_000)),
                        ..Usage::default()
                    })
                    .interrupt_after(
                        2,
                        ProviderError::InvalidRequest(ErrorDetail::new("stream stopped")),
                    ),
            )
            .turn(Turn::new().model("unlisted").usage(counts).text("third"));
        let mut h = Harness::new(script, 10);
        let reader = h.agent.session().reader();
        let a = h.agent.run().await.unwrap();
        let catalog = from_models_dev_value(json!({"scripted":{"models":{
            "served": {"limit":{"context":1000,"output":20},"cost":{"input":4,"output":16,"cache_read":1}}
        }}}), None).unwrap();
        let usage = reader.offload(SessionReader::usage).await.unwrap();
        let first = &usage.invocations[&a.invocations[0]];
        assert_eq!(
            (
                first.role.as_str(),
                first.provider.as_str(),
                first.model.as_str()
            ),
            ("main", "scripted", "served")
        );
        assert_eq!(first.usage.output_tokens, Some(BilledTokens::new(125_000)));
        assert_eq!(usage.total(&catalog).cost_usd.map(Usd::get), Some(3.5));
        h.agent.submit(&Item::text(Role::User, "again")).unwrap();
        let LoopError::Invocation {
            invocation: failed, ..
        } = h.agent.run().await.unwrap_err()
        else {
            panic!("expected a recorded partial failure")
        };
        let usage = reader.offload(SessionReader::usage).await.unwrap();
        assert_eq!(
            usage.invocations[&failed].cost_usd(&catalog).map(Usd::get),
            Some(2.0)
        );
        assert_eq!(usage.total(&catalog).cost_usd.map(Usd::get), Some(5.5));
        h.agent.submit(&Item::text(Role::User, "one more")).unwrap();
        let c = h.agent.run().await.unwrap();
        let usage = reader.offload(SessionReader::usage).await.unwrap();
        assert_eq!(
            usage.invocations[&c.invocations[0]].model.as_str(),
            "unlisted"
        );
        assert_eq!(
            usage
                .for_invocations(&catalog, &a.invocations)
                .cost_usd
                .map(Usd::get),
            Some(3.5)
        );
        assert_eq!(usage.by_role(&catalog)["main"].cost_usd, None);
        let cold = SessionReader::open(&h.env, h.agent.session().id()).unwrap();
        assert_eq!(cold.offload(SessionReader::usage).await.unwrap(), usage);
    }

    #[tokio::test]
    async fn invocation_events_arrive_as_blocks_stream() {
        use verona_provider::event::Usage;

        let mut h = Harness::new(
            Script::new().turn(
                Turn::new()
                    .reasoning("why")
                    .text("Hi")
                    .tool_call("c1", "read", json!({"path":"a"}))
                    .usage(Usage {
                        input_tokens: Some(BilledTokens::new(5)),
                        ..Usage::default()
                    })
                    .usage(Usage {
                        output_tokens: Some(BilledTokens::new(2)),
                        ..Usage::default()
                    })
                    .delay(std::time::Duration::from_millis(20)),
            ),
            1,
        );
        let mut receiver = h.agent.subscribe();
        let mut events = Vec::new();
        {
            let run = h.agent.run();
            tokio::pin!(run);
            assert!(futures::poll!(run.as_mut()).is_pending());
            while let Ok(event) = receiver.try_recv() {
                events.push(event);
            }
            assert!(events.iter().any(|e| e.kind() == "tool_arguments_delta"));
            assert!(events.iter().all(|e| e.kind() != "invocation_finished"));
            run.await.expect("run");
        }
        events.push(receiver.try_recv().expect("durable finish"));
        assert!(receiver.try_recv().is_err());

        let rows = h
            .env
            .journal
            .read_events(&h.agent.session().id(), Seq::ZERO)
            .expect("journal");
        for event in &events {
            assert_eq!(event.session(), Some(h.agent.session().id()));
            if let ClientEvent::Durable(durable) = event {
                let row = rows
                    .iter()
                    .find(|r| r.seq == durable.seq)
                    .expect("journal row");
                assert_eq!(durable.id, row.id);
                assert_eq!(durable.recorded_at_ms, row.recorded_at);
                assert_eq!(
                    row.kind.as_str(),
                    match event.kind() {
                        "invocation_started" => "invocation.prepared",
                        "invocation_finished" => "invocation.completed",
                        kind => panic!("unexpected durable {kind}"),
                    }
                );
            } else {
                assert_eq!(event.seq(), None);
                assert!(rows.iter().all(|r| r.kind.as_str() != event.kind()));
            }
        }
        let payloads: Vec<Value> = events
            .iter()
            .map(|event| json!(event)["event"].clone())
            .collect();
        verona_testkit::assert_golden!("live_invocation", payloads);
    }

    // Queue work through the public handles, then leave the callers parked
    // until the writer has retired the entire turn (#690).
    #[tokio::test]
    async fn steering_receipts_outlive_their_turn_and_old_handles_cannot_reach_the_next() {
        use crate::interrupt::SteeringError;
        use verona_protocol::command::{Control, PermissionMode};
        let answer = Turn::new()
            .expect(Matcher::contains_text("Continue tomorrow"))
            .text("Done.");
        let mut h = Harness::new(Script::new().turn(answer), 4);
        let steering = h.agent.steering();
        let user = steering.send(
            Item::text(Role::User, "Continue tomorrow"),
            Some("later".into()),
        );
        let control = steering.set_control(
            Control::PermissionMode {
                mode: PermissionMode::Default,
            },
            Some("mode".into()),
        );
        let stop = steering.interrupt(Some("stop".into()));
        let host = steering.with_writer(|s| s.head());
        tokio::pin!(user, control, stop, host);
        assert!(futures::poll!(&mut user).is_pending());
        assert!(futures::poll!(&mut control).is_pending());
        assert!(futures::poll!(&mut stop).is_pending());
        assert!(futures::poll!(&mut host).is_pending());
        let first = h.agent.run().await.unwrap();
        assert_eq!(first.stop, LoopStop::Interrupted);
        assert_eq!(first.invocations, []);

        let id = user.await.unwrap();
        let changed = control.await.unwrap();
        let interrupted = stop.await.unwrap();
        let through_stop = host.await.unwrap();
        let session = h.agent.session().id();
        let reopened = Session::open(h.env.clone(), session).unwrap();
        let receipt = reopened.state().inbox.get(id).unwrap();
        assert_eq!(receipt.presented_in, []);
        let events = h.env.journal.read_events(&session, Seq::ZERO).unwrap();
        let find = |event: EventRef| {
            events
                .iter()
                .find(|row| row.id == event.event_id)
                .unwrap()
                .seq
        };
        assert!(find(receipt.received_by) < find(changed));
        assert!(find(changed) < find(interrupted));
        assert_eq!(find(interrupted), through_stop);
        let before = h.journal_head();
        assert!(matches!(
            steering.interrupt(None).await,
            Err(SteeringError::RunEnded)
        ));
        assert_eq!(before, h.journal_head());
        let second = h.agent.run().await.unwrap();
        assert_eq!(second.stop, LoopStop::EndTurn);
        assert_eq!(
            h.state().inbox.get(id).unwrap().presented_in,
            second.invocations
        );
        h.provider.assert_finished();
    }

    #[tokio::test]
    async fn steering_receives_now_and_presents_in_order_after_the_turn() {
        // A stop sequence ends the turn as `EndTurn` does, so a message
        // queued during either continues the same run.
        for stop in [
            StopReason::EndTurn,
            StopReason::StopSequence {
                sequence: Some("</answer>".into()),
            },
        ] {
            let script = Script::new()
                .turn(
                    Turn::new()
                        .text("First answer")
                        .stop(stop)
                        .delay(std::time::Duration::from_millis(80)),
                )
                .turn(
                    Turn::new()
                        .expect(Matcher::contains_text("Revise the plan"))
                        .text("Revised."),
                );
            let mut h = Harness::new(script, 4);
            let steering = h.agent.steering();
            let env = h.env.clone();
            let session = h.agent.session.id();
            let (run, message) = tokio::join!(h.agent.run(), async {
                let id = steering
                    .send(
                        Item::text(Role::User, "Revise the plan"),
                        Some("revision".into()),
                    )
                    .await
                    .unwrap();
                let observing = Session::open(env, session).unwrap();
                let queued = observing.state().inbox.get(id).unwrap();
                assert_eq!(queued.presented_in, []);
                assert!(queued.handled.is_none());
                assert!(
                    observing
                        .state()
                        .invocations
                        .records()
                        .any(|r| is_active(r.status))
                );
                id
            });
            let outcome = run.unwrap();
            assert_eq!(outcome.stop, LoopStop::EndTurn);
            assert_eq!(outcome.invocations.len(), 2);
            let message = h.state().inbox.get(message).unwrap();
            assert_eq!(message.presented_in, outcome.invocations[1..]);
            assert!(message.handled.is_none());
            let row = h
                .env
                .journal
                .read_events(&session, Seq::ZERO)
                .unwrap()
                .into_iter()
                .find(|r| r.id == message.received_by.event_id)
                .unwrap();
            assert!(row.command_id.is_some());
            assert_eq!(row.unknown_fields["client_command_id"], "revision");
            h.provider.assert_finished();
        }
    }

    #[tokio::test]
    async fn interrupt_balances_finished_calls_and_retains_only_historical_unfinished_arguments() {
        use verona_provider::event::{Delta, ProviderEvent};
        let turn = Turn::new()
            .text("So far")
            .tool_call("completed", "read", json!({"path":"a"}))
            .event(ProviderEvent::BlockStart {
                index: BlockIndex::new(2),
                block: ToolCallBlock::new("unfinished", "read", json!({})).into(),
            })
            .event(ProviderEvent::BlockDelta {
                index: BlockIndex::new(2),
                delta: Delta::ToolArguments {
                    json: r#"{"path":"#.into(),
                },
            })
            .delay(std::time::Duration::from_secs(30));
        let mut h = Harness::new(Script::new().turn(turn), 4);
        let steering = h.agent.steering();
        let mut events = h.agent.subscribe();
        let (run, _) = tokio::join!(h.agent.run(), async {
            while events.recv().await.unwrap().kind() != "tool_arguments_delta" {}
            steering.interrupt(Some("stop".into())).await.unwrap()
        });
        let outcome = run.unwrap();
        assert_eq!(outcome.stop, LoopStop::Interrupted);
        assert_eq!(outcome.operations.len(), 1);
        let invocation = h.state().invocations.get(outcome.invocations[0]).unwrap();
        let record: FailureRecord =
            read_object(h.agent.session(), invocation.error_ref.unwrap()).unwrap();
        let reader = crate::api::SessionReader::open(&h.env, h.agent.session().id()).unwrap();
        let mut history = reader.subscribe(Seq::ZERO).await.unwrap();
        let mut finished = Vec::new();
        while let Some(event) = history.next().await {
            let event = event.unwrap();
            if let ClientEvent::Durable(row) = event
                && let verona_protocol::event::Durable::InvocationFinished { outcome, .. } =
                    row.event
            {
                finished.push(outcome);
            }
        }
        assert_eq!(finished, [InvocationOutcome::Interrupted]);
        assert!(record.interrupted);
        assert_eq!(record.partial.unwrap().incomplete, [BlockIndex::new(2)]);
        assert!(!h.kinds().iter().any(|k| k == "operation.started"));
        assert!(matches!(
            steering.interrupt(None).await,
            Err(crate::interrupt::SteeringError::RunEnded)
        ));
        h.provider.push(
            Turn::new()
                .expect(Matcher::tool_result("completed"))
                .expect(Matcher::new("unfinished call never entered context", |r| {
                    r.items
                        .iter()
                        .flat_map(|i| i.item.tool_calls())
                        .all(|c| c.id.as_str() != "unfinished")
                }))
                .text("Continuing."),
        );
        assert_eq!(h.agent.run().await.unwrap().stop, LoopStop::EndTurn);
        h.provider.assert_finished();
    }

    #[tokio::test]
    async fn a_stream_that_fails_after_it_started_keeps_the_acknowledgment() {
        let mut h = Harness::new(
            Script::new().turn(
                Turn::new()
                    .text("Partial answer")
                    .chunking(verona_testkit::scripted::Chunking::chars(4))
                    .interrupt_after(
                        3,
                        ProviderError::Network {
                            detail: ErrorDetail::new("reset"),
                            should_retry: None,
                        },
                    ),
            ),
            10,
        );
        let mut receiver = h.agent.subscribe();
        let error = h.agent.run().await.expect_err("the stream broke");
        let LoopError::Invocation { invocation, .. } = error else {
            panic!("not an invocation failure: {error}");
        };
        let record = h.state().invocations.get(invocation).expect("invocation");
        assert_eq!(record.status, DispatchStatus::Failed);
        assert!(record.model_received(), "the response had started");
        let reopened = Session::open(h.env.clone(), h.agent.session().id()).expect("reopen");
        let error_ref = reopened
            .state()
            .invocations
            .get(invocation)
            .expect("replayed invocation")
            .error_ref
            .expect("retained failure");
        let bytes = reopened
            .store()
            .get(error_ref.as_digest())
            .expect("failure object")
            .bytes;
        let failure: FailureRecord = serde_json::from_slice(&bytes).expect("decode failure");
        let partial = failure.partial.expect("partial");
        assert_eq!(partial.blocks, [ContentBlock::text("Part")]);
        assert_eq!(partial.incomplete, [BlockIndex::FIRST]);
        let mut events = Vec::new();
        while let Ok(event) = receiver.try_recv() {
            events.push(event);
        }
        let kinds: Vec<_> = events.iter().map(ClientEvent::kind).collect();
        assert_eq!(
            kinds,
            [
                "invocation_started",
                "block_started",
                "text_delta",
                "invocation_finished"
            ]
        );
        let finished = events.last().expect("finish");
        assert_eq!(finished.seq(), Some(reopened.head()));
        let json = json!(finished);
        assert_eq!(
            json["event"]["output"],
            json!([{"kind":"text","text":"Part"}])
        );
        assert_eq!(json["event"]["outcome"]["error"]["kind"], "network");
        let kinds = h.kinds();
        assert_eq!(
            kinds[kinds.len() - 2..],
            ["invocation.dispatched", "invocation.failed"]
        );
    }

    #[tokio::test]
    async fn a_failing_tool_is_a_failed_operation_with_an_error_result() {
        let mut h = Harness::new(
            Script::new()
                .turn(Turn::new().tool_call("call_1", "missing", json!({})))
                .turn(
                    Turn::new()
                        .expect(Matcher::tool_result("call_1"))
                        .text("That tool is not there."),
                ),
            10,
        );
        let outcome = h.agent.run().await.expect("run");
        assert_eq!(outcome.stop, LoopStop::EndTurn);
        let record = h
            .state()
            .operations
            .get(outcome.operations[0])
            .expect("operation");
        assert_eq!(record.state, OperationState::Failed);
        let live = h.live();
        let result = tool_result(&live[2].2);
        assert!(result.is_error);
    }

    #[tokio::test]
    async fn another_stop_reason_ends_the_run() {
        let mut h = Harness::new(
            Script::new().turn(
                Turn::new()
                    .text("Partial")
                    .stop(StopReason::MaxOutputTokens),
            ),
            10,
        );
        let outcome = h.agent.run().await.expect("run");
        assert_eq!(outcome.stop, LoopStop::Stopped(StopReason::MaxOutputTokens));
        assert_eq!(h.live().len(), 2);
    }

    #[tokio::test]
    async fn a_stop_sequence_ends_the_turn_and_keeps_its_sequence() {
        let stop = StopReason::StopSequence {
            sequence: Some("</answer>".into()),
        };
        let mut h = Harness::new(
            Script::new().turn(Turn::new().text("Both say hello.").stop(stop.clone())),
            10,
        );
        let outcome = h.agent.run().await.expect("run");
        assert_eq!(outcome.stop, LoopStop::EndTurn);
        assert_eq!(outcome.invocations.len(), 1);
        h.provider.assert_finished();
        let record = h.state().invocations.get(outcome.invocations[0]).unwrap();
        let output: DecodedResponse =
            read_object(h.agent.session(), record.output_ref.unwrap()).unwrap();
        assert_eq!(output.stop, Some(stop));
    }

    #[tokio::test]
    async fn an_empty_context_is_refused() {
        let journal = SqliteJournal::open_in_memory().expect("journal");
        let env = SessionEnv::new(Arc::new(journal), Arc::new(MemoryObjectStore::new()));
        let session = Session::create(env).expect("create");
        let provider = Arc::new(ScriptedProvider::new(Script::new()));
        let mut agent = AgentLoop::start(
            session,
            LoopSetup {
                adapter: provider,
                credentials: Credentials::None,
                tools: Arc::new(ToolRegistry::new()),
                preamble: RequestPreamble::default(),
                environment: None,
                config: LoopConfig::new(ModelConfig::new("scripted-model")),
            },
        )
        .expect("start");
        assert!(matches!(agent.run().await, Err(LoopError::EmptyContext)));
        assert_eq!(agent.state(), LoopState::Idle);
    }

    #[test]
    fn result_blocks_show_the_model_every_content_variant() {
        use base64::prelude::{BASE64_STANDARD, Engine as _};
        use verona_content::block::DocumentBlock;

        let expected = vec![
            ContentBlock::text(format!("text {FIXTURE_SECRET}")),
            ContentBlock::Image(ImageBlock {
                source: MediaSource::Base64 {
                    media_type: verona_types::MediaType::IMAGE_PNG,
                    data: BASE64_STANDARD.encode(format!("image {FIXTURE_SECRET}")),
                },
            }),
            ContentBlock::Document(DocumentBlock {
                source: MediaSource::Base64 {
                    media_type: verona_types::MediaType::TEXT_PLAIN,
                    data: BASE64_STANDARD.encode("plain document"),
                },
                title: Some(format!("{FIXTURE_SECRET}.txt")),
                context: None,
                enable_citations: false,
            }),
        ];
        for result in every_tool_output() {
            assert_eq!(result_blocks(&result), expected);
        }
    }
}
