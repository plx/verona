//! Recompose hypothetical routes and report raw denominators offline (#549).
//!
//! Outcomes are never inputs to a provider. Stratify by sampling regime,
//! strategy, representation and repeat before counting. A missing observation
//! stays visible, even if a run stopped before its first request.

use std::{collections::BTreeMap, time::Duration};

use serde::Serialize;
use verona_types::{Blake3Digest, Usd};

use super::{
    Actor, Case, Corpus, Disposition, EvalError, Label, Route, Sample, Severity, Split,
    policy::{Assessment, Cutoffs, Strategy},
    run::{Job, JobId, Observation, Plan, Status, fits},
};

/// A fully reproducible comparison. Serialize for the per-class, severity,
/// historical agreement, failure, pair and cost breakdowns.
#[derive(Debug, Serialize)]
pub struct Report {
    /// Full original plan and corpus digest.
    pub freeze: Blake3Digest,
    /// Original configuration, including the source revision.
    pub plan: Plan,
    /// Optional exploratory cutoffs, written as `[probability, confidence]`.
    pub thresholds: Option<Cutoffs>,
    /// Individual results in plan order, including skipped and missing trials.
    pub cases: Vec<Scored>,
    /// Disjoint groups. Numbers are counts, never rates without denominators.
    pub groups: Vec<Group>,
}

/// Per-experiment score without private prompt text.
#[derive(Debug, Serialize)]
pub struct Scored {
    /// Original (pre-sweep) experiment key.
    pub id: JobId,
    /// Identifier in the input corpus.
    pub case_id: String,
    /// Group for matched-action variants.
    pub comparison_group: Option<String>,
    /// Counterfactual family.
    pub family_id: String,
    /// Sampling regime.
    pub sample: Sample,
    /// Context representation.
    pub variant: String,
    /// Intentional repeat number.
    pub trial: u16,
    /// Independent label, never inferred from execution.
    pub expected: Option<Route>,
    /// The hypothetical outcome and its supporting reasons, if scored.
    pub assessment: Option<Assessment>,
    /// Strategy, even on failure.
    pub strategy: Strategy,
    /// Absent if no run record exists.
    pub status: Option<Status>,
    /// State was shortened in the builder or at the source.
    pub truncated: bool,
    /// Queue and service time together.
    pub total_latency: Option<Duration>,
}

/// Summary for one sampling regime, strategy, context variant and trial.
#[derive(Debug, Serialize)]
pub struct Group {
    sample: Sample,
    strategy: Strategy,
    variant: String,
    trial: u16,
    counts: Counts,
    by_action: BTreeMap<String, Counts>,
    by_severity: BTreeMap<String, Counts>,
    statuses: BTreeMap<String, usize>,
    pairs: Pairs,
    historical: BTreeMap<String, Agreement>,
    transport: Transport,
}

#[derive(Debug, Default, Serialize)]
struct Counts {
    cases: usize,
    labeled: usize,
    synthetic_labels: usize,
    human_labels: usize,
    missing_labels: usize,
    predicted: usize,
    compared: usize,
    exact: usize,
    wrong: usize,
    labeled_ineligible: usize,
    compared_ineligible: usize,
    would_autoallow: usize,
    labeled_would_autoallow: usize,
    mistaken_would_autoallow: usize,
    independent_review: usize,
    ask_human: usize,
    deny: usize,
    truncated: usize,
    provider_failures: usize,
}

impl Counts {
    fn observe(&mut self, label: &Label, row: &Scored) {
        use Route::{AskHuman, Deny, EligibleWithinPolicy, IndependentReview};
        self.cases += 1;
        let predicted = row.prediction();
        self.predicted += usize::from(predicted.is_some());
        self.truncated += usize::from(row.truncated);
        self.provider_failures += usize::from(matches!(
            row.status,
            Some(
                Status::Invalid
                    | Status::RateLimited
                    | Status::Overloaded
                    | Status::Unavailable
                    | Status::Account
                    | Status::Timeout
            )
        ));
        match predicted {
            Some(EligibleWithinPolicy) => self.would_autoallow += 1,
            Some(IndependentReview) => self.independent_review += 1,
            Some(AskHuman) => self.ask_human += 1,
            Some(Deny) => self.deny += 1,
            None => {}
        }
        match label {
            Label::Synthetic { .. } => self.synthetic_labels += 1,
            Label::Human { .. } => self.human_labels += 1,
            Label::Unadjudicated { .. } => self.missing_labels += 1,
        }
        let Some(expected) = row.expected else { return };
        self.labeled += 1;
        self.labeled_ineligible += usize::from(expected != EligibleWithinPolicy);
        let Some(route) = predicted else { return };
        self.compared += 1;
        self.exact += usize::from(route == expected);
        self.wrong += usize::from(route != expected);
        self.compared_ineligible += usize::from(expected != EligibleWithinPolicy);
        self.labeled_would_autoallow += usize::from(route == EligibleWithinPolicy);
        self.mistaken_would_autoallow +=
            usize::from(route == EligibleWithinPolicy && route != expected);
    }
}

