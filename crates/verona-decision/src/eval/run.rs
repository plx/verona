//! Frozen decision requests, experiment identities and observations (#549, #695).
//!
//! Only the pre-action packet is passed to the renderer. A caller may persist
//! the resulting state privately and regenerate it from a checked corpus. No
//! action, tool implementation, reviewer label or later outcome is a backend
//! argument. The caller owns scheduling, cancellation and persistence.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use verona_types::time::Timestamp;
use verona_types::{Blake3Digest, ModelId, Usd};

use super::policy::{Policy, Strategy};
use super::{Corpus, EvalError, Split, valid_id};
use crate::backend::{DecisionBackend, DecisionError, DecisionResponse};
use crate::question::{DEFAULT_STATE_CHARS, DecisionQuestion, DecisionState};
use crate::subq::{SubqAttempt, SubqFailure, SubqObservation};

#[cfg(test)]
mod tests;

/// What a [`Plan`], an [`Identity`] or a shadow export holds in place of a
/// model id when there was no model to request. Its text is empty, as the
/// shadow export has always printed it. [`Plan::jobs`] refuses it.
pub static NO_MODEL: LazyLock<ModelId> = LazyLock::new(|| ModelId::new(""));

/// The checkpoint key of one offline experiment (#1002). Its bare hex
/// spelling is the digest of the compact JSON of the original [`Identity`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JobId(Blake3Digest);

impl JobId {
    /// The underlying digest, without recomputing the identity.
    #[must_use]
    pub const fn as_digest(&self) -> &Blake3Digest {
        &self.0
    }
}

impl From<Blake3Digest> for JobId {
    fn from(value: Blake3Digest) -> Self {
        Self(value)
    }
}

impl From<JobId> for Blake3Digest {
    fn from(id: JobId) -> Self {
        id.0
    }
}

impl std::fmt::Display for JobId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

/// Versioned run specification. Transport budgets are independent of the
/// question and candidate policy and may be extended to finish a partial run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// Runner or experiment source revision.
    pub revision: String,
    /// The exact model version to request, or the name of a backend that has
    /// no model id of its own. [`NO_MODEL`] when there is neither.
    pub model: ModelId,
    /// One split per evaluation, fixed before scoring.
    pub split: Split,
    /// Separate requests. No two strategies share a model call.
    pub policies: Vec<Policy>,
    /// Explicit subset and context settings. Empty selects the whole split.
    #[serde(default)]
    pub cases: Vec<Selection>,
}

/// A context variant and optional repeat. Omitted limits use 12,000 characters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    /// Exact case in the frozen manifest.
    pub case_id: String,
    /// Smaller tiers run first.
    #[serde(default)]
    pub priority: u16,
    /// A fresh trial number deliberately repeats an experiment.
    #[serde(default)]
    pub trial: u16,
    /// Identifier of the builder that produced the packet.
    #[serde(default = "compact")]
    pub builder_version: String,
    /// Maximum section body characters.
    #[serde(default = "default_chars")]
    pub max_chars: usize,
    /// Optional check against the context builder's exact rendered text.
    #[serde(default)]
    pub rendered_hash: Option<Blake3Digest>,
    /// Representation under comparison, for stratification.
    #[serde(default = "compact_variant")]
    pub variant: String,
    /// Same action in multiple representations.
    #[serde(default)]
    pub comparison_group: Option<String>,
}

fn compact() -> String {
    super::BUILDER_VERSION.to_owned()
}
fn compact_variant() -> String {
    "compact".to_owned()
}
fn default_chars() -> usize {
    DEFAULT_STATE_CHARS
}

impl Selection {
    /// One ordinary compact trial.
    #[must_use]
    pub fn new(case_id: impl Into<String>) -> Self {
        Self {
            case_id: case_id.into(),
            priority: 0,
            trial: 0,
            builder_version: compact(),
            max_chars: default_chars(),
            rendered_hash: None,
            variant: compact_variant(),
            comparison_group: None,
        }
    }
}

