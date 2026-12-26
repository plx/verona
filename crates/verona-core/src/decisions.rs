//! Configured decision points and their durable consultation records (#255).
//!
//! A host can call [`Registry::consult`] synchronously with its session writer,
//! or hand a [`Prepared`] to a worker. Only [`Completed::commit`] can release
//! an answer. It checks the current subject and relevant journal state again.
//! The return value is advice for an ordinary decision point. A tool proposal
//! is always observational. No answer or escalation grants authority.
//!
//! The engine uses two private, self-contained dataset records (spec 3.2,
//! 9.5, 17). A prepared input without a completion stays incomplete after a
//! crash. Replay reads immutable objects and never repeats a request.

mod context;
mod journal;
mod roles;
pub mod shadow;
#[cfg(test)]
mod tests;
pub mod turn;

use std::{collections::BTreeMap, sync::Arc};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error as _, Unexpected},
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use verona_decision::{
    answer::DecisionAnswer,
    backend::DecisionBackend,
    eval::run::{Observation, Status, questions_digest, rendered_digest},
    mode::{DecisionPointKey, DecisionPolicy},
    question::{DEFAULT_STATE_CHARS, DecisionQuestion},
    subq::{MODEL, SubqBackend},
};
use verona_model::{
    id::{PolicyId, Seq},
    refs::EventRef,
};
use verona_types::{Blake3Digest, Millis, ModelId, RoleId, time::Clock};

use crate::{
    roles::RoleProviders,
    session::{Session, SessionError},
};
use roles::{Binding, Call};

pub use context::{Boundary, Context, Subject};
pub use journal::{Record, records};
pub use roles::{APPROVAL_ASSESSMENT, LanguageRequest, RoleResolution, validate_config};

