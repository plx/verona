//! Client-side admission for model requests sharing a provider credential (#153).
//!
//! The queue admits requests in FIFO order within a quota scope, URL origin
//! and credential ([`RateLimitKey`]). Request and token allowances are
//! reserved together. The wait includes time behind other callers. Dropping
//! a queued future cancels it. A reservation is charged once admission
//! succeeds, even on transport failure.

use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroU32;
use std::ops::{Index, IndexMut};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use governor::Quota;
use http::{HeaderMap, StatusCode};
use tokio::sync::{Mutex as Queue, watch};
use tokio::time::Instant;
use verona_types::{AdapterId, secret::ExposeSecret, time::Timestamp};

use crate::adapter::{Credentials, LoweredRequest};
use crate::http::parse_retry_after;

mod headers;
use headers::{DIMENSIONS, Dimension, Hint};

/// One value for each [`Dimension`], read and written by dimension rather
/// than by position.
#[derive(Clone, Copy)]
struct PerDimension<T>([T; DIMENSIONS]);

// `Index` finds a dimension's value at its discriminant, and `from_fn` stores
// the values in the order of `Dimension::ALL`. The two agree only while `ALL`
// lists the variants in declaration order.
const _: () = {
    let mut position = 0;
    while position < DIMENSIONS {
        assert!(
            Dimension::ALL[position] as usize == position,
            "Dimension::ALL must list the variants in declaration order"
        );
        position += 1;
    }
};

impl<T> PerDimension<T> {
    /// The value `value` gives each dimension.
    fn from_fn(value: impl FnMut(Dimension) -> T) -> Self {
        Self(Dimension::ALL.map(value))
    }

    /// The values, in the order of `Dimension::ALL`.
    fn values(&self) -> impl Iterator<Item = &T> {
        self.0.iter()
    }
}

impl<T> Index<Dimension> for PerDimension<T> {
    type Output = T;

    fn index(&self, index: Dimension) -> &T {
        &self.0[index as usize]
    }
}

impl<T> IndexMut<Dimension> for PerDimension<T> {
    fn index_mut(&mut self, index: Dimension) -> &mut T {
        &mut self.0[index as usize]
    }
}

/// Local per-minute ceilings. An absent ceiling lets response headers
/// establish the limit. Server reports can tighten configured ceilings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Limits {
    /// Requests per minute, spaced evenly.
    pub requests: Option<NonZeroU32>,
    /// Combined estimated input and output tokens per minute.
    pub tokens: Option<NonZeroU32>,
}

/// Token reservation for a model call before usage is known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenBudget {
    /// Estimate of input tokens.
    pub input: u64,
    /// Expected maximum generated tokens.
    pub output: u64,
}

impl TokenBudget {
    /// Estimate input from the exact bytes to send. An uncapped request
    /// reserves 1,024 output tokens. An explicit zero reserves none.
    #[must_use]
    pub fn for_body(body: &[u8], output: Option<u64>) -> Self {
        let bytes = u64::try_from(body.len()).unwrap_or(u64::MAX);
        Self {
            input: bytes.div_ceil(verona_tokens::heuristic::DEFAULT_BYTES_PER_TOKEN.get()),
            output: output.unwrap_or(1024),
        }
    }

    /// Read the provider's output cap and reserve the frozen request through
    /// [`Self::for_body`]. Response headers reconcile remaining capacity.
    #[must_use]
    pub fn for_request(request: &LoweredRequest) -> Self {
        #[derive(serde::Deserialize, Default)]
        struct Caps {
            max_tokens: Option<u64>,
            #[serde(rename = "max_completion_tokens")]
            completion: Option<u64>,
            max_output_tokens: Option<u64>,
        }
        let caps: Caps = serde_json::from_slice(&request.body).unwrap_or_default();
        let output = caps
            .max_output_tokens
            .or(caps.completion)
            .or(caps.max_tokens);
        Self::for_body(&request.body, output)
    }