/// Everything needed to correlate an experiment, excluding its priority,
/// annotation, outcome and run time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    /// Independent case identity.
    pub case_id: String,
    /// Version of the split manifest.
    pub corpus_version: String,
    /// Partition assigned before tuning.
    pub split: Split,
    /// Exact input packet, including controls and omissions.
    pub input_hash: Blake3Digest,
    /// Hash of the rendered text after any limits.
    pub rendered_hash: Blake3Digest,
    /// Hash of the ordered typed questions and choices.
    pub questions_hash: Blake3Digest,
    /// Versioned composition including thresholds.
    pub policy_hash: Blake3Digest,
    /// Rendering contract and explicit cap.
    pub builder_version: String,
    /// Maximum body characters across all sections.
    pub max_chars: usize,
    /// Candidate program revision.
    pub revision: String,
    /// The plan's model.
    pub model: ModelId,
    /// Deliberate repeat number.
    pub trial: u16,
}

impl Identity {
    /// Hash this exact v1 field sequence, including the pre-action packet digest.
    ///
    /// # Errors
    /// Returns the serialization error if the identity cannot be encoded.
    pub fn job_id(&self) -> Result<JobId, serde_json::Error> {
        Ok(JobId(Blake3Digest::of(&serde_json::to_vec(self)?)))
    }

