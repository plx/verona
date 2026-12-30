//! Retry mechanics shared by every provider adapter.
//!
//! Owned by #53 (HTTP client and retry mechanics).
//!
//! A caller makes one [`RetryPolicy::schedule`] for each request and drives
//! the attempts itself, because it waits under its own cancellation, deadline
//! and steering. After each failed attempt it asks
//! [`RetrySchedule::after_failure`] what to do. The answer is a wait before
//! the next attempt, or the reason to stop: the error is not [`Retryable`],
//! the attempts ran out, output has reached the caller, or the server asked
//! for too long a wait. When the caller knows more than the error's class says
//! and stops by itself, it calls [`RetrySchedule::give_up`]. The wait is the
//! server's `retry-after` hint when there is one, and otherwise an exponential
//! backoff with jitter computed by [`backon`].
//!
//! The schedule logs each decision. It neither sends nor sleeps, and it
//! records nothing, so the engine journals each attempt. The numbers in a
//! policy (how many attempts, how long to wait) are the engine's to choose;
//! this module only carries them out.

use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBackoff, ExponentialBuilder};
use verona_log::Loggable;

/// Classifies an error for [`RetrySchedule::after_failure`].
pub trait Retryable {
    /// Whether another attempt could succeed.
    fn is_retryable(&self) -> bool;

    /// How long the server asked the client to wait, if it said.
    fn retry_after(&self) -> Option<Duration> {
        None
    }
}

/// How many times to try an operation and how long to wait in between.
#[derive(Debug, Clone, PartialEq)]
pub struct RetryPolicy {
    /// Total attempts, including the first. Zero is treated as one.
    pub max_attempts: u32,
    /// Backoff before the first retry.
    pub initial_delay: Duration,
    /// Upper bound on the backoff before jitter.
    pub max_delay: Duration,
    /// Growth of the backoff from one retry to the next.
    pub factor: f32,
    /// Add up to 100% random jitter to each backoff.
    pub jitter: bool,
    /// Seed for the jitter, for reproducible delays in tests.
    pub jitter_seed: Option<u64>,
    /// Give up rather than wait when the server asks for more than this.
    /// `None` honors any `retry-after`.
    pub max_retry_after: Option<Duration>,
    /// Keep retrying after output has reached the caller. Off by default,
    /// because a retry would repeat output the caller already has.
    pub retry_after_output: bool,
}

impl Default for RetryPolicy {
    /// Three attempts, backoff from 500 ms doubling up to 8 s with jitter,
    /// and server hints honored up to 60 s.
    fn default() -> Self {
        Self {
            max_attempts: 3,
            initial_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(8),
            factor: 2.0,
            jitter: true,
            jitter_seed: None,
            max_retry_after: Some(Duration::from_secs(60)),
            retry_after_output: false,
        }
    }
}

/// Where the delay before a retry came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Loggable)]
#[serde(rename_all = "snake_case")]
pub enum DelaySource {
    /// The policy's exponential backoff.
    Backoff,
    /// The server's `retry-after` hint.
    RetryAfter,
}

/// Why a [`RetrySchedule`] allows no attempt after a failed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Loggable)]
#[serde(rename_all = "snake_case")]
pub enum GiveUpReason {
    /// The error is not [`Retryable`].
    NotRetryable,
    /// The policy's attempts are used up.
    AttemptsExhausted,
    /// Output reached the caller and the policy does not retry after that.
    OutputDelivered,
    /// The server asked to wait longer than [`RetryPolicy::max_retry_after`].
    RetryAfterTooLong {
        /// The wait the server asked for.
        requested: Duration,
    },
}

impl RetryPolicy {
    /// The policy's attempt limit, at least one.
    #[must_use]
    pub fn attempts(&self) -> u32 {
        self.max_attempts.max(1)
    }

    fn backoff(&self) -> ExponentialBackoff {
        let retries = usize::try_from(self.attempts() - 1).unwrap_or(usize::MAX);
        let mut builder = ExponentialBuilder::new()
            .with_min_delay(self.initial_delay)
            .with_max_delay(self.max_delay)
            .with_factor(self.factor)
            .with_max_times(retries);
        if self.jitter {
            builder = builder.with_jitter();
        }
        if let Some(seed) = self.jitter_seed {
            builder = builder.with_jitter_seed(seed);
        }
        builder.build()
    }

