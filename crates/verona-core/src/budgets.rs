//! Cumulative runtime budgets for sessions and inline scopes (#258).
//!
//! Limits are checked against recorded dispatches and provider usage. A logical
//! scope includes its nested attempts and keeps its spending across retries.
//! Elapsed time starts at session creation or scope declaration and includes idle
//! time. The writer arms a timer during provider, approval and tool waits.

pub(crate) mod family;
pub(crate) mod timer;

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};
use verona_catalog::{model::Catalog, usage::UsageTotals};
use verona_config::schema::BUDGETS;
use verona_model::{
    apply::{AnyEvent, Payload},
    control::ControlChange,
    event::{EventKind, JournalEvent},
    id::{AttemptId, InvocationId, ScopeId, Seq, SessionId},
    invocation::DispatchStatus,
    refs::{ActorRef, Timestamp},
};
use verona_prompt::notices::Notice;
use verona_types::{BilledTokens, MicroUsd, Millis};

use crate::{
    api,
    controls::SettingsError,
    inputs::Incoming,
    r#loop::{AgentLoop, LoopError},
    session::{EventDraft, Session},
};

/// Cumulative limits, in whole tokens, millionths of a US dollar,
/// milliseconds from creation, and distinct model invocations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Quota {
    /// Total input (including cache reads and writes) plus generated output tokens.
    pub tokens: Option<BilledTokens>,
    /// Estimated provider token cost in millionths of one USD.
    pub cost_microusd: Option<MicroUsd>,
    /// Wall-clock milliseconds since the session or scope was created.
    pub elapsed_ms: Option<Millis>,
    /// Distinct model invocations, including fallbacks. HTTP retries belong to one invocation.
    pub iterations: Option<u64>,
}

impl Quota {
    const fn has_provider_limit(self) -> bool {
        self.tokens.is_some() || self.iterations.is_some() || self.cost_microusd.is_some()
    }

    /// Applies the lower of each specified ceiling. An omitted value imposes no additional restriction.
    #[must_use]
    pub(crate) fn tightened(self, other: Self) -> Self {
        fn lower<T: Ord + Copy>(a: Option<T>, b: Option<T>) -> Option<T> {
            match (a, b) {
                (Some(a), Some(b)) => Some(a.min(b)),
                _ => a.or(b),
            }
        }
        Self {
            tokens: lower(self.tokens, other.tokens),
            cost_microusd: lower(self.cost_microusd, other.cost_microusd),
            elapsed_ms: lower(self.elapsed_ms, other.elapsed_ms),
            iterations: lower(self.iterations, other.iterations),
        }
    }
}