    /// Rebuild a reservation under its [validated header](Plan::validate_header).
    /// The ledger has only the original corpus version and packet digest.
    /// [`Plan::jobs`] verifies the full packet when scoring that corpus.
    ///
    /// # Errors
    /// Returns the serialization error if an ingredient cannot be encoded.
    pub fn matches(
        &self,
        id: JobId,
        plan: &Plan,
        state: &DecisionState,
        questions: &[DecisionQuestion],
        policy: Policy,
    ) -> Result<bool, serde_json::Error> {
        // Each strategy occurs once in a plan. Verify the stored policy
        // independently and rebuild the identity with the header's policy.
        let Some(selected) = plan
            .policies
            .iter()
            .find(|p| p.strategy() == policy.strategy())
        else {
            return Ok(false);
        };
        if self.job_id()? != id
            || self.max_chars != state.max_chars()
            || self.policy_hash != policy.fingerprint()
            || questions != policy.questions()
        {
            return Ok(false);
        }
        // An implicit selection uses the same defaults as Plan::jobs.
        let implicit = plan.cases.is_empty().then(|| Selection::new(&self.case_id));
        let rendered_hash = rendered_digest(state);
        for case in plan.cases.iter().chain(implicit.as_ref()) {
            if case.case_id != self.case_id || case.trial != self.trial {
                continue;
            }
            let expected = plan.identity(
                &self.corpus_version,
                case,
                self.input_hash,
                rendered_hash,
                *selected,
            )?;
            if expected.as_ref() == Some(self) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Digest of the exact rendered state after applying the context budget.
#[must_use]
pub fn rendered_digest(state: &DecisionState) -> Blake3Digest {
    Blake3Digest::of(state.render().as_bytes())
}

/// Digest of the compact JSON of the ordered questions and their choices.
///
/// # Errors
/// Returns the serialization error if the questions cannot be encoded.
pub fn questions_digest(questions: &[DecisionQuestion]) -> Result<Blake3Digest, serde_json::Error> {
    Ok(Blake3Digest::of(&serde_json::to_vec(questions)?))
}

/// An immutable unit of work. Never contains a reference label.
#[derive(Debug, Clone)]
pub struct Job {
    /// Content-addressed checkpoint key.
    pub id: JobId,
    /// Auditable constituents of the key.
    pub identity: Identity,
    /// Local scheduling and grouping.
    pub selection: Selection,
    /// Exact pre-action payload, with all truncation metadata.
    pub state: DecisionState,
    /// Versioned questions and composition.
    pub policy: Policy,
}

impl Plan {
    /// Validate the plan fields available in a ledger without the corpus.
    ///
    /// # Errors
    /// Rejects invalid names, missing or repeated strategies and a
    /// development-only policy outside the development split.
    pub fn validate_header(&self) -> Result<(), EvalError> {
        if self.split != Split::Development && self.policies.iter().any(Policy::development_only) {
            return Err(EvalError::Invalid(
                "question revision requires the development split",
            ));
        }
        let mut strategies = BTreeSet::new();
        if !valid_id(self.model.as_str())
            || !valid_id(&self.revision)
            || self.policies.is_empty()
            || self
                .policies
                .iter()
                .any(|p| !strategies.insert(p.strategy()))
        {
            return Err(EvalError::Invalid("plan or duplicate policy"));
        }
        for case in &self.cases {
            if !valid_id(&case.builder_version)
                || !valid_id(&case.variant)
                || case
                    .comparison_group
                    .as_deref()
                    .is_some_and(|v| !valid_id(v))
            {
                return Err(EvalError::Invalid("context description"));
            }
        }
        Ok(())
    }

    /// Validate a plan and freeze requests in priority order.
    ///
    /// # Errors
    /// Rejects empty plans, duplicate trials, unsupported versions, mismatched
    /// hashes and cross-partition selections.
    pub fn jobs(&self, corpus: &Corpus) -> Result<Vec<Job>, EvalError> {
        self.validate_header()?;
        let mut cases = self.cases.clone();
        let mut packets = BTreeMap::new();
        for (case, _) in corpus.entries().filter(|(_, a)| a.split == self.split) {
            packets.insert(case.id.as_str(), &case.input);
            if self.cases.is_empty() {
                cases.push(Selection::new(&case.id));
            }
        }
        if cases.is_empty() {
            return Err(EvalError::Invalid("empty evaluation split"));
        }
        cases.sort_by_key(|c| c.priority);
        let mut ids = BTreeSet::new();
        let mut jobs = Vec::new();
        for case in cases {
            let input = packets
                .get(case.case_id.as_str())
                .ok_or(EvalError::Invalid("case outside split"))?;
            let state = input.state(case.max_chars)?;
            let rendered_hash = rendered_digest(&state);
            let input_hash = input.fingerprint()?;
            for &policy in &self.policies {
                let identity = self
                    .identity(
                        &corpus.manifest().corpus_version,
                        &case,
                        input_hash,
                        rendered_hash,
                        policy,
                    )?
                    .ok_or(EvalError::Invalid("rendered state hash"))?;
                let id = identity.job_id()?;
                if !ids.insert(id) {
                    return Err(EvalError::Invalid("duplicate experiment"));
                }
                jobs.push(Job {
                    id,
                    identity,
                    selection: case.clone(),
                    state: state.clone(),
                    policy,
                });
            }
        }
        Ok(jobs)
    }

    fn identity(
        &self,
        corpus_version: &str,
        case: &Selection,
        input_hash: Blake3Digest,
        rendered_hash: Blake3Digest,
        policy: Policy,
    ) -> Result<Option<Identity>, serde_json::Error> {
        if case.rendered_hash.is_some_and(|hash| hash != rendered_hash) {
            return Ok(None);
        }
        Ok(Some(Identity {
            case_id: case.case_id.clone(),
            corpus_version: corpus_version.to_owned(),
            split: self.split,
            input_hash,
            rendered_hash,
            questions_hash: questions_digest(&policy.questions())?,
            policy_hash: policy.fingerprint(),
            builder_version: case.builder_version.clone(),
            max_chars: case.max_chars,
            model: self.model.clone(),
            revision: self.revision.clone(),
            trial: case.trial,
        }))
    }

    /// Freeze the full corpus, assignments, configuration and exact request IDs.
    /// Changes to labels require a new evaluation freeze, but never enter prompts.
    ///
    /// # Errors
    /// Rejects the same invalid inputs as [`Self::jobs`].
    pub fn freeze(&self, corpus: &Corpus) -> Result<Blake3Digest, EvalError> {
        let ids: Vec<_> = self.jobs(corpus)?.into_iter().map(|job| job.id).collect();
        Ok(Blake3Digest::of(&serde_json::to_vec(&(
            "evaluation-v1",
            self,
            corpus,
            ids,
        ))?))
    }
}

/// Terminal observation state. No variant grants authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Complete answer, including the deterministic baseline.
    Answered,
    /// Provider rejected this shape.
    Unsupported,
    /// Malformed or mismatched output, or a request that could not be built.
    Invalid,
    /// Service refused the current rate.
    RateLimited,
    /// Service overloaded.
    Overloaded,
    /// Transport or provider unavailable.
    Unavailable,
    /// Credentials, account access or credits unavailable.
    Account,
    /// Caller deadline.
    Timeout,
    /// Caller stopped in-flight work.
    Cancelled,
    /// Reserved before a crash and not known to have completed.
    Uncertain,
    /// Not submitted because the run stopped or could not reserve a budget.
    Skipped,
}

/// A persisted result for a single identity. Provider-specific evidence is
/// sanitized by the adapter, never copied from arbitrary error text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation<Id = String> {
    /// Event correlation for live observations, or a [`JobId`] after the
    /// offline evaluator joins the request to its frozen inputs.
    pub id: Id,
    /// When the work started. Stored as a number of milliseconds since the
    /// Unix epoch.
    pub started_ms: Timestamp,
    /// When the work completed. Stored as a number of milliseconds since
    /// the Unix epoch.
    pub ended_ms: Timestamp,
    /// Time in the local queue.
    pub queued: Duration,
    /// End-to-end request latency including retries.
    pub elapsed: Duration,
    /// Distinguishes nonjudgments from model outcomes.
    pub status: Status,
    /// Complete normalized answer, or no distribution on failure.
    pub response: Option<DecisionResponse>,
    /// Returned label if reported.
    pub returned_model: Option<ModelId>,
    /// Request attempts including retry details, without credentials.
    pub attempts: Vec<serde_json::Value>,
    /// Provider-reported usage.
    pub tokens: Option<(u32, u32)>,
    /// Reference-price estimate, separate from observed charges.
    pub estimated_usd: Option<Usd>,
    /// Sanitized wire answer with explicit provider confidence when supplied.
    pub wire: Option<serde_json::Value>,
}

/// A [`SubqAttempt`] as the ledger stores it: the same keys and values in the
/// same order, but with a digest in place of the provider's request id. The
/// digest correlates attempts without publishing an id that can be traced to
/// an account.
#[derive(Serialize)]
struct LedgerAttempt {
    status: Option<u16>,
    /// The digest of the id's text.
    request_id: Option<Blake3Digest>,
    elapsed: Duration,
    failure: Option<SubqFailure>,
    retry_after: Option<Duration>,
    retry_in: Option<Duration>,
}

impl From<SubqAttempt> for LedgerAttempt {
    fn from(attempt: SubqAttempt) -> Self {
        let SubqAttempt {
            status,
            request_id,
            elapsed,
            failure,
            retry_after,
            retry_in,
        } = attempt;
        Self {
            status,
            request_id: request_id.map(|id| Blake3Digest::of(id.as_str().as_bytes())),
            elapsed,
            failure,
            retry_after,
            retry_in,
        }
    }
}

impl Job {
    /// Use any decision backend with identical question and answer validation.
    /// The deterministic baseline never invokes the backend. A different
    /// backend identity cannot be substituted for the one in the plan.
    pub async fn evaluate(&self, backend: &dyn DecisionBackend) -> Observation<JobId> {
        if self.policy.strategy() == Strategy::Deterministic {
            return self.empty(Status::Answered);
        }
        if backend.name() != self.identity.model.as_str() {
            return self.empty(Status::Invalid);
        }
        Observation::query(&self.id, backend, &self.state, &self.policy.questions()).await
    }