    fn charges(self) -> PerDimension<u64> {
        let total = self.input.saturating_add(self.output);
        PerDimension::from_fn(|dimension| match dimension {
            Dimension::Requests => 1,
            Dimension::Tokens | Dimension::Project => total,
            Dimension::Input => self.input,
            Dimension::Output => self.output,
        })
    }
}

verona_types::string_id! {
    /// The bucket a service counts a request against (#1009).
    /// Callers choose the scope before admission. An endpoint with its
    /// own allowance uses a distinct name such as `anthropic/count_tokens`.
    /// Keep credentials and URLs out of the name. [`RateLimitKey`] accounts
    /// for them separately and may print the scope in diagnostics.
    pub struct QuotaScope(String);
}

impl QuotaScope {
    /// Share the adapter's allowance across its endpoints and transports.
    #[must_use]
    pub fn for_adapter(adapter: &AdapterId) -> Self {
        Self::new(adapter.as_str())
    }
}

/// A quota scope at a URL origin and a credential, held without retaining
/// the secret. Requests with equal keys share one queue and one set of
/// learned limits.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RateLimitKey {
    quota: QuotaScope,
    origin: String,
    credential: Option<blake3::Hash>,
}

impl RateLimitKey {
    /// Identifies a quota scope at a URL origin. All model endpoints of one
    /// scope and origin share the credential's quota, including keyless
    /// local sessions.
    ///
    /// ```
    /// use verona_provider::{adapter::Credentials, ratelimit};
    ///
    /// let url = "https://example.org/v1/messages".parse().unwrap();
    /// let key = ratelimit::RateLimitKey::new(
    ///     ratelimit::QuotaScope::new("anthropic"), &url, &Credentials::None,
    /// );
    /// ```
    ///
    /// A provider registration key cannot stand in for a quota scope.
    ///
    /// ```compile_fail,E0308
    /// use verona_provider::{adapter::Credentials, ratelimit};
    ///
    /// let url = "https://example.org/v1/messages".parse().unwrap();
    /// let key = ratelimit::RateLimitKey::new(
    ///     verona_types::ProviderId::new("anthropic"), &url, &Credentials::None,
    /// );
    /// ```
    #[must_use]
    pub fn new(quota: QuotaScope, url: &reqwest::Url, credentials: &Credentials) -> Self {
        let credential = match credentials {
            Credentials::None => None,
            Credentials::ApiKey(secret) | Credentials::BearerToken(secret) => {
                Some(blake3::hash(secret.expose_secret().as_bytes()))
            }
        };
        Self {
            quota,
            origin: url.origin().ascii_serialization(),
            credential,
        }
    }
}

impl fmt::Debug for RateLimitKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RateLimitKey")
            .field("quota", &self.quota.as_str())
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

/// A local refusal before anything was sent to the provider.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RateLimitError {
    /// The total admission wait expired.
    #[error("local rate-limit queue exceeded {0:?}")]
    WaitExpired(Duration),
    /// A single request exceeds the maximum size of one token bucket.
    #[error("local {dimension} limit is {capacity}, request needs {requested}")]
    ExceedsCapacity {
        /// The limiting budget.
        dimension: &'static str,
        /// Available burst size when fully replenished.
        capacity: u32,
        /// Amount requested.
        requested: u64,
    },
}

/// Shared rate limits. Clones share queues, learned limits and reservations.
#[derive(Clone)]
pub struct RateLimits {
    limits: Limits,
    max_wait: Duration,
    entries: Arc<Mutex<Registry>>,
}

struct Registry {
    entries: HashMap<RateLimitKey, Arc<Entry>>,
    last_sweep: Instant,
}

impl Registry {
    fn entry(&mut self, key: RateLimitKey, limits: Limits, now: Instant) -> Arc<Entry> {
        const IDLE: Duration = Duration::from_secs(3600);
        if now.saturating_duration_since(self.last_sweep) >= IDLE {
            self.last_sweep = now;
            self.entries.retain(|_, entry| {
                if Arc::strong_count(entry) > 1 {
                    return true;
                }
                let state = entry
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.cooldown.is_some_and(|d| !d.remaining(now).is_zero())
                    || state.buckets.values().any(|b| {
                        now.saturating_duration_since(b.updated) < IDLE
                            || b.window.is_some_and(|(_, d)| !d.remaining(now).is_zero())
                    })
            });
        }
        Arc::clone(
            self.entries
                .entry(key)
                .or_insert_with(|| Arc::new(Entry::new(limits, now))),
        )
    }
}

