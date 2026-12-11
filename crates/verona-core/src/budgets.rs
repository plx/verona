//! Cumulative runtime budgets for sessions and inline scopes (#258).
//!
//! Limits are checked against recorded dispatches and provider usage. A logical
//! scope includes its nested attempts and keeps its spending across retries.
//! Elapsed time starts at session creation or scope declaration and includes idle
//! time. The writer arms a timer during provider, approval and tool waits.

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    time::Duration,
};
use verona_catalog::{model::Catalog, usage::UsageTotals};
use verona_model::{
    apply::Payload,
    control::ControlChange,
    event::EventKind,
    id::{AttemptId, InvocationId, ScopeId, Seq},
    invocation::DispatchStatus,
    refs::{ActorRef, Timestamp},
};
use verona_prompt::notices::Notice;

use crate::{
    api::{self, ApiError},
    controls::SettingsError,
    inputs::Incoming,
    r#loop::{AgentLoop, LoopError},
    session::{EventDraft, Session},
};

/// Cumulative limits, in whole tokens, millionths of a US dollar,
/// milliseconds from creation, and distinct model invocations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Quota {
    /// Total input (including cache reads and writes) plus generated output tokens.
    pub tokens: Option<u64>,
    /// Estimated provider token cost in millionths of one USD.
    pub cost_microusd: Option<u64>,
    /// Wall-clock milliseconds since the session or scope was created.
    pub elapsed_ms: Option<u64>,
    /// Distinct model invocations, including fallbacks. HTTP retries belong to one invocation.
    pub iterations: Option<u64>,
}

/// The `budgets` configuration section. Every limit defaults to unlimited.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Limits across the entire session.
    pub session: Quota,
    /// Default limits for each logical inline scope, including work in its descendants.
    pub scope: Quota,
    /// Per-scope overrides. Fields omitted here inherit the default scope limit.
    pub scopes: BTreeMap<ScopeId, Quota>,
}

impl Limits {
    pub(crate) fn parse(value: Option<&toml::Value>) -> Result<Self, SettingsError> {
        value
            .cloned()
            .map(toml::Value::try_into)
            .transpose()
            .map(Option::unwrap_or_default)
            .map_err(SettingsError::from)
    }

    fn limit(&self, scope: Option<ScopeId>, metric: Metric) -> Option<u64> {
        match scope {
            None => metric.limit(&self.session),
            Some(id) => self
                .scopes
                .get(&id)
                .and_then(|q| metric.limit(q))
                .or_else(|| metric.limit(&self.scope)),
        }
    }
}

/// Quantity constrained by a cumulative budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    /// Billed input and output tokens.
    Tokens,
    /// Catalog-estimated cost in millionths of one USD.
    CostMicrousd,
    /// Wall-clock milliseconds.
    ElapsedMs,
    /// Number of model invocations.
    Iterations,
}
impl Metric {
    const ALL: [Self; 4] = [
        Self::Tokens,
        Self::CostMicrousd,
        Self::ElapsedMs,
        Self::Iterations,
    ];
    const fn name(self) -> &'static str {
        match self {
            Self::Tokens => "tokens",
            Self::CostMicrousd => "cost_microusd",
            Self::ElapsedMs => "elapsed_ms",
            Self::Iterations => "iterations",
        }
    }
    const fn limit(self, quota: &Quota) -> Option<u64> {
        match self {
            Self::Tokens => quota.tokens,
            Self::CostMicrousd => quota.cost_microusd,
            Self::ElapsedMs => quota.elapsed_ms,
            Self::Iterations => quota.iterations,
        }
    }
}

/// Recorded reason for refusing additional work once a limit is reached, or
/// once billing information required to enforce it is unavailable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetStop {
    /// Logical scope, or the entire session when absent.
    pub scope: Option<ScopeId>,
    /// The constrained quantity.
    pub metric: Metric,
    /// Reported spending. Missing means the provider usage or price is unknown.
    pub spent: Option<u64>,
    /// Configured ceiling.
    pub limit: u64,
}
impl BudgetStop {
    fn key(&self) -> String {
        key(self.scope, self.metric)
    }
}
impl fmt::Display for BudgetStop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key = self.key();
        if let Some(spent) = self.spent {
            write!(
                f,
                "budget {key} reached its limit of {} (spent {spent})",
                self.limit
            )
        } else {
            write!(
                f,
                "budget {key} cannot enforce its limit of {} because usage or price is unknown",
                self.limit
            )
        }
    }
}
fn key(scope: Option<ScopeId>, metric: Metric) -> String {
    scope.map_or_else(
        || format!("session/{}", metric.name()),
        |id| format!("scope/{id}/{}", metric.name()),
    )
}