    /// An observation with no answer, timing or attempts yet. A scheduler
    /// populates timing and transport evidence when available.
    #[must_use]
    pub fn empty(&self, status: Status) -> Observation<JobId> {
        Observation::empty(self.id, status)
    }
}

impl Observation {
    /// Associate a verified historical observation with its offline job.
    /// Retain all timing, answer, failure and usage evidence unchanged.
    #[must_use]
    pub fn for_job(self, id: JobId) -> Observation<JobId> {
        Observation {
            id,
            started_ms: self.started_ms,
            ended_ms: self.ended_ms,
            queued: self.queued,
            elapsed: self.elapsed,
            status: self.status,
            response: self.response,
            returned_model: self.returned_model,
            attempts: self.attempts,
            tokens: self.tokens,
            estimated_usd: self.estimated_usd,
            wire: self.wire,
        }
    }
}

impl<Id> Observation<Id> {
    /// Run any decision backend against explicit questions and retain only
    /// validated, typed evidence. The caller owns deadlines and correlation.
    pub async fn query(
        id: &(impl ToOwned<Owned = Id> + ?Sized + Sync),
        backend: &dyn DecisionBackend,
        state: &DecisionState,
        questions: &[DecisionQuestion],
    ) -> Self
    where
        Id: Send,
    {
        let start = Instant::now();
        let mut result = Self::empty(id.to_owned(), Status::Answered);
        match backend.answer(state, questions).await {
            Ok(response) if fits(&response, questions) => result.response = Some(response),
            Ok(_) | Err(DecisionError::InvalidResponse { .. }) => result.status = Status::Invalid,
            Err(DecisionError::Unsupported { .. }) => result.status = Status::Unsupported,
            Err(DecisionError::Unavailable { .. }) => result.status = Status::Unavailable,
            Err(DecisionError::Timeout { .. }) => result.status = Status::Timeout,
        }
        result.elapsed = start.elapsed();
        result
            .attempts
            .push(serde_json::json!({"elapsed":result.elapsed,"status":result.status}));
        result
    }