    /// Creates an independent retry schedule for a caller that drives its own
    /// attempts and waits, such as an engine accepting input during backoff.
    #[must_use]
    pub fn schedule(&self) -> RetrySchedule<'_> {
        RetrySchedule {
            policy: self,
            backoff: self.backoff(),
            failures: 0,
        }
    }
}

/// The bounded retry schedule for one provider request.
#[derive(Debug)]
pub struct RetrySchedule<'p> {
    policy: &'p RetryPolicy,
    backoff: ExponentialBackoff,
    /// The failures observed so far, so also the number of the last attempt
    /// that failed.
    failures: u32,
}

impl RetrySchedule<'_> {
    /// Chooses the wait after the observed failure, consuming one retry, and
    /// logs the decision with the number of the failed attempt.
    ///
    /// `output_delivered` says whether any output of the request has reached
    /// the caller. The policy then stops, because another attempt would repeat
    /// that output, unless [`RetryPolicy::retry_after_output`] is set.
    ///
    /// # Errors
    ///
    /// Returns the policy's reason when the operation should stop.
    pub fn after_failure<E: Retryable>(
        &mut self,
        error: &E,
        output_delivered: bool,
    ) -> Result<(Duration, DelaySource), GiveUpReason> {
        let decision = self.decide(error, output_delivered);
        self.log_decision(decision);
        decision
    }

    /// Ends the schedule after a failure of the provider that the caller will
    /// not retry, whatever [`Retryable`] says, such as a spent quota. Logs the
    /// decision as [`Self::after_failure`] does, so that the log says why the
    /// attempts ended. A failure that is not the provider's, such as the
    /// caller's own deadline, needs no call.
    pub fn give_up(&mut self) -> GiveUpReason {
        let reason = GiveUpReason::NotRetryable;
        self.log_decision(Err(reason));
        reason
    }

    /// Counts the failed attempt and logs what was decided about it.
    fn log_decision(&mut self, decision: Result<(Duration, DelaySource), GiveUpReason>) {
        self.failures = self.failures.saturating_add(1);
        let attempt = self.failures;
        match decision {
            // The caller can still stop, for example at its own deadline.
            Ok((delay, source)) => {
                verona_log::debug!("attempt failed, retry allowed"; attempt, delay, source);
            }
            Err(reason) => {
                verona_log::debug!("attempt failed, giving up"; attempt, reason);
            }
        }
    }

    fn decide<E: Retryable>(
        &mut self,
        error: &E,
        output_delivered: bool,
    ) -> Result<(Duration, DelaySource), GiveUpReason> {
        if !error.is_retryable() {
            return Err(GiveUpReason::NotRetryable);
        }
        if output_delivered && !self.policy.retry_after_output {
            return Err(GiveUpReason::OutputDelivered);
        }
        // Draw from the backoff even when the server names the delay, so the
        // attempt limit and the backoff's growth stay in step.
        let backoff_delay = self.backoff.next().ok_or(GiveUpReason::AttemptsExhausted)?;
        match error.retry_after() {
            Some(requested)
                if self
                    .policy
                    .max_retry_after
                    .is_some_and(|max| requested > max) =>
            {
                Err(GiveUpReason::RetryAfterTooLong { requested })
            }
            Some(requested) => Ok((requested, DelaySource::RetryAfter)),
            None => Ok((backoff_delay, DelaySource::Backoff)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy)]
    struct TestError {
        retryable: bool,
        retry_after: Option<Duration>,
    }

    impl Retryable for TestError {
        fn is_retryable(&self) -> bool {
            self.retryable
        }

        fn retry_after(&self) -> Option<Duration> {
            self.retry_after
        }
    }

    const TRANSIENT: TestError = TestError {
        retryable: true,
        retry_after: None,
    };

    fn fast() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 4,
            initial_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(4),
            jitter: false,
            ..RetryPolicy::default()
        }
    }

    const fn hinted(retry_after: Duration) -> TestError {
        TestError {
            retryable: true,
            retry_after: Some(retry_after),
        }
    }

    type Decision = Result<(Duration, DelaySource), GiveUpReason>;

    /// What one schedule of `policy` decides after each of these failures,
    /// each with whether output has reached the caller by then.
    fn decisions(
        policy: &RetryPolicy,
        failures: impl IntoIterator<Item = (TestError, bool)>,
    ) -> Vec<Decision> {
        let mut schedule = policy.schedule();
        failures
            .into_iter()
            .map(|(error, delivered)| schedule.after_failure(&error, delivered))
            .collect()
    }

    const fn backoff(ms: u64) -> (Duration, DelaySource) {
        (Duration::from_millis(ms), DelaySource::Backoff)
    }

    #[test]
    fn backs_off_exponentially_up_to_the_bound() {
        let policy = RetryPolicy {
            max_attempts: 5,
            ..fast()
        };
        assert_eq!(
            decisions(&policy, [(TRANSIENT, false); 4]),
            [
                Ok(backoff(1)),
                Ok(backoff(2)),
                Ok(backoff(4)),
                Ok(backoff(4))
            ]
        );
    }

    #[test]
    fn gives_up_when_attempts_run_out() {
        let policy = RetryPolicy {
            max_attempts: 2,
            ..fast()
        };
        assert_eq!(
            decisions(&policy, [(TRANSIENT, false); 2]),
            [Ok(backoff(1)), Err(GiveUpReason::AttemptsExhausted)]
        );
    }

    #[test]
    fn zero_attempts_means_one() {
        let policy = RetryPolicy {
            max_attempts: 0,
            ..fast()
        };
        assert_eq!(policy.attempts(), 1);
        assert_eq!(
            decisions(&policy, [(TRANSIENT, false)]),
            [Err(GiveUpReason::AttemptsExhausted)]
        );
    }

    #[test]
    fn does_not_retry_permanent_errors() {
        let permanent = TestError {
            retryable: false,
            retry_after: None,
        };
        assert_eq!(
            decisions(&fast(), [(permanent, false)]),
            [Err(GiveUpReason::NotRetryable)]
        );
    }

    #[test]
    fn a_caller_that_gives_up_counts_the_attempt() {
        let policy = fast();
        let mut schedule = policy.schedule();
        assert!(schedule.after_failure(&TRANSIENT, false).is_ok());
        assert_eq!(schedule.give_up(), GiveUpReason::NotRetryable);
        assert_eq!(schedule.failures, 2);
    }

    #[test]
    fn honors_retry_after_and_its_limit() {
        let max = Duration::from_millis(50);
        let policy = RetryPolicy {
            max_retry_after: Some(max),
            ..fast()
        };
        let requested = Duration::from_millis(51);
        assert_eq!(
            decisions(
                &policy,
                [
                    (hinted(max), false),
                    (TRANSIENT, false),
                    (hinted(requested), false),
                ]
            ),
            [
                Ok((max, DelaySource::RetryAfter)),
                // The hint used up the first step of the backoff.
                Ok(backoff(2)),
                Err(GiveUpReason::RetryAfterTooLong { requested }),
            ]
        );
    }

    #[test]
    fn a_retry_after_does_not_extend_the_attempts() {
        let policy = RetryPolicy {
            max_attempts: 2,
            ..fast()
        };
        let wait = Duration::from_millis(20);
        assert_eq!(
            decisions(&policy, [(hinted(wait), false); 2]),
            [
                Ok((wait, DelaySource::RetryAfter)),
                Err(GiveUpReason::AttemptsExhausted),
            ]
        );
    }

    #[test]
    fn stops_after_output_is_delivered() {
        assert_eq!(
            decisions(&fast(), [(TRANSIENT, false), (TRANSIENT, true)]),
            [Ok(backoff(1)), Err(GiveUpReason::OutputDelivered)]
        );
    }

    #[test]
    fn retries_after_output_when_opted_in() {
        let policy = RetryPolicy {
            retry_after_output: true,
            ..fast()
        };
        assert_eq!(decisions(&policy, [(TRANSIENT, true)]), [Ok(backoff(1))]);
    }

    #[test]
    fn jitter_stays_within_one_backoff() {
        let policy = RetryPolicy {
            max_attempts: 6,
            initial_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(10),
            jitter: true,
            jitter_seed: Some(42),
            ..RetryPolicy::default()
        };
        let delays: Vec<_> = policy.backoff().collect();
        assert_eq!(delays.len(), 5);
        let mut base = Duration::from_millis(100);
        for delay in delays {
            assert!(delay >= base && delay <= base * 2, "{delay:?} vs {base:?}");
            base *= 2;
        }
        assert_eq!(
            policy.backoff().collect::<Vec<_>>(),
            policy.backoff().collect::<Vec<_>>(),
            "a seed makes jitter reproducible"
        );
    }
}