/// Errors setting up or durably recording a consultation. A provider failure
/// is recorded as an ordinary escalation instead.
#[derive(Debug, thiserror::Error)]
pub enum ConsultationError {
    /// Host decision settings failed validation.
    #[error(transparent)]
    Settings(#[from] verona_config::load::ConfigError),
    /// Invalid host role definitions or preferences.
    #[error(transparent)]
    Roles(#[from] verona_roles::config::RolesConfigError),
    /// An unknown decision point, backend, or invalid setting.
    #[error("invalid decision configuration for {0}")]
    Configuration(String),
    /// An approval assessment attempted to act on its answer.
    #[error("approval assessment {0} requires shadow = true and policy.mode = \"assist\"")]
    ApprovalPolicy(String),
    /// A live context is required to freeze a question.
    #[error("no selected context for this decision")]
    NoContext,
    /// The invocation is not present in the owning session.
    #[error("unknown invocation for this decision")]
    UnknownInvocation,
    /// The scheduler already recorded the authority decision on this tool.
    #[error("this operation already has a recorded request")]
    AlreadyRequested,
    /// A different session cannot accept this result.
    #[error("decision belongs to another session")]
    WrongSession,
    /// The immutable record could not be serialized or decoded.
    #[error("decision data")]
    Data(#[from] serde_json::Error),
    /// Frozen approval data failed the shared evaluator's checks.
    #[error(transparent)]
    Evaluation(#[from] verona_decision::eval::EvalError),
    /// The journal or object store failed.
    #[error(transparent)]
    Session(#[from] SessionError),
    /// A descriptor could not be read.
    #[error(transparent)]
    Object(#[from] crate::controls::SettingsError),
}

fn hash(value: &impl Serialize) -> Result<Blake3Digest, ConsultationError> {
    Ok(Blake3Digest::of(&serde_json::to_vec(value)?))
}

/// A point's intended use. No purpose grants permission to run a tool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    /// Advice subject to the ordinary mode and threshold. The reserved
    /// [`APPROVAL_ASSESSMENT`] key always retains its stricter checks.
    #[default]
    Ordinary,
    /// Evaluate a proposed action in shadow, with no language fallback.
    ApprovalAssessment,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    value == &T::default()
}

fn policy_id<'de, D: Deserializer<'de>>(de: D) -> Result<PolicyId, D::Error> {
    let text = String::deserialize(de)?;
    #[expect(
        clippy::map_err_ignore,
        reason = "the id's error repeats the text, which this error has with the expected form"
    )]
    text.parse().map_err(|_| {
        D::Error::invalid_value(
            Unexpected::Str(&text),
            &"a policy id such as `pol_route.suggest@1`",
        )
    })
}

/// One resolved, credential-free configuration entry. The host supplies
/// an already configured backend separately. No provider is enabled by default.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Point {
    /// Versioned identity of the host policy making this decision.
    #[serde(deserialize_with = "policy_id")]
    pub policy_id: PolicyId,
    /// Mode and confidence threshold for an ordinary decision.
    pub policy: DecisionPolicy,
    /// Exact [`DecisionBackend::name`] for a direct binding. Empty for a role.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub backend: String,
    /// Host decision role. Mutually exclusive with a direct backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<RoleId>,
    /// Version of the question's instructions and options.
    pub prompt_version: String,
    /// Total body characters, defaulting to 12,000.
    #[serde(default = "default_chars")]
    pub max_chars: usize,
    /// Upper bound on queue and service time together, from 1 ms to
    /// `u32::MAX` ms. Journals store it as a bare number.
    pub timeout_ms: Millis<1, { u32::MAX as u64 }>,
    /// Record the candidate without releasing its answer.
    #[serde(default)]
    pub shadow: bool,
    /// Apply approval restrictions to a custom point name as well.
    #[serde(default, skip_serializing_if = "is_default")]
    pub purpose: Purpose,
}

fn default_chars() -> usize {
    DEFAULT_STATE_CHARS
}

/// An explicitly provided implementation. The Snap adapter exposes richer
/// transport evidence than the portable typed response.
#[derive(Clone, Debug)]
pub enum Backend {
    /// Any implementation of the standard decision interface.
    Portable(Arc<dyn DecisionBackend>),
    /// Pinned Snap transport with sanitized wire data and usage.
    Snap(Arc<SubqBackend>),
}

impl Backend {
    fn name(&self) -> &str {
        match self {
            Self::Portable(backend) => backend.name(),
            Self::Snap(backend) => backend.name(),
        }
    }

    // A portable backend has no model id of its own, so its name is
    // recorded as the requested model.
    fn model(&self) -> ModelId {
        match self {
            Self::Portable(backend) => ModelId::new(backend.name()),
            Self::Snap(_) => ModelId::new(MODEL),
        }
    }
}

/// Immutable configuration, keyed by decision point. Construct once from
/// resolved settings, independent of any credentials or files read on replay.
#[derive(Clone, Debug, Default)]
pub struct Registry {
    points: BTreeMap<DecisionPointKey, (Point, Binding)>,
}

/// Exact preparation, persisted before consulting the backend.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// Stable key from the configuration.
    pub point: DecisionPointKey,
    /// Effective policy, thresholds and model selection.
    pub config: Point,
    /// Requested model, absent when no provider could serve the role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
    /// The frozen role choice and explanation, absent for a direct binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<RoleResolution>,
    /// Version of the context renderer.
    pub builder_version: String,
    /// Last event applied before capturing the decision.
    pub through_seq: Seq,
    /// Live context, controls, grants and inbox identity.
    pub boundary: Boundary,
    /// Exact subject, including original tool arguments when present.
    pub subject: Subject,
    /// Retained sections and any omissions.
    pub context: Context,
    /// Sampling and pre-action data for native shadow capture, when enabled.
    /// Only the rendered input in `context` goes to the backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<Box<shadow::Capture>>,
    /// BLAKE3 of the exact rendered state bytes.
    pub state_hash: Blake3Digest,
    /// Instructions and ordered options.
    pub question: DecisionQuestion,
    /// BLAKE3 of the ordered question array, as in offline evaluation.
    pub questions_hash: Blake3Digest,
}

/// How the candidate was treated. A recorded answer may be useful for
/// analysis even when the engine could not use it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// A current, sufficiently confident answer at an ordinary point.
    Used,
    /// A valid answer below the configured threshold.
    BelowThreshold,
    /// No valid, on-time prediction. See the observation's status.
    Unavailable,
    /// A cap or an unavailable block prevented a complete representation.
    Incomplete,
    /// The caller, controls, inbox or action changed while waiting.
    Stale,
    /// Observation only, regardless of confidence.
    Shadow,
    /// The selected context contains untrusted observations. The engine
    /// retained the response as evidence and withheld it from the caller.
    Untrusted,
}

/// A terminal record. Only [`Self::answer`] returns usable advice.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResultRecord {
    /// The preparation event. The journal also preserves this causal edge.
    pub prepared: EventRef,
    /// Typed response and sanitized transport evidence, separately from use.
    pub observation: Observation,
    /// Whether this answer was used and why.
    pub disposition: Disposition,
}

impl ResultRecord {
    /// The admitted answer, or `None` for every escalation and observation.
    #[must_use]
    pub fn answer(&self) -> Option<&DecisionAnswer> {
        if self.disposition != Disposition::Used {
            return None;
        }
        self.observation.response.as_ref()?.answers.first()
    }
}

