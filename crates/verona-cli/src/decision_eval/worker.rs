//! Scripted evaluation and the pinned Snap transport bridge (#549).

use std::collections::VecDeque;

use anyhow::{Context, Result};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use verona_credentials::resolve::{CredentialResolver, CredentialsConfig, ProcessEnv};
use verona_decision::{
    answer::DecisionAnswer,
    backend::ScriptedBackend,
    eval::{
        policy::Strategy,
        run::{Job, Observation, Status, digest},
    },
    subq::{SubqBackend, SubqConfig},
};
use verona_types::time::Clock;

use super::{Ledger, Limits};

pub(super) struct Worker<'a> {
    snap: Option<SubqBackend>,
    /// The run's wall clock, for stamping observations and the stop time.
    pub(super) clock: &'a dyn Clock,
}

impl<'a> Worker<'a> {
    pub(super) fn new(
        limits: Limits,
        jobs: &VecDeque<Job>,
        log: &Ledger,
        clock: &'a dyn Clock,
    ) -> Result<Self> {
        let needs_model = jobs
            .iter()
            .any(|j| j.policy.strategy() != Strategy::Deterministic);
        if !limits.live || limits.expired(clock.now()) || !needs_model || !log.fits(&limits) {
            return Ok(Self { snap: None, clock });
        }
        let key = CredentialResolver::with_env(CredentialsConfig::default(), ProcessEnv, None)
            .resolve(&"subq".into())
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
            clock,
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
        cancel: &CancellationToken,
        limits: Limits,
    ) -> Result<Observation> {
        let started = self.clock.now();
        let queued = queued.elapsed();
        let mut record = if cancel.is_cancelled() || limits.expired(started) {
            job.empty(Status::Cancelled)
        } else if job.policy.strategy() == Strategy::Deterministic {
            job.empty(Status::Answered)
        } else if limits.live {
            let backend = self.snap.as_ref().context("no active live transport")?;
            let observation = backend
                .evaluate(&job.state, &job.policy.questions(), cancel)
                .await;
            Observation::from_snap(&job.id, observation)?
        } else {
            scripted(&job).await?
        };
        let ended = self.clock.now();
        record.started_ms = started;
        record.ended_ms = ended;
        record.queued = queued;
        // Late data can be inspected, but cannot enter a score.
        if record.status == Status::Answered && (limits.expired(ended) || cancel.is_cancelled()) {
            record.status = if limits.expired(ended) {
                Status::Timeout
            } else {
                Status::Cancelled
            };
            record.response = None;
        }
        Ok(record)
    }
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
