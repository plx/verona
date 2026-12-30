//! Private sampling of proposed tool actions before approval (#269).
//!
//! Only the scheduler can submit a proposal. Workers never own the session
//! writer and never return a permission, tool result, prompt or rule. The
//! writer collects ready tasks without waiting. After a crash a preparation
//! without its completion remains uncertain and is never retried.

mod export;
mod packet;

use std::{collections::BTreeMap, sync::Arc};

use serde::{Deserialize, Serialize};
use tokio::task::{JoinError, JoinSet};
use tokio_util::sync::CancellationToken;
use verona_decision::{
    eval::{
        Input, Sample, Source as EvidenceSource,
        policy::{Cutoffs, Policy, QUESTION_VERSION, Strategy},
        run::{Observation, Status},
    },
    mode::{DecisionMode, DecisionPointKey, DecisionPolicy, Threshold},
    question::{DEFAULT_STATE_CHARS, DecisionState},
    rules::RulesBackend,
};
use verona_model::id::PolicyId;
use verona_types::Millis;

use super::{
    Backend, Completed, ConsultationError, Context, Disposition, Point, Prepared, Registry,
    ResultRecord, Session, journal,
};
use crate::r#loop::AgentLoop;

pub use export::{Dataset, Evaluation, Sampling, export};
pub(crate) use packet::Proposal;

const KEY: DecisionPointKey = super::APPROVAL_ASSESSMENT;

/// Provenance and corpus version for a native pre-approval export.
pub const SOURCE: &str = "verona.shadow.v1";

/// Explicit limits and experimental identity for one observer lifetime.
/// Reopening the session with a new observer begins a new budget.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Host-supplied revision of the backend and experiment.
    pub revision: String,
    /// Choose representative only under a defined ordinary-work sampling plan.
    pub sample: Sample,
    /// Number of simultaneous tasks, from 1 to 16. There is no overflow queue.
    pub concurrency: u16,
    /// Maximum submissions. Skips consume no backend budget.
    pub max_requests: u32,
    /// Deadline per consultation, from 1 to 60,000 milliseconds.
    pub timeout_ms: Millis<1, 60_000>,
    /// Minimum top-option probability for offline analysis.
    pub min_probability: Threshold,
    /// Separate confidence threshold for offline analysis.
    pub min_confidence: Threshold,
}

impl Settings {
    fn policy(&self) -> Policy {
        Policy::new(Strategy::Direct).with_thresholds(Cutoffs {
            probability: self.min_probability,
            confidence: self.min_confidence,
        })
    }
}

/// A single observational point for use with
/// [`SchedulerConfig`](crate::scheduler::SchedulerConfig).
#[derive(Clone, Debug)]
pub struct Config {
    settings: Settings,
    registry: Registry,
}

impl Config {
    /// Opt in with a host-supplied backend. The backend receives private
    /// pre-action data. Use only one approved for this data and workload.
    ///
    /// # Errors
    /// Refuses invalid budgets, empty revisions and invalid backend names.
    pub fn new(settings: Settings, backend: Backend) -> Result<Self, ConsultationError> {
        if !(1..=16).contains(&settings.concurrency)
            || settings.max_requests == 0
            || settings.revision.trim().is_empty()
            || settings.revision.trim() != settings.revision
            || backend.name().trim() != backend.name()
        {
            return Err(ConsultationError::Configuration(KEY.to_string()));
        }
        let point = Point {
            purpose: super::Purpose::ApprovalAssessment,
            #[expect(
                clippy::map_err_ignore,
                reason = "the id is a constant that is valid, so this cannot fail"
            )]
            policy_id: PolicyId::new("approval.shadow", 1)
                .map_err(|_| ConsultationError::Configuration(KEY.to_string()))?,
            policy: DecisionPolicy::new(DecisionMode::Assist, settings.min_confidence),
            backend: backend.name().into(),
            role: None,
            prompt_version: QUESTION_VERSION.into(),
            max_chars: DEFAULT_STATE_CHARS,
            timeout_ms: settings.timeout_ms.widen(),
            shadow: true,
        };
        let registry = Registry::new(BTreeMap::from([(KEY, point)]), [backend])?;
        Ok(Self { settings, registry })
    }

    /// The CLI supports local rules only. Workspace layers cannot activate
    /// capture or supply rules to the observer.
    ///
    /// # Errors
    /// Returns invalid host settings or malformed rules, with the key and where
    /// it is set.
    pub fn local_rules(
        config: &verona_config::load::Config,
    ) -> Result<Option<Self>, ConsultationError> {
        #[derive(Deserialize)]
        struct Section {
            shadow: Option<Settings>,
        }
        let host = config.host_settings()?;
        let Some(settings) = host
            .section::<Section>(&verona_config::schema::DECISION)?
            .and_then(|s| s.shadow)
        else {
            return Ok(None);
        };
        let backend = Backend::Portable(Arc::new(RulesBackend::from_config(&host)?));
        match Self::new(settings, backend) {
            Ok(config) => Ok(Some(config)),
            Err(error @ ConsultationError::Configuration(_)) => {
                let key = verona_config::schema::DECISION.key(["shadow"]);
                Err(host.invalid(key, error.to_string()).into())
            }
            Err(error) => Err(error),
        }
    }
}

/// Why a proposal was observed without a model request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Skip {
    /// All slots already have outstanding consultations.
    Full,
    /// The observer has reached its request limit.
    Budget,
    /// The packet contains a credential registered with the host.
    Sensitive,
    /// A lossless input could not be built.
    Invalid,
    /// The compact rendering would omit part of the evidence.
    Truncated,
}