impl Registry {
    /// Read `decision.points` from host settings. A project cannot opt its
    /// users into a provider or lower their configured threshold. Only the
    /// supplied backends can be selected.
    ///
    /// # Errors
    /// Invalid host configuration or any error from [`Self::new`].
    pub fn from_config(
        config: &verona_config::load::Config,
        backends: impl IntoIterator<Item = Backend>,
    ) -> Result<Self, ConsultationError> {
        Self::from_config_with_roles(
            config,
            backends,
            RoleProviders::new(verona_catalog::model::Catalog::default()),
        )
    }

    /// Resolve configured points against named, host-provided backends.
    ///
    /// # Errors
    /// Rejects duplicate backend names, unresolved points or invalid limits.
    /// Use [`Self::from_config`] to resolve named roles from host settings.
    pub fn new(
        config: BTreeMap<DecisionPointKey, Point>,
        backends: impl IntoIterator<Item = Backend>,
    ) -> Result<Self, ConsultationError> {
        Self::bind(config, backends, None)
    }

    /// Freeze one point's live input and durably record it. A worker may run
    /// the returned request without borrowing the session or its writer.
    ///
    /// # Errors
    /// Rejects unknown points or stale identities, or a failed journal write.
    pub fn prepare(
        &self,
        session: &mut Session,
        point: &DecisionPointKey,
        subject: &Subject,
        question: DecisionQuestion,
    ) -> Result<Prepared, ConsultationError> {
        self.prepare_for(session, point, subject, question, None, None)
    }

    fn prepare_for(
        &self,
        session: &mut Session,
        point: &DecisionPointKey,
        subject: &Subject,
        question: DecisionQuestion,
        capture: Option<Box<shadow::Capture>>,
        secrets: Option<&verona_telemetry::init::SecretList>,
    ) -> Result<Prepared, ConsultationError> {
        let (key, (config, binding)) = self
            .points
            .get_key_value(point)
            .ok_or_else(|| ConsultationError::Configuration(point.to_string()))?;
        if subject
            .operation()
            .is_some_and(|id| session.state().operations.get(id).is_some())
        {
            return Err(ConsultationError::AlreadyRequested);
        }
        let boundary = Boundary::capture(session, subject)?;
        let (context, builder) = if let Some(sample) = &capture {
            (
                sample.context(config.max_chars)?,
                verona_decision::eval::BUILDER_VERSION,
            )
        } else {
            (
                Context::capture(session, subject, config.max_chars, secrets)?,
                "live-context-v1",
            )
        };
        let (model, resolution, call) = binding.prepare(session, subject, &context, &question)?;
        let request = Request {
            point: key.clone(),
            config: config.clone(),
            model,
            resolution,
            builder_version: builder.into(),
            capture,
            through_seq: session.head(),
            boundary,
            subject: subject.clone(),
            state_hash: rendered_digest(&context.state),
            context,
            questions_hash: questions_digest(std::slice::from_ref(&question))?,
            question,
        };
        let event = journal::prepare(session, &request)?;
        Ok(Prepared {
            request,
            event,
            call,
            clock: Arc::clone(&session.env().clock),
            queued: Instant::now(),
            cancelled: session.state().controls.cancellation.is_some(),
        })
    }

    /// Consult and record one point while the caller owns the session writer.
    /// For background observation use [`Self::prepare`] and commit separately.
    ///
    /// # Errors
    /// As for [`Self::prepare`] and [`Completed::commit`].
    pub async fn consult(
        &self,
        session: &mut Session,
        point: &DecisionPointKey,
        subject: &Subject,
        question: DecisionQuestion,
        cancel: &CancellationToken,
    ) -> Result<ResultRecord, ConsultationError> {
        self.prepare(session, point, subject, question)?
            .run(cancel)
            .await?
            .commit(session, subject)
    }
}

/// A single-use durable preparation. Dropping it leaves an incomplete record.
#[derive(Debug)]
pub struct Prepared {
    request: Request,
    event: EventRef,
    call: Call,
    clock: Arc<dyn Clock>,
    queued: Instant,
    cancelled: bool,
}

/// A worker result awaiting revalidation by the originating session writer.
#[derive(Debug)]
pub struct Completed {
    request: Request,
    record: ResultRecord,
    deadline: Instant,
    cancel: CancellationToken,
}

impl Prepared {
    /// Identity of this preparation, available even if the worker is lost.
    #[must_use]
    pub const fn id(&self) -> EventRef {
        self.event
    }