/// The `budgets` configuration section. Every limit defaults to unlimited.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Limits across the entire session.
    pub session: Quota,
    /// Additional ceiling frozen for each newly reserved child session.
    pub child: Quota,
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

    fn quota(&self, scope: Option<ScopeId>) -> Quota {
        let Some(id) = scope else { return self.session };
        let Some(overrides) = self.scopes.get(&id) else {
            return self.scope;
        };
        Quota {
            tokens: overrides.tokens.or(self.scope.tokens),
            cost_microusd: overrides.cost_microusd.or(self.scope.cost_microusd),
            elapsed_ms: overrides.elapsed_ms.or(self.scope.elapsed_ms),
            iterations: overrides.iterations.or(self.scope.iterations),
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
    /// The limit `quota` sets on this metric. Cost counts in [`MicroUsd`].
    fn limit(self, quota: &Quota) -> Option<u64> {
        match self {
            Self::Tokens => quota.tokens.map(BilledTokens::get),
            Self::CostMicrousd => quota.cost_microusd.map(MicroUsd::get),
            Self::ElapsedMs => quota.elapsed_ms.map(Millis::get),
            Self::Iterations => quota.iterations,
        }
    }
}

/// Recorded reason for refusing additional work once a limit is reached, or
/// once billing information required to enforce it is unavailable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetStop {
    /// Ancestor session whose allowance stopped this child, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ancestor: Option<SessionId>,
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
        accounting_key(self.ancestor, self.scope, self.metric)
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
fn accounting_key(owner: Option<SessionId>, scope: Option<ScopeId>, metric: Metric) -> String {
    let name = key(scope, metric);
    match owner {
        Some(parent) => format!("ancestor/{parent}/{name}"),
        None => name,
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
    fn tokens(&self) -> Option<BilledTokens> {
        let u = &self.usage;
        let total = u
            .input_tokens
            .saturating_add(u.output_tokens)
            .saturating_add(u.cache_read_tokens)
            .saturating_add(u.cache_write_tokens);
        (!self.unknown_tokens).then(|| BilledTokens::new(u64::try_from(total).unwrap_or(u64::MAX)))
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
        let limits = Limits::parse(session.settings()?.ambient.get(BUDGETS.name))?;
        // A refresh that removes a ceiling also clears its control in archived scopes.
        let mut removed = vec![];
        for scope in
            std::iter::once(None).chain(session.state().scopes.scopes().map(|sc| Some(sc.id())))
        {
            let quota = limits.quota(scope);
            for metric in Metric::ALL {
                let name = key(scope, metric);
                if metric.limit(&quota).is_none()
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
            if row.seq > s.head() {
                break;
            }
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

fn scope_chain(s: &Session, attempt: Option<AttemptId>) -> Vec<Option<ScopeId>> {
    scopes(attempt, |id| {
        s.state()
            .attempts
            .get(id)
            .map(|a| (a.scope_id, a.parent_attempt_id))
    })
}

fn scopes(
    mut attempt: Option<AttemptId>,
    lookup: impl Fn(AttemptId) -> Option<(ScopeId, Option<AttemptId>)>,
) -> Vec<Option<ScopeId>> {
    let mut scopes = vec![None];
    let mut visited = BTreeSet::new();
    while let Some((id, parent)) = attempt.filter(|id| visited.insert(*id)).and_then(&lookup) {
        if !scopes.contains(&Some(id)) {
            scopes.push(Some(id));
        }
        attempt = parent;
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
    pub(crate) async fn budget_admission(&mut self) -> Result<bool, LoopError> {
        if let Some(reason) = self.check_budgets()? {
            return Err(LoopError::BudgetReached(reason));
        }
        while let Some(gate) = self.family.lock() {
            let root = gate.root;
            let Some(acquired) = self
                .steering
                .wait(&mut self.session, None, gate.acquire())
                .await
            else {
                return Ok(false);
            };
            self.family.permit = Some(acquired?);
            if let Some(reason) = self.check_budgets()? {
                return Err(LoopError::BudgetReached(reason));
            }
            if self.family.root == Some(root) {
                break;
            }
            // A host can replace the controlling ancestor while this writer waits.
            self.family.permit = None;
        }
        Ok(true)
    }

    pub(crate) fn check_budgets(&mut self) -> Result<Option<BudgetStop>, LoopError> {
        self.budgets.configure(&mut self.session)?;
        self.steering.budget_timers = timer::Timers::default();
        if self.budgets.limits == Limits::default() && self.session.state().session.parent.is_none()
        {
            self.family.clear_root();
            return Ok(None);
        }
        let active = self.top_attempt()?;
        let targets = self.family.targets(
            &self.session,
            &mut self.budgets,
            &self.providers.catalog,
            active,
        )?;
        let mut drafts = vec![];
        let mut stop = None;
        let timer_now = tokio::time::Instant::now();
        for target in targets {
            let family::Target {
                owner,
                scope,
                quota,
                spend,
                age,
            } = target;
            for metric in Metric::ALL {
                let name = accounting_key(owner, scope, metric);
                let old = self
                    .session
                    .state()
                    .controls
                    .budgets
                    .get(&name)
                    .copied()
                    .unwrap_or_default();
                let limit = metric.limit(&quota);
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
                let spent = spend.value(metric, age).map(|v| v.max(old.spent));
                if let Some(current) = spent
                    && current > old.spent
                {
                    control(ControlChange::BudgetSpent {
                        budget: name.clone(),
                        amount: current - old.spent,
                    });
                }
                let reason = BudgetStop {
                    ancestor: owner,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_usage_quota_preserves_toml_and_frozen_json() {
        let toml = "tokens = 4294967296\niterations = 3\n";
        let json = r#"{"tokens":4294967296,"cost_microusd":null,"elapsed_ms":null,"iterations":3}"#;
        let quota: Quota = toml::from_str(toml).unwrap();
        assert_eq!(quota.tokens, Some(BilledTokens::new(4_294_967_296)));
        assert_eq!(toml::to_string(&quota).unwrap(), toml);
        assert_eq!(serde_json::from_str::<Quota>(json).unwrap(), quota);
        assert_eq!(serde_json::to_string(&quota).unwrap(), json);
    }

    #[test]
    fn elapsed_budget_keeps_the_recorded_json_and_host_toml() {
        let json = r#"{"tokens":null,"cost_microusd":null,"elapsed_ms":18446744073709551615,"iterations":null}"#;
        let max: Quota = serde_json::from_str(json).unwrap();
        assert_eq!(Metric::ElapsedMs.limit(&max), Some(u64::MAX));
        assert_eq!(serde_json::to_string(&max).unwrap(), json);
        assert!(serde_json::from_str::<Quota>(r#"{"elapsed_ms":18446744073709551616}"#).is_err());

        // The host loads settings through toml::Value, whose integers are signed.
        for (toml, expected) in [
            ("", None),
            ("elapsed_ms = 0\n", Some(0)),
            (
                "elapsed_ms = 9223372036854775807\n",
                Some(i64::MAX.unsigned_abs()),
            ),
        ] {
            let value: toml::Value = toml::from_str(toml).unwrap();
            let quota: Quota = value.try_into().unwrap();
            assert_eq!(Metric::ElapsedMs.limit(&quota), expected);
            assert_eq!(toml::to_string(&quota).unwrap(), toml);
        }
        assert!(toml::from_str::<toml::Value>("elapsed_ms = 9223372036854775808").is_err());
        assert!(toml::from_str::<Quota>("elapsed_ms = -1").is_err());
    }

    #[test]
    fn elapsed_budget_tightens_an_inherited_session_limit() {
        let limits: Limits =
            toml::from_str("[session]\nelapsed_ms = 120000\n[child]\nelapsed_ms = 60000\n")
                .unwrap();
        let inherited = limits.session.tightened(limits.child);
        assert_eq!(Metric::ElapsedMs.limit(&inherited), Some(60_000));
        assert_eq!(inherited.tightened(limits.session), inherited);
        assert_eq!(inherited.tightened(Quota::default()), inherited);
        let zero: Quota = toml::from_str("elapsed_ms = 0").unwrap();
        assert_eq!(inherited.tightened(zero), zero);
    }

    #[test]
    fn scope_limits_inherit_each_metric_and_keep_explicit_zero() {
        use verona_model::id::{IdGen, SequentialIdGen};

        let id = SequentialIdGen::new().next_id();
        let scope = Quota {
            tokens: Some(BilledTokens::new(700)),
            elapsed_ms: Millis::new(45_000),
            iterations: Some(4),
            ..Quota::default()
        };
        let mut limits = Limits {
            scope,
            ..Limits::default()
        };
        assert_eq!(limits.quota(None), Quota::default());
        assert_eq!(limits.quota(Some(id)), scope);
        limits.scopes.entry(id).or_default().tokens = Some(BilledTokens::ZERO);
        let quota = limits.quota(Some(id));
        assert_eq!(quota.tokens, Some(BilledTokens::ZERO));
        assert_eq!(Metric::ElapsedMs.limit(&quota), Some(45_000));
        assert_eq!(quota.iterations, Some(4));
        limits.scopes.entry(id).or_default().elapsed_ms = Millis::new(0);
        assert_eq!(Metric::ElapsedMs.limit(&limits.quota(Some(id))), Some(0));
    }

    #[test]
    fn cumulative_usage_saturates_at_the_budget_boundary_and_preserves_unknowns() {
        let mut spend = Spend::default();
        spend.usage.input_tokens = u128::from(u64::MAX);
        spend.usage.cache_read_tokens = 1;
        assert_eq!(spend.tokens(), Some(BilledTokens::new(u64::MAX)));
        spend.unknown_tokens = true;
        assert_eq!(spend.tokens(), None);
    }
}