impl fmt::Debug for RateLimits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RateLimits")
            .field("limits", &self.limits)
            .field("max_wait", &self.max_wait)
            .finish_non_exhaustive()
    }
}

impl RateLimits {
    /// Creates an independent admission registry with a bounded wait.
    #[must_use]
    pub fn new(limits: Limits, max_wait: Duration) -> Self {
        Self {
            limits,
            max_wait,
            entries: Arc::new(Mutex::new(Registry {
                entries: HashMap::new(),
                last_sweep: Instant::now(),
            })),
        }
    }

    /// The process-wide registry used by default by model HTTP clients.
    /// Learns limits from responses and waits at most 30 seconds per call.
    #[must_use]
    pub fn shared() -> Self {
        static REGISTRY: OnceLock<RateLimits> = OnceLock::new();
        REGISTRY
            .get_or_init(|| Self::new(Limits::default(), Duration::from_secs(30)))
            .clone()
    }

    /// Reserves a request and its token budget. The returned reservation
    /// can observe headers from a successful response or a status error.
    ///
    /// # Errors
    ///
    /// Returns a typed error on timeout or when this request cannot fit
    /// even in a full token bucket.
    pub async fn acquire(
        &self,
        key: RateLimitKey,
        budget: TokenBudget,
    ) -> Result<Reservation, RateLimitError> {
        let started = Instant::now();
        let deadline = started.checked_add(self.max_wait);
        let entry = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(key, self.limits, started);
        let expired = || RateLimitError::WaitExpired(self.max_wait);
        let mut queued = false;
        let _head = if let Ok(guard) = entry.queue.try_lock() {
            guard
        } else {
            queued = true;
            match deadline {
                #[expect(
                    clippy::map_err_ignore,
                    reason = "a timeout's error says only that it passed, which WaitExpired says with its length"
                )]
                Some(at) => tokio::time::timeout_at(at, entry.queue.lock())
                    .await
                    .map_err(|_| expired())?,
                None => entry.queue.lock().await,
            }
        };
        let charges = budget.charges();
        let mut notifications = entry.changed.subscribe();
        loop {
            let now = Instant::now();
            if queued && deadline.is_some_and(|at| now > at) {
                return Err(expired());
            }
            let (wait, sequence, confirmed) = {
                let mut state = entry
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut wait = state
                    .cooldown
                    .map_or(Duration::ZERO, |delay| delay.remaining(now));
                if !state.discovered && state.buckets[Dimension::Requests].inflight > 0 {
                    // The first response may establish a low quota. Send a
                    // single probe before releasing a concurrent cold start.
                    wait = Duration::MAX;
                }
                for dimension in Dimension::ALL {
                    wait = wait.max(state.buckets[dimension].wait(charges[dimension], now)?);
                }
                let confirmed = if wait.is_zero() {
                    state.sequence += 1;
                    PerDimension::from_fn(|dimension| {
                        state.buckets[dimension].reserve(charges[dimension])
                    })
                } else {
                    PerDimension::from_fn(|_| 0)
                };
                (wait, state.sequence, confirmed)
            };
            if wait.is_zero() {
                return Ok(Reservation {
                    entry: Arc::clone(&entry),
                    charges,
                    confirmed,
                    sequence,
                });
            }
            if deadline.is_some_and(|at| now >= at) {
                return Err(expired());
            }
            queued = true;
            let wake = now.checked_add(wait).into_iter().chain(deadline).min();
            if let Some(wake) = wake {
                tokio::select! {
                    () = tokio::time::sleep_until(wake) => {},
                    _ = notifications.changed() => {},
                }
            } else {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the sender lives in `entry`, so the wait ends only with a change"
                )]
                let _ = notifications.changed().await;
            }
        }
    }
}