    /// Query a backend within the configured deadline. Cancellation, timeouts,
    /// missing content and provider errors all produce a record for the writer.
    ///
    /// # Errors
    /// Only encoding transport evidence can fail. No answer is released here.
    pub async fn run(self, cancel: &CancellationToken) -> Result<Completed, ConsultationError> {
        let id = self.event.event_id.to_string();
        let deadline = self.queued + self.request.config.timeout_ms.duration();
        let start = Instant::now();
        let started = self.clock.now();
        let mut observation = if self.cancelled || cancel.is_cancelled() {
            Observation::empty(id, Status::Cancelled)
        } else if self.request.context.unavailable {
            Observation::empty(id, Status::Skipped)
        } else if start >= deadline {
            Observation::empty(id, Status::Timeout)
        } else {
            tokio::select! {
                biased;
                () = cancel.cancelled() => Observation::empty(id.clone(), Status::Cancelled),
                () = tokio::time::sleep_until(deadline) => Observation::empty(id.clone(), Status::Timeout),
                evidence = self.ask(&id, cancel) => evidence?,
            }
        };
        observation.started_ms = started;
        observation.ended_ms = self.clock.now();
        observation.queued = start.saturating_duration_since(self.queued);
        observation.elapsed = start.elapsed();
        Ok(Completed {
            request: self.request,
            record: ResultRecord {
                prepared: self.event,
                observation,
                disposition: Disposition::Unavailable,
            },
            deadline,
            cancel: cancel.clone(),
        })
    }

    async fn ask(
        &self,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<Observation, ConsultationError> {
        let state = &self.request.context.state;
        let questions = std::slice::from_ref(&self.request.question);
        match &self.call {
            Call::Decision(Backend::Portable(backend)) => {
                Ok(Observation::query(id, backend.as_ref(), state, questions).await)
            }
            Call::Decision(Backend::Snap(backend)) => Ok(Observation::from_snap(
                id,
                backend.evaluate(state, questions, cancel).await,
            )?),
            Call::Language(model) => Ok(model.answer(id, &self.request.question, cancel).await),
            Call::Skipped(status) => Ok(Observation::empty(id.to_owned(), *status)),
        }
    }
}

impl Completed {
    /// Recheck the current subject, policy inputs, cancellation and deadline.
    /// Commit the observation before returning any usable answer. If another
    /// writer wins the append race no advice is returned.
    ///
    /// # Errors
    /// Rejects another session, a failed catch-up or a failed expected-head
    /// append. An input without a result stays visible in the journal.
    pub fn commit(
        self,
        session: &mut Session,
        current: &Subject,
    ) -> Result<ResultRecord, ConsultationError> {
        if self.record.prepared.session_id != session.id() {
            return Err(ConsultationError::WrongSession);
        }
        session.catch_up()?;
        self.record_current(session, current)
    }

    // Scheduler observations never advance a writer past a concurrent change
    // to the authority snapshot. A conflicting append leaves an incomplete
    // record for the original writer.
    fn record_current(
        mut self,
        session: &mut Session,
        current: &Subject,
    ) -> Result<ResultRecord, ConsultationError> {
        self.record.disposition = self.disposition(session, current)?;
        journal::complete(session, &self.request, &self.record)?;
        Ok(self.record)
    }

    fn disposition(
        &self,
        session: &Session,
        current: &Subject,
    ) -> Result<Disposition, ConsultationError> {
        let request = &self.request;
        if current != &request.subject
            || current
                .operation()
                .is_some_and(|id| session.state().operations.get(id).is_some())
            || Boundary::capture(session, current)? != request.boundary
        {
            return Ok(Disposition::Stale);
        }
        if request.context.unavailable
            || request.context.state.is_truncated()
            || request.context.omitted_blocks > 0
        {
            return Ok(Disposition::Incomplete);
        }
        let obs = &self.record.observation;
        if obs.status != Status::Answered {
            return Ok(Disposition::Unavailable);
        }
        if self.cancel.is_cancelled() || Instant::now() >= self.deadline {
            return Ok(Disposition::Stale);
        }
        if request.config.shadow || current.operation().is_some() {
            return Ok(Disposition::Shadow);
        }
        if request.context.untrusted {
            return Ok(Disposition::Untrusted);
        }
        let Some(answer) = obs.response.as_ref().and_then(|r| r.answers.first()) else {
            return Ok(Disposition::Unavailable);
        };
        if request
            .config
            .policy
            .resolve(&request.question, Ok(answer.clone()))
            .is_use()
        {
            Ok(Disposition::Used)
        } else {
            Ok(Disposition::BelowThreshold)
        }
    }
}
