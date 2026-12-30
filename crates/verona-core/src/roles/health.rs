//! Provider cooldowns learned from observed transports (#267).

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use verona_model::id::{InvocationId, Seq, SessionId};
use verona_model::refs::Timestamp;
use verona_provider::error::ProviderError;
use verona_provider::ratelimit::RateLimitError;
use verona_provider::retry::GiveUpReason;
use verona_types::ProviderId;

use crate::r#loop::InvocationFailure;

/// Evidence behind a temporary change to a provider's runtime eligibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCooldown {
    /// Registration whose calls failed.
    pub provider: ProviderId,
    /// Opaque scope for this account and deployment, specific to the originating
    /// session. Without a stable identity the observation is live-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration: Option<String>,
    /// Session that observed the failure.
    pub session: SessionId,
    /// Invocation whose transport gave up.
    pub invocation: InvocationId,
    /// Provider-level reason, independent of the request's contents.
    pub cause: HealthFailure,
    /// Last journal sequence before recording the failed observation.
    pub observed_through: Seq,
    /// When the cooldown began, in Unix milliseconds.
    pub observed_at: Timestamp,
    /// Earliest time the provider can serve a role again. A resumed session may
    /// call it before that after a network failure (#1458).
    pub retry_at: Timestamp,
}

/// Errors that can justify trying an alternative provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthFailure {
    /// The provider or local admission queue exhausted its available quota.
    RateLimited,
    /// The account's credits or spending limit have been exhausted.
    AccountQuota,
    /// The provider reported that it was temporarily overloaded.
    Overloaded,
    /// The connection failed or timed out.
    Network,
    /// The provider returned a server error.
    Server,
}

impl HealthFailure {
    pub(crate) fn account_quota(error: &ProviderError) -> bool {
        error.detail().is_some_and(|detail| {
            detail.status == Some(402)
                || matches!(
                    detail.code.as_deref(),
                    Some(
                        "insufficient_quota"
                            | "billing_hard_limit_reached"
                            | "billing_not_active"
                            | "billing_error"
                            | "enforced_spend_limit_reached"
                            | "credit_balance_exhausted"
                            | "organization_spend_limit_exceeded"
                            | "project_spend_limit_exceeded"
                            | "api_key_spend_limit_exceeded"
                    )
                )
        })
    }

    /// Whether the server refused only this request: a 4xx that is usually
    /// retried, such as a 408 or a 409, with `x-should-retry: false`. Without
    /// the header, such a status counts as trouble that can clear. With it,
    /// the server says that this request will not pass, and a 4xx does not
    /// say that the provider failed. So the next request may still succeed
    /// there, and another provider may accept this one.
    pub(crate) fn refused_request(error: &ProviderError) -> bool {
        matches!(
            error,
            ProviderError::Network { detail, should_retry: Some(false) }
            | ProviderError::Server { detail, should_retry: Some(false) }
                if matches!(detail.status, Some(400..=499))
        )
    }

    fn description(self) -> &'static str {
        match self {
            Self::RateLimited => "rate limited",
            Self::AccountQuota => "account quota exhausted",
            Self::Overloaded => "overloaded",
            Self::Network => "network failure",
            Self::Server => "server failure",
        }
    }
}

/// A circuit opened after failed transport or recovered after a successful
/// call. Both carry the originating failure for replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "cooldown", rename_all = "snake_case")]
pub enum HealthChange {
    /// Suppress new dispatches until the recorded time.
    CoolingDown(ProviderCooldown),
    /// A call succeeded after the recorded deadline, or before it in a resumed
    /// session that had no other provider (#1458).
    Recovered(ProviderCooldown),
}

impl HealthChange {
    pub(crate) fn failed(
        session: &crate::session::Session,
        provider: &ProviderId,
        transport: &super::RoleProvider,
        invocation: InvocationId,
        reason: &InvocationFailure,
        stop: Option<GiveUpReason>,
        record: &crate::r#loop::FailureRecord,
    ) -> Option<Self> {
        let stop = stop?;
        if record.interrupted || record.partial.is_some() {
            return None;
        }
        let error = reason.provider_error()?;
        let cause = match error {
            _ if HealthFailure::account_quota(error) => HealthFailure::AccountQuota,
            ProviderError::Admission(RateLimitError::WaitExpired(_)) => HealthFailure::RateLimited,
            _ if matches!(stop, GiveUpReason::OutputDelivered)
                || HealthFailure::refused_request(error) =>
            {
                return None;
            }
            // The kinds below are the provider's own failures, also when it
            // asked for no retry (`GiveUpReason::NotRetryable`).
            ProviderError::RateLimited { .. } => HealthFailure::RateLimited,
            ProviderError::Overloaded { .. } => HealthFailure::Overloaded,
            ProviderError::Network { .. } => HealthFailure::Network,
            ProviderError::Server { .. } => HealthFailure::Server,
            _ => return None,
        };
        let cooldown = error
            .retry_after()
            .unwrap_or_default()
            .max(Duration::from_secs(30));
        let now = session.env().clock.now();
        Some(Self::CoolingDown(ProviderCooldown {
            provider: provider.clone(),
            registration: transport.fingerprint(session.id()),
            session: session.id(),
            invocation,
            cause,
            observed_at: now,
            observed_through: session.head(),
            retry_at: now.saturating_add(cooldown),
        }))
    }

