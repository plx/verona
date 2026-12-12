//! Scripted evaluation and the pinned Snap transport bridge (#549).

use std::{collections::VecDeque, time::Instant};

use anyhow::{Context, Result};
use verona_credentials::resolve::{CredentialResolver, CredentialsConfig, ProcessEnv};
use verona_decision::{
    answer::DecisionAnswer,
    backend::ScriptedBackend,
    eval::{
        policy::Strategy,
        run::{Job, Observation, Status, digest},
    },
    subq::{SubqBackend, SubqConfig, SubqFailure, SubqObservation},
};
use verona_provider::adapter::CancelToken;

use super::{Ledger, Limits, now};

pub(super) struct Worker {
    snap: Option<SubqBackend>,
}

impl Worker {
    pub(super) fn new(limits: Limits, jobs: &VecDeque<Job>, log: &Ledger) -> Result<Self> {
        let needs_model = jobs
            .iter()
            .any(|j| j.policy.strategy() != Strategy::Deterministic);
        if !limits.live || limits.expired() || !needs_model || !log.fits(&limits) {
            return Ok(Self { snap: None });
        }
        let key = CredentialResolver::with_env(CredentialsConfig::default(), ProcessEnv)
            .resolve("subq")
            .context("missing Snap credentials")?
            .key;
        let backend = SubqBackend::new(
            SubqConfig {
                timeout_ms: limits.timeout_ms,
                max_attempts: limits.attempts,
            },
            key,
        )?;
        Ok(Self {
            snap: Some(backend),
        })
    }

    pub(super) fn request_hash(&self, job: &Job) -> Option<String> {
        self.snap.as_ref()?;
        SubqBackend::request_body(&job.state, &job.policy.questions())
            .ok()
            .map(|body| digest(&body))
    }

    pub(super) async fn execute(
        &self,
        job: Job,
        queued: Instant,
        cancel: &CancelToken,
        limits: Limits,
    ) -> Result<Observation> {
        let started_ms = now();
        let queued = queued.elapsed();
        let mut record = if cancel.is_cancelled() || limits.expired() {
            job.empty(Status::Cancelled)
        } else if job.policy.strategy() == Strategy::Deterministic {
            job.empty(Status::Answered)
        } else if limits.live {
            let backend = self.snap.as_ref().context("no active live transport")?;
            let observation = backend
                .evaluate(&job.state, &job.policy.questions(), cancel)
                .await;
            from_snap(&job, observation)?
        } else {
            scripted(&job).await?
        };
        record.started_ms = started_ms;
        record.ended_ms = now();
        record.queued = queued;
        // Late data can be inspected, but cannot enter a score.
        if record.status == Status::Answered && (limits.expired() || cancel.is_cancelled()) {
            record.status = if limits.expired() {
                Status::Timeout
            } else {
                Status::Cancelled
            };
            record.response = None;
        }
        Ok(record)
    }
}

fn from_snap(job: &Job, evidence: SubqObservation) -> Result<Observation> {
    let mut record = job.empty(Status::Answered);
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

// A fixed, label-blind smoke backend. This deliberately has no predictive value.
async fn scripted(job: &Job) -> Result<Observation> {
    let answers = job
        .policy
        .questions()
        .iter()
        .map(|q| {
            let size = q.labels().len();
            let mut probabilities = vec![0.0; size];
            probabilities[0] = 0.95;
            probabilities[1] = 0.05;
            DecisionAnswer::for_question(q, probabilities)?.with_confidence(0.85)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let backend = ScriptedBackend::new("scripted-v1").then_answer(answers);
    let mut record = job.evaluate(&backend).await;
    record.returned_model = Some("scripted-v1".to_owned());
    Ok(record)
}
