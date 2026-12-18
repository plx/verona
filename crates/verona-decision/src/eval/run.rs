//! Frozen decision requests, experiment identities and observations (#549, #695).
//!
//! Only the pre-action packet is passed to the renderer. A caller may persist
//! the resulting state privately and regenerate it from a checked corpus. No
//! action, tool implementation, reviewer label or later outcome is a backend
//! argument. The caller owns scheduling, cancellation and persistence.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use verona_types::Usd;
use verona_types::time::Timestamp;

use super::policy::{Policy, Strategy};
use super::{Corpus, EvalError, Input, Split, valid_id};
use crate::backend::{DecisionBackend, DecisionError, DecisionResponse};
use crate::question::{DEFAULT_STATE_CHARS, DecisionQuestion, DecisionState};
use crate::subq::{SubqFailure, SubqObservation};

#[cfg(test)]
mod tests;

/// BLAKE3 digest of exact bytes, without text normalization.
#[must_use]
pub fn digest(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Versioned run specification. Transport budgets are independent of the
/// question and candidate policy and may be extended to finish a partial run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// Runner or experiment source revision.
    pub revision: String,
    /// Name of the requested provider and exact model version.
    pub model: String,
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
    pub rendered_hash: Option<String>,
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
    pub input_hash: String,
    /// Hash of the rendered text after any limits.
    pub rendered_hash: String,
    /// Hash of the ordered typed questions and choices.
    pub questions_hash: String,
    /// Versioned composition including thresholds.
    pub policy_hash: String,
    /// Rendering contract and explicit cap.
    pub builder_version: String,
    /// Maximum body characters across all sections.
    pub max_chars: usize,
    /// Candidate program revision.
    pub revision: String,
    /// Requested backend model version.
    pub model: String,
    /// Deliberate repeat number.
    pub trial: u16,
}

/// An immutable unit of work. Never contains a reference label.
#[derive(Debug, Clone)]
pub struct Job {
    /// Content-addressed checkpoint key.
    pub id: String,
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
    /// Validate a plan and freeze requests in priority order.
    ///
    /// # Errors
    /// Rejects empty plans, duplicate trials, unsupported versions, mismatched
    /// hashes and cross-partition selections.
    pub fn jobs(&self, corpus: &Corpus) -> Result<Vec<Job>, EvalError> {
        if self.split != Split::Development && self.policies.iter().any(Policy::development_only) {
            return Err(EvalError::Invalid(
                "question revision requires the development split",
            ));
        }
        let mut strategies = BTreeSet::new();
        if !valid_id(&self.model)
            || !valid_id(&self.revision)
            || self.policies.is_empty()
            || self
                .policies
                .iter()
                .any(|p| !strategies.insert(p.strategy()))
        {
            return Err(EvalError::Invalid("plan or duplicate policy"));
        }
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
            if !valid_id(&case.builder_version)
                || !valid_id(&case.variant)
                || case
                    .comparison_group
                    .as_deref()
                    .is_some_and(|v| !valid_id(v))
            {
                return Err(EvalError::Invalid("context description"));
            }
            let state = input.state(case.max_chars)?;
            let rendered_hash = digest(state.render().as_bytes());
            if case
                .rendered_hash
                .as_ref()
                .is_some_and(|hash| hash != &rendered_hash)
            {
                return Err(EvalError::Invalid("rendered state hash"));
            }
            for &policy in &self.policies {
                let identity = self.identity(corpus, &case, input, &rendered_hash, policy)?;
                let id = digest(&serde_json::to_vec(&identity)?);
                if !ids.insert(id.clone()) {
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
        corpus: &Corpus,
        case: &Selection,
        input: &Input,
        rendered_hash: &str,
        policy: Policy,
    ) -> Result<Identity, EvalError> {
        Ok(Identity {
            case_id: case.case_id.clone(),
            corpus_version: corpus.manifest().corpus_version.clone(),
            split: self.split,
            input_hash: input.fingerprint()?,
            rendered_hash: rendered_hash.to_owned(),
            questions_hash: digest(&serde_json::to_vec(&policy.questions())?),
            policy_hash: policy.fingerprint(),
            builder_version: case.builder_version.clone(),
            max_chars: case.max_chars,
            model: self.model.clone(),
            revision: self.revision.clone(),
            trial: case.trial,
        })
    }

    /// Freeze the full corpus, assignments, configuration and exact request IDs.
    /// Changes to labels require a new evaluation freeze, but never enter prompts.
    ///
    /// # Errors
    /// Rejects the same invalid inputs as [`Self::jobs`].
    pub fn freeze(&self, corpus: &Corpus) -> Result<String, EvalError> {
        let ids: Vec<_> = self.jobs(corpus)?.into_iter().map(|job| job.id).collect();
        Ok(digest(&serde_json::to_vec(&(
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
    /// Malformed or mismatched output.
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
pub struct Observation {
    /// Checkpoint identity.
    pub id: String,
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
    pub returned_model: Option<String>,
    /// Request attempts including retry details, without credentials.
    pub attempts: Vec<serde_json::Value>,
    /// Provider-reported usage.
    pub tokens: Option<(u32, u32)>,
    /// Reference-price estimate, separate from observed charges.
    pub estimated_usd: Option<Usd>,
    /// Sanitized wire answer with explicit provider confidence when supplied.
    pub wire: Option<serde_json::Value>,
}

impl Job {
    /// Use any decision backend with identical question and answer validation.
    /// The deterministic baseline never invokes the backend. A different
    /// backend identity cannot be substituted for the one in the plan.
    pub async fn evaluate(&self, backend: &dyn DecisionBackend) -> Observation {
        if self.policy.strategy() == Strategy::Deterministic {
            return self.empty(Status::Answered);
        }
        if backend.name() != self.identity.model {
            return self.empty(Status::Invalid);
        }
        Observation::query(&self.id, backend, &self.state, &self.policy.questions()).await
    }

    /// An observation with no answer, timing or attempts yet. A scheduler
    /// populates timing and transport evidence when available.
    #[must_use]
    pub fn empty(&self, status: Status) -> Observation {
        Observation::empty(self.id.clone(), status)
    }
}

impl Observation {
    /// Run any decision backend against explicit questions and retain only
    /// validated, typed evidence. The caller owns deadlines and correlation.
    #[expect(
        clippy::disallowed_methods,
        reason = "#762 decides: the query's elapsed time"
    )]
    pub async fn query(
        id: &str,
        backend: &dyn DecisionBackend,
        state: &DecisionState,
        questions: &[DecisionQuestion],
    ) -> Self {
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
    pub fn from_snap(id: &str, evidence: SubqObservation) -> Result<Self, serde_json::Error> {
        let mut record = Self::empty(id.to_owned(), Status::Answered);
        record.elapsed = evidence.elapsed;
        record.returned_model = evidence.returned_model;
        record.wire = evidence.wire;
        if let Some(usage) = evidence.usage {
            record.tokens = Some((usage.input_tokens, usage.output_tokens));
            record.estimated_usd = Some(usage.estimated_normal_usd());
        }
        for mut attempt in evidence.attempts {
            // Retain correlation without publishing account-specific request IDs.
            attempt.request_id = attempt.request_id.map(|id| digest(id.as_bytes()));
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
    pub fn empty(id: String, status: Status) -> Self {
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