    pub(crate) fn evidence(&self) -> &ProviderCooldown {
        match self {
            Self::CoolingDown(e) | Self::Recovered(e) => e,
        }
    }
}

/// One small shared state per registration, including across engine sessions.
/// Re-registering a transport or changing its credential creates fresh state.
#[derive(Debug, Clone, Default)]
pub(super) struct Health(Arc<Mutex<Known>>);

#[derive(Debug, Default)]
struct Known {
    change: Option<HealthChange>,
    /// When the last cooldown ends that no network failure started. A network
    /// failure in another session can replace that cooldown in `change`.
    kept_until: Option<Timestamp>,
}

impl Health {
    fn known(&self) -> MutexGuard<'_, Known> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn observe(&self, change: &HealthChange) {
        let mut guard = self.known();
        let Known {
            change: current,
            kept_until,
        } = &mut *guard;
        if let HealthChange::CoolingDown(outage) = change
            && outage.cause != HealthFailure::Network
        {
            *kept_until = (*kept_until).max(Some(outage.retry_at));
        }
        if let Some(known) = &*current {
            if known.evidence() == change.evidence() {
                // Replaying the original failure cannot undo a later recovery.
                if matches!(known, HealthChange::Recovered(_)) {
                    return;
                }
            } else {
                let old = known.evidence();
                let new = change.evidence();
                let older = if new.session == old.session {
                    new.observed_through < old.observed_through
                } else {
                    new.observed_at < old.observed_at
                };
                if matches!(
                    (known, change),
                    (HealthChange::CoolingDown(_), HealthChange::Recovered(_))
                ) || (older && new.retry_at <= old.retry_at)
                    || (new.observed_at < old.retry_at && new.retry_at < old.retry_at)
                {
                    return;
                }
            }
        }
        *current = Some(change.clone());
    }

    pub(super) fn last_outage(&self) -> Option<ProviderCooldown> {
        match &self.known().change {
            Some(HealthChange::CoolingDown(evidence)) => Some(evidence.clone()),
            _ => None,
        }
    }

    /// Whether a cooldown that no network failure started still runs at `now`.
    pub(super) fn must_wait(&self, now: Timestamp) -> bool {
        self.known().kept_until.is_some_and(|end| now < end)
    }
}

impl ProviderCooldown {
    /// Why a role skips the provider. A trace records this text, and the error
    /// of a turn shows it to a person (#1458).
    pub(super) fn reason(&self) -> String {
        format!(
            "{} on invocation {} in session {}, cooling down until {}",
            self.cause.description(),
            self.invocation,
            self.session,
            shown(self.retry_at)
        )
    }
}

/// `at` in RFC 3339, such as `2026-01-01T00:00:30Z`. A fraction of a second is
/// rounded up, so that a cooldown is over at the time shown.
fn shown(at: Timestamp) -> String {
    let secs = at.as_unix_secs();
    let secs = if Timestamp::from_unix_secs(secs) < at {
        secs.saturating_add(1)
    } else {
        secs
    };
    // A server can ask for a wait that ends after the year 9999, which RFC 3339
    // cannot write.
    jiff::Timestamp::from_second(secs).map_or_else(
        |_| format!("{} (Unix ms)", at.as_millis()),
        |time| time.to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use verona_model::id::{IdGen, SequentialIdGen};

    #[test]
    fn the_end_of_a_cooldown_is_shown_as_a_time_that_is_not_too_early() {
        for (millis, expected) in [
            (96_000, "1970-01-01T00:01:36Z"),
            (96_001, "1970-01-01T00:01:37Z"),
            (96_999, "1970-01-01T00:01:37Z"),
            (i64::MAX, "9223372036854775807 (Unix ms)"),
        ] {
            assert_eq!(shown(Timestamp::from_millis(millis)), expected);
        }
    }

    proptest! {
        #[test]
        fn an_overlapping_shorter_window_and_stale_recovery_cannot_shorten_a_live_cooldown(
            duration in 1i64..1_000_000, offset in 1i64..99, extra in 1i64..99,
        ) {
            let shorter_deadline = offset + duration;
            let initial = shorter_deadline + extra;
            let ids = SequentialIdGen::new();
            let original = ProviderCooldown { provider:"one".into(), registration:None, session:ids.next_id(),
                invocation:ids.next_id(), cause:HealthFailure::Overloaded, observed_at:Timestamp::from_millis(0),
                retry_at:Timestamp::from_millis(initial), observed_through:Seq::new(5) };
            let overlap = ProviderCooldown { invocation:ids.next_id(), observed_through:Seq::new(7),
                observed_at:Timestamp::from_millis(offset), retry_at:Timestamp::from_millis(shorter_deadline), ..original.clone() };
            let longer = HealthChange::CoolingDown(original.clone());
            let shorter = HealthChange::CoolingDown(overlap.clone());
            for (first, second) in [(&longer, &shorter), (&shorter, &longer)] {
                let health = Health::default();
                health.observe(first);
                health.observe(second);
                health.observe(&HealthChange::Recovered(overlap.clone()));
                prop_assert_eq!(health.last_outage(), Some(original.clone()));
                health.observe(&HealthChange::Recovered(original.clone()));
                health.observe(&longer);
                health.observe(&shorter);
                prop_assert_eq!(health.last_outage(), None);
            }
        }
    }
}
