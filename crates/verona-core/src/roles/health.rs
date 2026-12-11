//! Provider cooldowns learned from observed transports (#267).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use verona_model::id::{InvocationId, SessionId};
use verona_model::refs::Timestamp;
use verona_provider::error::ProviderError;
use verona_provider::ratelimit::RateLimitError;
use verona_provider::retry::GiveUpReason;
use verona_roles::prefs::ProviderId;

use crate::r#loop::InvocationFailure;

/// Evidence behind a temporary change to a provider's runtime eligibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCooldown {
    /// Registration whose calls failed.
    pub provider: ProviderId,
    /// Session that observed the failure.
    pub session: SessionId,
    /// Invocation whose transport exhausted its policy.
    pub invocation: InvocationId,
    /// Provider-level reason, independent of the request's contents.
    pub cause: HealthFailure,
    /// When the cooldown began, in Unix milliseconds.
    pub observed_at: Timestamp,
    /// Earliest time the provider can serve a role again.
    pub retry_at: Timestamp,
}

/// Errors that can justify trying an alternative provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthFailure {
    /// The provider or local admission queue exhausted its available quota.
    RateLimited,
    /// The provider reported that it was temporarily overloaded.
    Overloaded,
    /// The connection failed or timed out.
    Network,
    /// The provider returned a server error.
    Server,
}

impl HealthFailure {
    fn description(self) -> &'static str {
        match self {
            Self::RateLimited => "rate limited",
            Self::Overloaded => "overloaded",
            Self::Network => "network failure",
            Self::Server => "server failure",
        }
    }
}

/// A circuit opened after failed transport or recovered after a successful
/// post-cooldown call. Both carry the originating failure for replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "cooldown", rename_all = "snake_case")]
pub enum HealthChange {
    /// Suppress new dispatches until the recorded time.
    CoolingDown(ProviderCooldown),
    /// A call after the recorded deadline succeeded.
    Recovered(ProviderCooldown),
}

impl HealthChange {
    pub(crate) fn failed(
        provider: &ProviderId,
        session: SessionId,
        invocation: InvocationId,
        now: Timestamp,
        reason: &InvocationFailure,
        stop: GiveUpReason,
    ) -> Option<Self> {
        let InvocationFailure::Provider(error) = reason else {
            return None;
        };
        let cause = match error {
            ProviderError::Admission(RateLimitError::WaitExpired(_)) => HealthFailure::RateLimited,
            _ if !matches!(
                stop,
                GiveUpReason::AttemptsExhausted | GiveUpReason::RetryAfterTooLong { .. }
            ) =>
            {
                return None;
            }
            ProviderError::RateLimited { .. } => HealthFailure::RateLimited,
            ProviderError::Overloaded { .. } => HealthFailure::Overloaded,
            ProviderError::Network(_) => HealthFailure::Network,
            ProviderError::Server(_) => HealthFailure::Server,
            _ => return None,
        };
        let cooldown = error
            .retry_after()
            .unwrap_or_default()
            .max(Duration::from_secs(30));
        let millis = i64::try_from(cooldown.as_millis()).unwrap_or(i64::MAX);
        Some(Self::CoolingDown(ProviderCooldown {
            provider: provider.clone(),
            session,
            invocation,
            cause,
            observed_at: now,
            retry_at: Timestamp::from_millis(now.as_millis().saturating_add(millis)),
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
pub(super) struct Health(Arc<Mutex<Option<HealthChange>>>);

impl Health {
    pub(super) fn observe(&self, change: &HealthChange) {
        let mut current = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(known) = &*current {
            if known.evidence() == change.evidence() {
                // Replaying the original failure cannot undo a later recovery.
                if matches!(known, HealthChange::Recovered(_)) {
                    return;
                }
            } else {
                let old = known.evidence();
                let new = change.evidence();
                if (new.observed_at, new.invocation) < (old.observed_at, old.invocation)
                    || (matches!(known, HealthChange::CoolingDown(_))
                        && new.observed_at < old.retry_at
                        && new.retry_at < old.retry_at)
                {
                    return;
                }
            }
        }
        *current = Some(change.clone());
    }

    pub(super) fn last_outage(&self) -> Option<ProviderCooldown> {
        let state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*state {
            Some(HealthChange::CoolingDown(evidence)) => Some(evidence.clone()),
            _ => None,
        }
    }
}

impl ProviderCooldown {
    pub(super) fn reason(&self) -> String {
        format!(
            "{} on invocation {} in session {}, cooling down until {} (Unix ms)",
            self.cause.description(),
            self.invocation,
            self.session,
            self.retry_at.as_millis()
        )
    }
}