#[derive(Debug, Default)]
struct Spend {
    usage: UsageTotals,
    iterations: u64,
    unknown_tokens: bool,
}

impl Spend {
    fn value(&self, metric: Metric, age: u64) -> Option<u64> {
        match metric {
            Metric::Iterations => Some(self.iterations),
            Metric::ElapsedMs => Some(age),
            Metric::Tokens => {
                let u = &self.usage;
                let total = u
                    .input_tokens
                    .saturating_add(u.output_tokens)
                    .saturating_add(u.cache_read_tokens)
                    .saturating_add(u.cache_write_tokens);
                (!self.unknown_tokens).then(|| u64::try_from(total).unwrap_or(u64::MAX))
            }
            Metric::CostMicrousd => {
                // Catalog rates are floating-point USD. Aggregate the charges
                // before converting to whole microdollars once. Saturating
                // float-to-integer conversion also covers very large costs.
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                self.usage
                    .cost_usd
                    .map(|usd| (usd * 1_000_000.0).floor() as u64)
            }
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Meter {
    since: Seq,
    config_version: Option<usize>,
    limits: Limits,
    started: BTreeMap<Option<ScopeId>, Timestamp>,
    spend: BTreeMap<Option<ScopeId>, Spend>,
    dispatched: BTreeSet<InvocationId>,
    unsettled: BTreeMap<InvocationId, Vec<Option<ScopeId>>>,
}

impl Meter {
    fn refresh(&mut self, s: &Session, catalog: &Catalog) -> Result<(), ApiError> {
        let state = s.state();
        let starts: BTreeMap<_, _> = state
            .scopes
            .scopes()
            .filter(|sc| !self.started.contains_key(&Some(sc.id())))
            .map(|sc| (sc.defined_by().event_id, sc.id()))
            .collect();
        for row in s.env().journal.read_events(&s.id(), self.since)? {
            if row.kind == EventKind::SessionCreated {
                self.started.insert(None, row.recorded_at);
            }
            if let Some(id) = starts.get(&row.id) {
                self.started.insert(Some(*id), row.recorded_at);
            }
            self.since = row.seq;
            if row.kind != EventKind::InvocationDispatched {
                continue;
            }
            let Some(attr) = row.attribution else {
                continue;
            };
            let Some(inv) = attr.invocation_id else {
                continue;
            };
            if !self.dispatched.insert(inv) {
                continue;
            }
            let scopes = scope_chain(s, attr.attempt_id);
            for scope in &scopes {
                let tally = self.spend.entry(*scope).or_default();
                tally.iterations = tally.iterations.saturating_add(1);
            }
            self.unsettled.insert(inv, scopes);
        }
        let mut charged = Vec::new();
        for (&id, scopes) in &self.unsettled {
            let Some(record) = state.invocations.get(id) else {
                continue;
            };
            if !matches!(
                record.status,
                DispatchStatus::Responded | DispatchStatus::Failed | DispatchStatus::Unknown
            ) {
                continue;
            }
            let usage = api::invocation_usage(s.store(), record)?;
            let u = &usage.usage;
            for scope in scopes {
                let tally = self.spend.entry(*scope).or_default();
                tally.unknown_tokens |= u.input_tokens.is_none()
                    || u.output_tokens.is_none()
                    || (u.cache_write_tokens.is_none()
                        && u.cache_write_default_ttl_tokens.is_some()
                            != u.cache_write_extended_ttl_tokens.is_some());
                tally.usage.add(&usage, catalog);
            }
            charged.push(id);
        }
        for id in charged {
            self.unsettled.remove(&id);
        }
        Ok(())
    }
}

fn scope_chain(s: &Session, mut attempt: Option<AttemptId>) -> Vec<Option<ScopeId>> {
    let mut scopes = vec![None];
    while let Some(frame) = attempt.and_then(|id| s.state().attempts.get(id)) {
        let scope = Some(frame.scope_id);
        if scopes.contains(&scope) {
            break;
        }
        scopes.push(scope);
        attempt = frame.parent_attempt_id;
    }
    scopes
}

fn notice(s: &Session, text: String) -> Result<EventDraft, LoopError> {
    let input = Incoming::notice(Notice::Reminder { text })?;
    Ok(s.receipt(&input)?.1)
}

impl AgentLoop {
    pub(crate) fn check_budgets(&mut self) -> Result<Option<BudgetStop>, LoopError> {
        let version = self.session.state().config.applied().len();
        if self.budgets.config_version != Some(version) {
            let settings = self.session.settings()?;
            self.budgets.limits = Limits::parse(settings.ambient.get("budgets"))?;
            self.budgets.config_version = Some(version);
        }
        self.steering.budget_deadline = None;
        if self.budgets.limits == Limits::default()
            && self.session.state().controls.budgets.is_empty()
        {
            return Ok(None);
        }
        self.budgets
            .refresh(&self.session, self.providers.pricing_catalog())?;
        let active = scope_chain(&self.session, self.top_attempt()?);
        let now = self.session.env().clock.now().as_millis();
        let mut drafts = vec![];
        let mut stop = None;
        let mut deadline: Option<(Duration, BudgetStop)> = None;
        for scope in active {
            let started = self
                .budgets
                .started
                .get(&scope)
                .map_or(now, |at| at.as_millis());
            let age = u64::try_from(now.saturating_sub(started)).unwrap_or_default();
            let tally = self.budgets.spend.entry(scope).or_default();
            for metric in Metric::ALL {
                let name = key(scope, metric);
                let old = self
                    .session
                    .state()
                    .controls
                    .budgets
                    .get(&name)
                    .copied()
                    .unwrap_or_default();
                let limit = self.budgets.limits.limit(scope, metric);
                let mut control = |change| {
                    drafts.push(EventDraft::new(
                        self.session.next_id(),
                        ActorRef::Harness,
                        Payload::ControlChanged(change),
                    ))
                };
                if old.limit != limit {
                    control(ControlChange::BudgetLimit {
                        budget: name.clone(),
                        limit,
                    });
                }
                let Some(limit) = limit else {
                    continue;
                };
                let spent = tally.value(metric, age).map(|v| v.max(old.spent));
                if let Some(current) = spent
                    && current > old.spent
                {
                    control(ControlChange::BudgetSpent {
                        budget: name.clone(),
                        amount: current - old.spent,
                    });
                }
                let reason = BudgetStop {
                    scope,
                    metric,
                    spent,
                    limit,
                };
                if spent.is_none_or(|v| v >= limit) {
                    if old.limit != Some(limit) || !old.is_exhausted() {
                        drafts.push(notice(&self.session, reason.to_string())?);
                    }
                    stop.get_or_insert(reason);
                    continue;
                }
                let value = spent.unwrap_or_default();
                // ceil(80% of the limit), without overflowing a u64.
                let warn_at = limit - limit / 5;
                if value >= warn_at && (old.limit != Some(limit) || old.spent < warn_at) {
                    drafts.push(notice(
                        &self.session,
                        format!("Budget {name} is at {value} of {limit}."),
                    )?);
                }
                if metric == Metric::ElapsedMs {
                    let remaining = Duration::from_millis(limit - value);
                    if deadline
                        .as_ref()
                        .is_none_or(|(earlier, _)| remaining < *earlier)
                    {
                        deadline = Some((
                            remaining,
                            BudgetStop {
                                spent: Some(limit),
                                ..reason
                            },
                        ));
                    }
                }
            }
        }
        if !drafts.is_empty() {
            self.session.commit(drafts)?;
        }
        if let Some((duration, reason)) = deadline {
            self.steering.budget_deadline = tokio::time::Instant::now()
                .checked_add(duration)
                .map(|at| (at, reason));
        }
        Ok(stop)
    }

    pub(crate) fn finish_budget(&mut self, reason: &BudgetStop) -> Result<(), LoopError> {
        let name = reason.key();
        if reason.metric == Metric::ElapsedMs {
            let old = self
                .session
                .state()
                .controls
                .budgets
                .get(&name)
                .copied()
                .unwrap_or_default();
            if old.spent < reason.limit {
                let spent = EventDraft::new(
                    self.session.next_id(),
                    ActorRef::Harness,
                    Payload::ControlChanged(ControlChange::BudgetSpent {
                        budget: name,
                        amount: reason.limit - old.spent,
                    }),
                );
                self.session
                    .commit(vec![spent, notice(&self.session, reason.to_string())?])?;
            }
        }
        Ok(())
    }
}