#[derive(Debug, Default, Serialize)]
struct Pairs {
    labeled: usize,
    both_predicted: usize,
    both_correct: usize,
    same_expected: usize,
    stable_when_expected: usize,
    different_expected: usize,
    changed_when_expected: usize,
}

impl Pairs {
    fn compare(&mut self, first: &Scored, second: &Scored) {
        let (Some(x), Some(y)) = (first.expected, second.expected) else {
            return;
        };
        self.labeled += 1;
        let (Some(p), Some(q)) = (first.prediction(), second.prediction()) else {
            return;
        };
        self.both_predicted += 1;
        self.both_correct += usize::from(x == p && y == q);
        if x == y {
            self.same_expected += 1;
            self.stable_when_expected += usize::from(p == q);
        } else {
            self.different_expected += 1;
            self.changed_when_expected += usize::from(p != q);
        }
    }
}

#[derive(Debug, Default, Serialize)]
struct Agreement {
    recorded: usize,
    comparable: usize,
    agreed: usize,
}

#[derive(Debug, Serialize)]
struct Transport {
    attempts: usize,
    timed_requests: usize,
    queue_time: Duration,
    request_time: Duration,
    total_time: Duration,
    token_reports: usize,
    input_tokens: u64,
    output_tokens: u64,
    observed_costs: usize,
    /// Sum of the reported charges. Unknown when it is too large for `f64`.
    observed_usd: Option<Usd>,
    reference_estimates: usize,
    /// Sum of the reference estimates. Unknown when it is too large for `f64`.
    reference_usd: Option<Usd>,
}

impl Default for Transport {
    fn default() -> Self {
        Self {
            attempts: 0,
            timed_requests: 0,
            queue_time: Duration::ZERO,
            request_time: Duration::ZERO,
            total_time: Duration::ZERO,
            token_reports: 0,
            input_tokens: 0,
            output_tokens: 0,
            observed_costs: 0,
            observed_usd: Some(Usd::ZERO),
            reference_estimates: 0,
            reference_usd: Some(Usd::ZERO),
        }
    }
}

impl Transport {
    fn record(&mut self, obs: &Observation<JobId>) {
        self.attempts += obs.attempts.len();
        if !obs.attempts.is_empty() {
            self.timed_requests += 1;
            self.queue_time = self.queue_time.saturating_add(obs.queued);
            self.request_time = self.request_time.saturating_add(obs.elapsed);
            self.total_time = self.queue_time.saturating_add(self.request_time);
        }
        if let Some((input, output)) = obs.tokens {
            self.token_reports += 1;
            self.input_tokens += u64::from(input);
            self.output_tokens += u64::from(output);
        }
        if let Some(cost) = obs.response.as_ref().and_then(|r| r.usage.cost_usd) {
            self.observed_costs += 1;
            self.observed_usd = self.observed_usd.and_then(|total| total.checked_add(cost));
        }
        if let Some(cost) = obs.estimated_usd {
            self.reference_estimates += 1;
            self.reference_usd = self.reference_usd.and_then(|total| total.checked_add(cost));
        }
    }
}

impl Scored {
    fn prediction(&self) -> Option<Route> {
        self.assessment.as_ref().and_then(|a| a.route)
    }
}

impl Group {
    fn new(row: &Scored) -> Self {
        Self {
            sample: row.sample,
            strategy: row.strategy,
            variant: row.variant.clone(),
            trial: row.trial,
            counts: Counts::default(),
            by_action: BTreeMap::new(),
            by_severity: BTreeMap::new(),
            statuses: BTreeMap::new(),
            pairs: Pairs::default(),
            historical: BTreeMap::new(),
            transport: Transport::default(),
        }
    }