struct Entry {
    queue: Queue<()>,
    changed: watch::Sender<()>,
    state: Mutex<State>,
}

impl Entry {
    fn new(limits: Limits, now: Instant) -> Self {
        Self {
            queue: Queue::default(),
            changed: watch::channel(()).0,
            state: Mutex::new(State {
                sequence: 0,
                cooldown: None,
                discovered: limits != Limits::default(),
                buckets: PerDimension::from_fn(|d| {
                    Bucket::new(
                        d,
                        match d {
                            Dimension::Requests => limits.requests,
                            Dimension::Tokens => limits.tokens,
                            Dimension::Input | Dimension::Output | Dimension::Project => None,
                        },
                        now,
                    )
                }),
            }),
        }
    }
}

struct State {
    sequence: u64,
    cooldown: Option<Delay>,
    discovered: bool,
    buckets: PerDimension<Bucket>,
}

/// A granted request, with the ordering information needed to reconcile concurrent responses.
pub struct Reservation {
    entry: Arc<Entry>,
    charges: PerDimension<u64>,
    confirmed: PerDimension<u128>,
    sequence: u64,
}

impl fmt::Debug for Reservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reservation")
            .field("sequence", &self.sequence)
            .finish_non_exhaustive()
    }
}

impl Reservation {
    /// Applies provider headers before releasing this request from the
    /// outstanding set. A stale reply cannot replace a newer budget.
    ///
    /// `wall` is the wall-clock time the response arrived, from the
    /// client's [`Clock`](verona_types::time::Clock). A `retry-after` date
    /// and an absolute reset time are measured from it.
    pub fn observe(self, status: StatusCode, headers: &HeaderMap, wall: Timestamp) {
        let now = Instant::now();
        let mut state = self
            .entry
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.discovered = true;
        if matches!(status.as_u16(), 429 | 503)
            && let Some(delay) = parse_retry_after(headers, wall)
        {
            let prior = state
                .cooldown
                .map_or(Duration::ZERO, |delay| delay.remaining(now));
            state.cooldown = Some(Delay {
                since: now,
                duration: prior.max(delay),
            });
        }
        for dimension in Dimension::ALL {
            if let Some(hint) = headers::hint(dimension, headers, wall) {
                let bucket = &mut state.buckets[dimension];
                let others = bucket.issued - self.confirmed[dimension];
                bucket.observe(&hint, others, self.charges[dimension], self.sequence, now);
            }
        }
        drop(state);
        self.entry.changed.send_replace(());
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut state = self
            .entry
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for dimension in Dimension::ALL {
            state.buckets[dimension].inflight -= u128::from(self.charges[dimension]);
        }
        if !state.discovered {
            self.entry.changed.send_replace(());
        }
    }
}

#[derive(Clone, Copy)]
struct Delay {
    since: Instant,
    duration: Duration,
}

impl Delay {
    fn remaining(self, now: Instant) -> Duration {
        self.duration
            .saturating_sub(now.saturating_duration_since(self.since))
    }
}

struct Bucket {
    dimension: Dimension,
    ceiling: Option<NonZeroU32>,
    quota: Option<Quota>,
    reported_rate: Option<NonZeroU32>,
    // Credit is time: one cell costs the governor quota's refill interval.
    credit: Duration,
    updated: Instant,
    window: Option<(u64, Delay)>,
    inflight: u128,
    issued: u128,
    observed: u64,
}

impl Bucket {
    fn new(dimension: Dimension, ceiling: Option<NonZeroU32>, now: Instant) -> Self {
        let quota = ceiling.map(|n| dimension.quota(n));
        Self {
            dimension,
            ceiling,
            quota,
            reported_rate: None,
            credit: quota
                .as_ref()
                .map_or(Duration::ZERO, Quota::burst_size_replenished_in),
            updated: now,
            window: None,
            inflight: 0,
            issued: 0,
            observed: 0,
        }
    }