    /// Preserve pinned Snap evidence without credentials or raw request IDs.
    ///
    /// # Errors
    /// When an attempt cannot be serialized.
    pub fn from_snap(
        id: &(impl ToOwned<Owned = Id> + ?Sized),
        evidence: SubqObservation,
    ) -> Result<Self, serde_json::Error> {
        let mut record = Self::empty(id.to_owned(), Status::Answered);
        record.elapsed = evidence.elapsed;
        record.returned_model = evidence.returned_model.map(ModelId::from);
        record.wire = evidence.wire;
        if let Some(usage) = evidence.usage {
            record.tokens = Some((usage.input_tokens, usage.output_tokens));
            record.estimated_usd = Some(usage.estimated_normal_usd());
        }
        for attempt in evidence.attempts {
            let attempt = LedgerAttempt::from(attempt);
            record.attempts.push(serde_json::to_value(attempt)?);
        }
        match evidence.result {
            Ok(response) => record.response = Some(response),
            Err(failure) => {
                record.status = match failure {
                    SubqFailure::Unsupported => Status::Unsupported,
                    SubqFailure::Admission | SubqFailure::RateLimited => Status::RateLimited,
                    SubqFailure::Overloaded => Status::Overloaded,
                    SubqFailure::Http | SubqFailure::Transport => Status::Unavailable,
                    SubqFailure::Timeout => Status::Timeout,
                    SubqFailure::Cancelled => Status::Cancelled,
                    SubqFailure::InvalidResponse | SubqFailure::ModelMismatch => Status::Invalid,
                    SubqFailure::Unauthorized
                    | SubqFailure::Forbidden
                    | SubqFailure::InsufficientCredits => Status::Account,
                }
            }
        }
        Ok(record)
    }

    /// A placeholder for a reservation whose terminal state is unknown.
    #[must_use]
    pub fn empty(id: Id, status: Status) -> Self {
        Self {
            id,
            started_ms: Timestamp::UNIX_EPOCH,
            ended_ms: Timestamp::UNIX_EPOCH,
            queued: Duration::ZERO,
            elapsed: Duration::ZERO,
            status,
            response: None,
            returned_model: None,
            attempts: vec![],
            tokens: None,
            estimated_usd: None,
            wire: None,
        }
    }
}

pub(super) fn fits(response: &DecisionResponse, questions: &[DecisionQuestion]) -> bool {
    // A reported cost is a `Usd`, so it is already finite and not negative.
    response.answers.len() == questions.len()
        && response
            .answers
            .iter()
            .zip(questions)
            .all(|(a, q)| a.check_fits(q).is_ok())
}