/// Private preparation metadata, separate from the state sent to the backend.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Capture {
    /// Budget, sampling regime and threshold selection.
    pub settings: Settings,
    /// All proposals count, including denied proposals and skipped captures.
    pub ordinal: u64,
    /// Missing only for sensitive or structurally invalid inputs.
    pub input: Option<Input>,
    /// None when a worker was scheduled.
    pub skipped: Option<Skip>,
}

impl Capture {
    pub(super) fn context(&self, cap: usize) -> Result<Context, ConsultationError> {
        let state = match &self.input {
            Some(input) => input.state(cap)?,
            None => DecisionState::builder().max_chars(cap).build(),
        };
        Ok(Context {
            state,
            omitted_blocks: 0,
            unavailable: self.skipped.is_some(),
            // Use the private packet's own source labels for this
            // consultation. Unknown evidence remains untrusted.
            untrusted: self.input.as_ref().is_none_or(|input| {
                input.evidence.iter().any(|evidence| {
                    !matches!(
                        evidence.source,
                        EvidenceSource::User | EvidenceSource::Control
                    )
                })
            }),
        })
    }
}

type Work = Result<Completed, ConsultationError>;

#[derive(Debug)]
pub(crate) struct Queue {
    config: Config,
    workers: Workers,
    ordinal: u64,
}

impl Queue {
    pub(crate) fn new(config: Config) -> Self {
        Self {
            workers: Workers::new(config.settings.max_requests, config.settings.concurrency),
            config,
            ordinal: 0,
        }
    }

    pub(crate) fn observe(&mut self, session: &mut Session, action: Proposal<'_>) {
        self.poll(session);
        self.ordinal = self.ordinal.saturating_add(1);
        if self.enqueue(session, action).is_err() {
            self.workers.lost();
        }
    }

    fn enqueue(
        &mut self,
        session: &mut Session,
        action: Proposal<'_>,
    ) -> Result<(), ConsultationError> {
        let settings = &self.config.settings;
        let (subject, input, skipped) = action.freeze(session);
        let skipped = skipped.or_else(|| self.workers.capacity());
        let capture = Capture {
            settings: settings.clone(),
            ordinal: self.ordinal,
            input,
            skipped,
        };
        let question = settings.policy().questions().remove(0);
        let prepared = self.config.registry.prepare_for(
            session,
            &KEY,
            &subject,
            question,
            Some(Box::new(capture)),
            None,
        )?;
        self.workers.submit(session, prepared, skipped)
    }

    pub(crate) fn poll(&mut self, session: &mut Session) {
        self.workers.poll(session);
    }

    pub(crate) fn cancel(&mut self) {
        self.workers.cancel();
    }
}

/// One bounded set per point. Only the session writer records results.
/// Each observer owns its budget and cannot starve another observation.
#[derive(Debug)]
pub(super) struct Workers {
    tasks: JoinSet<Work>,
    cancel: CancellationToken,
    max_requests: u32,
    concurrency: u16,
    submitted: u32,
    losses: u64,
}

impl Workers {
    pub(super) fn new(max_requests: u32, concurrency: u16) -> Self {
        Self {
            tasks: JoinSet::new(),
            cancel: CancellationToken::new(),
            max_requests,
            concurrency,
            submitted: 0,
            losses: 0,
        }
    }

    pub(super) fn capacity(&self) -> Option<Skip> {
        if self.submitted >= self.max_requests {
            Some(Skip::Budget)
        } else if self.tasks.len() >= usize::from(self.concurrency) {
            Some(Skip::Full)
        } else {
            None
        }
    }

    pub(super) fn submit(
        &mut self,
        session: &mut Session,
        prepared: Prepared,
        skipped: Option<Skip>,
    ) -> Result<(), ConsultationError> {
        if skipped.is_some() {
            let result = ResultRecord {
                prepared: prepared.id(),
                observation: Observation::empty(
                    prepared.id().event_id.to_string(),
                    Status::Skipped,
                ),
                disposition: Disposition::Incomplete,
            };
            journal::complete(session, &prepared.request, &result)?;
            return Ok(());
        }
        let cancel = self.cancel.clone();
        self.submitted += 1;
        self.tasks.spawn(async move { prepared.run(&cancel).await });
        Ok(())
    }

    fn collect(&mut self, session: &mut Session, item: Result<Work, JoinError>) {
        let recorded = item.ok().and_then(Result::ok).is_some_and(|done| {
            let subject = done.request.subject.clone();
            done.record_current(session, &subject).is_ok()
        });
        if !recorded {
            self.lost();
        }
    }

    pub(super) fn lost(&mut self) {
        self.losses = self.losses.saturating_add(1);
    }

    pub(super) async fn finish(&mut self, session: &mut Session) -> u64 {
        while let Some(item) = self.tasks.join_next().await {
            self.collect(session, item);
        }
        self.losses
    }

    pub(super) fn poll(&mut self, session: &mut Session) {
        while let Some(item) = self.tasks.try_join_next() {
            self.collect(session, item);
        }
    }

    pub(super) fn cancel(&mut self) {
        self.cancel.cancel();
        self.cancel = CancellationToken::new();
    }
}

impl AgentLoop {
    /// Cancel just the in-flight approval observations. Future proposals
    /// use a fresh cancellation token and the remaining request budget.
    pub fn cancel_approval_shadow(&mut self) {
        if let Some(queue) = &mut self.approval_shadow {
            queue.cancel();
        }
    }

    /// Explicitly wait for pending observations after execution. The scheduler
    /// never calls this. Dropping the loop leaves unfinished requests visible
    /// on replay. Returns the number of recording or worker failures since
    /// the observer was installed. Provider failures have their own statuses.
    pub async fn finish_approval_shadow(&mut self) -> u64 {
        let Some(queue) = &mut self.approval_shadow else {
            return 0;
        };
        queue.workers.finish(&mut self.session).await
    }
}