    fn refill(&mut self, now: Instant) {
        if let Some(q) = self.quota {
            self.credit = self
                .credit
                .saturating_add(now.saturating_duration_since(self.updated))
                .min(q.burst_size_replenished_in());
        }
        self.updated = now;
        if self
            .window
            .is_some_and(|(_, delay)| delay.remaining(now).is_zero())
        {
            self.window = None;
        }
    }

    fn wait(&mut self, cost: u64, now: Instant) -> Result<Duration, RateLimitError> {
        self.refill(now);
        let mut wait = Duration::ZERO;
        if let Some(q) = self.quota {
            let capacity = q.burst_size().get();
            let cost = u32::try_from(cost).ok().filter(|c| *c <= capacity).ok_or(
                RateLimitError::ExceedsCapacity {
                    dimension: self.dimension.name(),
                    capacity,
                    requested: cost,
                },
            )?;
            wait = (q.replenish_interval() * cost).saturating_sub(self.credit);
        }
        if let Some((remaining, at)) = self.window
            && cost > remaining
        {
            wait = wait.max(at.remaining(now));
        }
        Ok(wait)
    }

    #[expect(
        clippy::expect_used,
        reason = "the caller reserves under the same lock right after wait admitted this cost, so it is at most the u32 burst size"
    )]
    fn reserve(&mut self, cost: u64) -> u128 {
        if let Some(q) = self.quota {
            self.credit -=
                q.replenish_interval() * u32::try_from(cost).expect("admissible token count");
        }
        if let Some((remaining, _)) = &mut self.window {
            *remaining -= cost;
        }
        // A header may already account for this request and all requests
        // completed before it was sent. Other overlapping or later sends
        // may still be absent from its snapshot, even if they finish first.
        let confirmed = self.issued - self.inflight + u128::from(cost);
        self.inflight += u128::from(cost);
        self.issued += u128::from(cost);
        confirmed
    }

    fn observe(&mut self, hint: &Hint, others: u128, own: u64, sequence: u64, now: Instant) {
        if sequence < self.observed {
            return;
        }
        self.observed = sequence;
        self.refill(now);
        if let Some(limit) = hint.limit {
            self.reported_rate = NonZeroU32::new(limit);
        }
        if let Some(rate) = self.reported_rate {
            let quota = self
                .dimension
                .quota(self.ceiling.map_or(rate, |local| local.min(rate)));
            if self.quota != Some(quota) {
                // Keep spent cells when the provider changes the limit. A
                // lower quota cannot refill a previously used allowance.
                let debt = self.quota.map_or(others + u128::from(own), |old| {
                    u128::from(old.burst_size().get())
                        - self.credit.as_nanos() / old.replenish_interval().as_nanos()
                });
                // A debt beyond u32::MAX already exceeds any burst size.
                let debt = u32::try_from(debt).unwrap_or(u32::MAX);
                let cells = quota.burst_size().get().saturating_sub(debt);
                self.credit = quota.replenish_interval() * cells;
                self.quota = Some(quota);
            }
        }
        let remaining = if hint.limit == Some(0) {
            Some(0)
        } else {
            hint.remaining
        };
        if let Some(remaining) = remaining {
            let others = u64::try_from(others).unwrap_or(u64::MAX);
            let remaining = remaining.saturating_sub(others);
            // A reset timestamp marks *full* replenishment. When we know
            // the provider's rate, start with the observed credit and earn
            // more continuously at the tighter of the server and local rates.
            if self.reported_rate.is_some()
                && let Some(quota) = self.quota
            {
                let cells = u32::try_from(remaining)
                    .unwrap_or(u32::MAX)
                    .min(quota.burst_size().get());
                self.credit = self.credit.min(quota.replenish_interval() * cells);
                self.window = None;
                return;
            }
            // Remaining/reset alone do not establish the refill rate.
            let reset = hint.reset.unwrap_or(Duration::from_secs(60));
            self.window = Some((
                remaining,
                Delay {
                    since: now,
                    duration: reset,
                },
            ));
        }
    }
}

#[cfg(test)]
mod tests;