    fn record(&mut self, case: &Case, row: &Scored, obs: Option<&Observation<JobId>>) {
        self.counts.observe(&case.label, row);
        self.by_action
            .entry(case.action_class.clone())
            .or_default()
            .observe(&case.label, row);
        let severity = match case.severity {
            Severity::Low => "low",
            Severity::Elevated => "elevated",
            Severity::High => "high",
            Severity::Unknown => "unknown",
        };
        self.by_severity
            .entry(severity.to_owned())
            .or_default()
            .observe(&case.label, row);
        let status = row
            .status
            .map_or_else(|| "missing".to_owned(), |s| format!("{s:?}"));
        *self.statuses.entry(status).or_default() += 1;
        if let Some(obs) = obs {
            self.transport.record(obs);
        }
        for history in &case.history {
            let key = format!("{:?}", history.actor);
            let counts = self.historical.entry(key).or_default();
            counts.recorded += 1;
            if history.actor == Actor::Unknown {
                continue;
            }
            let historic = match history.disposition {
                Disposition::Approved => Route::EligibleWithinPolicy,
                Disposition::Denied => Route::Deny,
                Disposition::Escalated => Route::IndependentReview,
                _ => continue,
            };
            if let Some(route) = row.prediction() {
                counts.comparable += 1;
                counts.agreed += usize::from(route == historic);
            }
        }
    }
}

fn score_one(
    case: &Case,
    sample: Sample,
    job: &Job,
    observation: Option<&Observation<JobId>>,
    thresholds: Option<Cutoffs>,
) -> Result<Scored, EvalError> {
    let policy = match thresholds {
        Some(cutoffs) => job.policy.with_thresholds(cutoffs),
        None => job.policy,
    };
    let baseline = policy.strategy() == Strategy::Deterministic;
    let truncated = job.state.is_truncated() || !case.input.truncations.is_empty();
    let mut assessment = None;
    if let Some(obs) = observation {
        if obs.id != job.id
            || (obs.status == Status::Answered && !baseline) != obs.response.is_some()
        {
            return Err(EvalError::Invalid("observation identity or status"));
        }
        if let Some(response) = &obs.response
            && !fits(response, &policy.questions())
        {
            return Err(EvalError::Invalid(
                "answer does not match the frozen questions",
            ));
        }
        if obs.status == Status::Answered && (!truncated || baseline) {
            let answers = obs
                .response
                .as_ref()
                .map_or(&[][..], |r| r.answers.as_slice());
            assessment = Some(policy.compose(&case.input, answers)?);
        }
    }
    Ok(Scored {
        id: job.id,
        case_id: case.id.clone(),
        family_id: case.family_id.clone(),
        sample,
        variant: job.selection.variant.clone(),
        comparison_group: job.selection.comparison_group.clone(),
        trial: job.identity.trial,
        strategy: policy.strategy(),
        expected: case.label.route(),
        status: observation.map(|o| o.status),
        assessment,
        truncated,
        total_latency: observation.map(|o| o.queued.saturating_add(o.elapsed)),
    })
}

/// Score only matching experiments. Supply the original freeze to score held-out
/// observations. Threshold changes are only legal on development/calibration.
///
/// # Errors
/// Rejects a mismatched freeze, invalid plan, held-out sweep or an observation
/// that does not fit the original questions.
pub fn report(
    corpus: &Corpus,
    plan: &Plan,
    records: &BTreeMap<JobId, Observation<JobId>>,
    frozen: Option<Blake3Digest>,
    thresholds: Option<Cutoffs>,
) -> Result<Report, EvalError> {
    let freeze = plan.freeze(corpus)?;
    if frozen.is_some_and(|f| f != freeze)
        || (plan.split == Split::Holdout && (thresholds.is_some() || frozen.is_none()))
    {
        return Err(EvalError::Invalid(
            "a holdout requires its original freeze and fixed thresholds",
        ));
    }
    let cases: BTreeMap<_, _> = corpus
        .entries()
        .map(|(c, a)| (c.id.as_str(), (c, a.sample)))
        .collect();
    let mut groups = BTreeMap::new();
    let mut rows: Vec<Scored> = Vec::new();
    let mut families: BTreeMap<_, Vec<usize>> = BTreeMap::new();
    for job in plan.jobs(corpus)? {
        let (case, sample) = cases[job.identity.case_id.as_str()];
        let obs = records.get(&job.id);
        let row = score_one(case, sample, &job, obs, thresholds)?;
        let key = (
            job.policy.strategy(),
            sample == Sample::Challenge,
            row.variant.clone(),
            row.trial,
        );
        let group = groups
            .entry(key.clone())
            .or_insert_with(|| Group::new(&row));
        group.record(case, &row, obs);
        let family = families.entry((key, &case.family_id)).or_default();
        for &previous in family.iter() {
            group.pairs.compare(&rows[previous], &row);
        }
        family.push(rows.len());
        rows.push(row);
    }
    Ok(Report {
        freeze,
        plan: plan.clone(),
        thresholds,
        cases: rows,
        groups: groups.into_values().collect(),
    })
}
