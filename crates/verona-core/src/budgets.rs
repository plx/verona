//! Cumulative runtime budgets for sessions and inline scopes (#258).
//!
//! Limits are checked against recorded dispatches and provider usage. A logical
//! scope includes its nested attempts and keeps its spending across retries.
//! Elapsed time starts at session creation or scope declaration and includes idle
//! time. The writer arms a timer during provider, approval and tool waits.

pub(crate) mod timer;

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};
use verona_catalog::{model::Catalog, usage::UsageTotals};
use verona_model::{
    apply::{AnyEvent, Payload},
    control::ControlChange,
    event::{EventKind, JournalEvent},
    id::{AttemptId, InvocationId, ScopeId, Seq},
    invocation::DispatchStatus,
    refs::{ActorRef, Timestamp},
};
use verona_prompt::notices::Notice;

use crate::{
    api,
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
    unknown_notices: BTreeSet<String>,
    unsettled: BTreeMap<InvocationId, Vec<Option<ScopeId>>>,
}

impl Meter {
    fn configure(&mut self, session: &mut Session) -> Result<(), LoopError> {
        let version = session.state().config.applied().len();
        if self.config_version == Some(version) {
            return Ok(());
        }
        let limits = Limits::parse(session.settings()?.ambient.get("budgets"))?;
        // A refresh that removes a ceiling also clears its control in archived scopes.
        let mut removed = vec![];
        for scope in
            std::iter::once(None).chain(session.state().scopes.scopes().map(|sc| Some(sc.id())))
        {
            for metric in Metric::ALL {
                let name = key(scope, metric);
                if limits.limit(scope, metric).is_none()
                    && session
                        .state()
                        .controls
                        .budgets
                        .get(&name)
                        .is_some_and(|old| old.limit.is_some())
                {
                    removed.push(EventDraft::new(
                        session.next_id(),
                        ActorRef::Harness,
                        Payload::ControlChanged(ControlChange::BudgetLimit {
                            budget: name,
                            limit: None,
                        }),
                    ));
                }
            }
        }
        if !removed.is_empty() {
            session.commit(removed)?;
        }
        self.limits = limits;
        self.config_version = Some(version);
        Ok(())
    }

    fn refresh(&mut self, s: &Session, catalog: &Catalog) -> Result<(), LoopError> {
        let state = s.state();
        let mut starts = BTreeMap::<_, Vec<_>>::new();
        for sc in state
            .scopes
            .scopes()
            .filter(|sc| !self.started.contains_key(&Some(sc.id())))
        {
            starts
                .entry(sc.defined_by().event_id)
                .or_default()
                .push(sc.id());
        }
        for row in s
            .env()
            .journal
            .read_events(&s.id(), self.since)
            .map_err(api::ApiError::from)?
        {
            if row.kind == EventKind::SessionCreated {
                self.started.insert(None, row.recorded_at);
            }
            if let Some(ids) = starts.get(&row.id) {
                for id in ids {
                    self.started.insert(Some(*id), row.recorded_at);
                }
            }
            let seq = row.seq;
            if row.kind == EventKind::MessageReceived && row.actor == ActorRef::Harness {
                if let JournalEvent::Known(event) =
                    AnyEvent::from_raw(row).map_err(api::ApiError::from)?
                    && let Payload::MessageReceived(recv) = event.data
                    && let Some(report) =
                        crate::inputs::metadata(s, recv.content_ref)?.budget_notice
                    && report.spent.is_none()
                {
                    self.unknown_notices.insert(report.to_string());
                }
                self.since = seq;
                continue;
            }
            if row.kind != EventKind::InvocationDispatched {
                self.since = seq;
                continue;
            }
            let attempt = row.attribution.as_ref().and_then(|a| a.attempt_id);
            let event = AnyEvent::from_raw(row).map_err(api::ApiError::from)?;
            self.since = seq;
            let JournalEvent::Known(event) = event else {
                continue;
            };
            let Payload::InvocationDispatched(step) = event.data else {
                continue;
            };
            let inv = step.invocation_id;
            if !self.dispatched.insert(inv) {
                continue;
            }
            let scopes = scope_chain(s, attempt);
            for scope in &scopes {
                let tally = self.spend.entry(*scope).or_default();
                tally.iterations = tally.iterations.saturating_add(1);
            }
            self.unsettled.insert(inv, scopes);
        }
        for id in self.unsettled.keys().copied().collect::<Vec<_>>() {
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
            for scope in self.unsettled.remove(&id).unwrap_or_default() {
                let tally = self.spend.entry(scope).or_default();
                tally.unknown_tokens |= u.input_tokens.is_none()
                    || u.output_tokens.is_none()
                    || (u.cache_write_tokens.is_none()
                        && u.cache_write_default_ttl_tokens.is_some()
                            != u.cache_write_extended_ttl_tokens.is_some());
                tally.usage.add(&usage, catalog);
            }
        }
        Ok(())
    }
}

fn scope_chain(s: &Session, mut attempt: Option<AttemptId>) -> Vec<Option<ScopeId>> {
    let mut scopes = vec![None];
    let mut visited = BTreeSet::new();
    while let Some(frame) = attempt
        .filter(|id| visited.insert(*id))
        .and_then(|id| s.state().attempts.get(id))
    {
        let scope = Some(frame.scope_id);
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
        attempt = frame.parent_attempt_id;
    }
    scopes
}

impl BudgetStop {
    pub(crate) fn notice_text(&self) -> String {
        match self.spent {
            Some(value) if value < self.limit => {
                format!("Budget {} is at {value} of {}.", self.key(), self.limit)
            }
            _ => self.to_string(),
        }
    }
}

fn notice(s: &Session, reason: &BudgetStop) -> Result<EventDraft, LoopError> {
    let mut input = Incoming::notice(Notice::Reminder {
        text: reason.notice_text(),
    })?;
    input.budget_notice = Some(reason.clone());
    Ok(s.receipt(&input)?.1)
}

impl AgentLoop {
    pub(crate) fn check_budgets(&mut self) -> Result<Option<BudgetStop>, LoopError> {
        self.budgets.configure(&mut self.session)?;
        self.steering.budget_timers = timer::Timers::default();
        if self.budgets.limits == Limits::default() {
            return Ok(None);
        }
        self.budgets
            .refresh(&self.session, &self.providers.catalog)?;
        let active = scope_chain(&self.session, self.top_attempt()?);
        let now = self.session.env().clock.now().as_millis();
        let mut drafts = vec![];
        let mut stop = None;
        let timer_now = tokio::time::Instant::now();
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
                    ));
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
                    if old.limit != Some(limit)
                        || (!old.is_exhausted()
                            && (spent.is_some()
                                || !self.budgets.unknown_notices.contains(&reason.to_string())))
                    {
                        drafts.push(notice(&self.session, &reason)?);
                    }
                    stop.get_or_insert(reason);
                    continue;
                }
                let value = spent.unwrap_or_default();
                // Warn by 80%, including before spending a one-unit allowance.
                let warn_at = limit - limit.div_ceil(5);
                if value >= warn_at && (old.limit != Some(limit) || old.spent < warn_at) {
                    drafts.push(notice(&self.session, &reason)?);
                }
                if metric == Metric::ElapsedMs {
                    if warn_at < limit {
                        self.steering
                            .budget_timers
                            .schedule(timer_now, value, warn_at, &reason);
                    }
                    self.steering
                        .budget_timers
                        .schedule(timer_now, value, limit, &reason);
                }
            }
        }
        if !drafts.is_empty() {
            self.session.commit(drafts)?;
        }
        Ok(stop)
    }
}
