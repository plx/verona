//! Retry mechanics shared by every provider adapter.
//!
//! Owned by #53 (HTTP client and retry mechanics).
//!
//! [`RetryPolicy::run`] calls an operation until it succeeds, its error is
//! not [`Retryable`], the attempts run out, or output has been handed to the
//! caller. Between attempts it waits for the server's `retry-after` hint when
//! there is one, and otherwise for an exponential backoff with jitter computed
//! by [`backon`].
//!
//! Every attempt is reported to an [`AttemptObserver`], in order, with its
//! error and the delay chosen after it, so the engine can journal each one.
//! The numbers in a policy (how many attempts, how long to wait) are the
//! engine's to choose; this module only carries them out.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use backon::{BackoffBuilder, ExponentialBackoff, ExponentialBuilder};
use tokio::time::Instant;

/// Classifies an error for [`RetryPolicy::run`].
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelaySource {
    /// The policy's exponential backoff.
    Backoff,
    /// The server's `retry-after` hint.
    RetryAfter,
}

/// Why [`RetryPolicy::run`] stopped after a failed attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

/// What happened in one attempt.
#[derive(Debug)]
pub enum AttemptOutcome<'a, E> {
    /// The attempt succeeded; there will be no more.
    Succeeded,
    /// The attempt failed and another will follow after `delay`.
    Retrying {
        /// The attempt's error.
        error: &'a E,
        /// The wait before the next attempt.
        delay: Duration,
        /// Where `delay` came from.
        source: DelaySource,
    },
    /// The attempt failed and its error is returned to the caller.
    GaveUp {
        /// The attempt's error.
        error: &'a E,
        /// Why there is no further attempt.
        reason: GiveUpReason,
    },
}

/// One attempt, as reported to an [`AttemptObserver`].
#[derive(Debug)]
pub struct AttemptRecord<'a, E> {
    /// The attempt number, starting at 1.
    pub attempt: u32,
    /// The policy's attempt limit.
    pub max_attempts: u32,
    /// How long the attempt ran, by tokio's clock, so a test that pauses
    /// time sees the time it advanced.
    pub elapsed: Duration,
    /// What happened.
    pub outcome: AttemptOutcome<'a, E>,
}

/// Sees every attempt [`RetryPolicy::run`] makes, in order.
///
/// Closures taking `&AttemptRecord<'_, E>` implement this, and so does `()`,
/// which ignores every attempt.
pub trait AttemptObserver<E> {
    /// Called once per attempt, after it finishes and before any wait.
    fn on_attempt(&mut self, record: &AttemptRecord<'_, E>);
}

impl<E, F> AttemptObserver<E> for F
where
    F: FnMut(&AttemptRecord<'_, E>),
{
    fn on_attempt(&mut self, record: &AttemptRecord<'_, E>) {
        self(record);
    }
}

impl<E> AttemptObserver<E> for () {
    fn on_attempt(&mut self, _record: &AttemptRecord<'_, E>) {}
}

/// Records whether any output of a [`RetryPolicy::run`] has reached the
/// caller.
///
/// One gate is shared by every attempt of a run. Clones share the flag, so
/// a stream adapter can hold one and mark it when it yields its first event.
#[derive(Debug, Clone, Default)]
pub struct OutputGate(Arc<AtomicBool>);

impl OutputGate {
    /// Records that output has reached the caller. It cannot be unmarked.
    pub fn mark_delivered(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Whether output has reached the caller.
    #[must_use]
    pub fn is_delivered(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// What the operation passed to [`RetryPolicy::run`] gets for each attempt.
#[derive(Debug, Clone)]
pub struct Attempt {
    number: u32,
    gate: OutputGate,
}

impl Attempt {
    /// The attempt number, starting at 1.
    #[must_use]
    pub fn number(&self) -> u32 {
        self.number
    }

    /// The run's output gate.
    #[must_use]
    pub fn output_gate(&self) -> &OutputGate {
        &self.gate
    }

    /// Records that output has reached the caller, which stops further
    /// retries unless [`RetryPolicy::retry_after_output`] is set.
    pub fn mark_output_delivered(&self) {
        self.gate.mark_delivered();
    }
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
        }
    }

    /// Runs `operation` until it succeeds or the policy gives up, reporting
    /// every attempt to `observer`.
    ///
    /// The operation receives an [`Attempt`]; it should call
    /// [`Attempt::mark_output_delivered`] once it hands any output to the
    /// caller, so a later failure is not retried by repeating that output.
    ///
    /// # Errors
    ///
    /// Returns the last attempt's error when the policy gives up. The
    /// observer has already seen why.
    pub async fn run<T, E, F, Fut, O>(&self, mut operation: F, mut observer: O) -> Result<T, E>
    where
        E: Retryable,
        F: FnMut(Attempt) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        O: AttemptObserver<E>,
    {
        let max_attempts = self.attempts();
        let gate = OutputGate::default();
        let mut schedule = self.schedule();
        let mut number = 1;
        loop {
            let started = Instant::now();
            let result = operation(Attempt {
                number,
                gate: gate.clone(),
            })
            .await;
            let elapsed = started.elapsed();
            let error = match result {
                Ok(value) => {
                    tracing::debug!(attempt = number, "attempt succeeded");
                    observer.on_attempt(&AttemptRecord {
                        attempt: number,
                        max_attempts,
                        elapsed,
                        outcome: AttemptOutcome::Succeeded,
                    });
                    return Ok(value);
                }
                Err(error) => error,
            };

            let decision = schedule.after_failure(&error, gate.is_delivered());
            match decision {
                Ok((delay, source)) => {
                    tracing::debug!(
                        attempt = number,
                        ?delay,
                        ?source,
                        "attempt failed, retrying"
                    );
                    observer.on_attempt(&AttemptRecord {
                        attempt: number,
                        max_attempts,
                        elapsed,
                        outcome: AttemptOutcome::Retrying {
                            error: &error,
                            delay,
                            source,
                        },
                    });
                    drop(error);
                    tokio::time::sleep(delay).await;
                    number += 1;
                }
                Err(reason) => {
                    tracing::debug!(attempt = number, ?reason, "attempt failed, giving up");
                    observer.on_attempt(&AttemptRecord {
                        attempt: number,
                        max_attempts,
                        elapsed,
                        outcome: AttemptOutcome::GaveUp {
                            error: &error,
                            reason,
                        },
                    });
                    return Err(error);
                }
            }
        }
    }
}

/// The bounded retry schedule for one provider request.
#[derive(Debug)]
pub struct RetrySchedule<'p> {
    policy: &'p RetryPolicy,
    backoff: ExponentialBackoff,
}

impl RetrySchedule<'_> {
    /// Chooses the wait after the observed failure, consuming one retry.
    ///
    /// # Errors
    ///
    /// Returns the policy's reason when the operation should stop.
    pub fn after_failure<E: Retryable>(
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
    use std::sync::Mutex;

    use super::*;

    #[derive(Debug, PartialEq)]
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

    /// A summary of an attempt that outlives the record.
    #[derive(Debug, PartialEq)]
    enum Seen {
        Ok(u32),
        Retry(u32, Duration, DelaySource),
        GaveUp(u32, GiveUpReason),
    }

    fn recorder(log: &Mutex<Vec<Seen>>) -> impl FnMut(&AttemptRecord<'_, TestError>) + '_ {
        |record| {
            let seen = match &record.outcome {
                AttemptOutcome::Succeeded => Seen::Ok(record.attempt),
                AttemptOutcome::Retrying { delay, source, .. } => {
                    Seen::Retry(record.attempt, *delay, *source)
                }
                AttemptOutcome::GaveUp { reason, .. } => Seen::GaveUp(record.attempt, *reason),
            };
            log.lock().expect("log lock").push(seen);
        }
    }

    #[tokio::test]
    async fn succeeds_first_time() {
        let log = Mutex::new(Vec::new());
        let result = fast()
            .run(|_| async { Ok::<_, TestError>(7) }, recorder(&log))
            .await;
        assert_eq!(result, Ok(7));
        assert_eq!(*log.lock().expect("log lock"), [Seen::Ok(1)]);
    }

    #[tokio::test]
    async fn backs_off_exponentially_then_succeeds() {
        let log = Mutex::new(Vec::new());
        let result = fast()
            .run(
                |attempt| async move {
                    if attempt.number() < 4 {
                        Err(TRANSIENT)
                    } else {
                        Ok(attempt.number())
                    }
                },
                recorder(&log),
            )
            .await;
        assert_eq!(result, Ok(4));
        let ms = Duration::from_millis;
        assert_eq!(
            *log.lock().expect("log lock"),
            [
                Seen::Retry(1, ms(1), DelaySource::Backoff),
                Seen::Retry(2, ms(2), DelaySource::Backoff),
                Seen::Retry(3, ms(4), DelaySource::Backoff),
                Seen::Ok(4),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_attempt_is_timed_by_the_tokio_clock() {
        let elapsed = Mutex::new(Vec::new());
        let result = fast()
            .run(
                |attempt| async move {
                    let secs = 30 * u64::from(attempt.number());
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                    if attempt.number() < 2 {
                        Err(TRANSIENT)
                    } else {
                        Ok(())
                    }
                },
                |record: &AttemptRecord<'_, TestError>| {
                    elapsed.lock().expect("log lock").push(record.elapsed);
                },
            )
            .await;
        assert_eq!(result, Ok(()));
        // The paused clock jumps to the end of each sleep, so the attempts
        // take no real time but report the time the clock moved. The backoff
        // between them is not part of either attempt.
        assert_eq!(
            *elapsed.lock().expect("log lock"),
            [Duration::from_secs(30), Duration::from_secs(60)]
        );
    }

    #[tokio::test]
    async fn gives_up_when_attempts_run_out() {
        let log = Mutex::new(Vec::new());
        let policy = RetryPolicy {
            max_attempts: 2,
            ..fast()
        };
        let result: Result<(), _> = policy
            .run(|_| async { Err(TRANSIENT) }, recorder(&log))
            .await;
        assert_eq!(result, Err(TRANSIENT));
        assert_eq!(
            *log.lock().expect("log lock"),
            [
                Seen::Retry(1, Duration::from_millis(1), DelaySource::Backoff),
                Seen::GaveUp(2, GiveUpReason::AttemptsExhausted),
            ]
        );
    }

    #[tokio::test]
    async fn zero_attempts_means_one() {
        let log = Mutex::new(Vec::new());
        let policy = RetryPolicy {
            max_attempts: 0,
            ..fast()
        };
        let result: Result<(), _> = policy
            .run(|_| async { Err(TRANSIENT) }, recorder(&log))
            .await;
        assert!(result.is_err());
        assert_eq!(
            *log.lock().expect("log lock"),
            [Seen::GaveUp(1, GiveUpReason::AttemptsExhausted)]
        );
    }

    #[tokio::test]
    async fn does_not_retry_permanent_errors() {
        let log = Mutex::new(Vec::new());
        let result: Result<(), _> = fast()
            .run(
                |_| async {
                    Err(TestError {
                        retryable: false,
                        retry_after: None,
                    })
                },
                recorder(&log),
            )
            .await;
        assert!(result.is_err());
        assert_eq!(
            *log.lock().expect("log lock"),
            [Seen::GaveUp(1, GiveUpReason::NotRetryable)]
        );
    }

    #[tokio::test]
    async fn honors_retry_after_and_its_limit() {
        let log = Mutex::new(Vec::new());
        let policy = RetryPolicy {
            max_retry_after: Some(Duration::from_millis(50)),
            ..fast()
        };
        let result: Result<(), _> = policy
            .run(
                |attempt| async move {
                    let wait = if attempt.number() == 1 { 20 } else { 500 };
                    Err(TestError {
                        retryable: true,
                        retry_after: Some(Duration::from_millis(wait)),
                    })
                },
                recorder(&log),
            )
            .await;
        assert!(result.is_err());
        assert_eq!(
            *log.lock().expect("log lock"),
            [
                Seen::Retry(1, Duration::from_millis(20), DelaySource::RetryAfter),
                Seen::GaveUp(
                    2,
                    GiveUpReason::RetryAfterTooLong {
                        requested: Duration::from_millis(500)
                    }
                ),
            ]
        );
    }

    #[tokio::test]
    async fn stops_after_output_is_delivered() {
        let log = Mutex::new(Vec::new());
        let result: Result<(), _> = fast()
            .run(
                |attempt| async move {
                    if attempt.number() == 2 {
                        attempt.mark_output_delivered();
                    }
                    Err(TRANSIENT)
                },
                recorder(&log),
            )
            .await;
        assert!(result.is_err());
        assert_eq!(
            *log.lock().expect("log lock"),
            [
                Seen::Retry(1, Duration::from_millis(1), DelaySource::Backoff),
                Seen::GaveUp(2, GiveUpReason::OutputDelivered),
            ]
        );
    }

    #[tokio::test]
    async fn retries_after_output_when_opted_in() {
        let log = Mutex::new(Vec::new());
        let policy = RetryPolicy {
            retry_after_output: true,
            ..fast()
        };
        let result = policy
            .run(
                |attempt| async move {
                    attempt.mark_output_delivered();
                    if attempt.number() == 1 {
                        Err(TRANSIENT)
                    } else {
                        Ok(())
                    }
                },
                recorder(&log),
            )
            .await;
        assert_eq!(result, Ok(()));
        assert_eq!(
            *log.lock().expect("log lock"),
            [
                Seen::Retry(1, Duration::from_millis(1), DelaySource::Backoff),
                Seen::Ok(2),
            ]
        );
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

    #[test]
    fn unit_observer_compiles() {
        fn takes<O: AttemptObserver<TestError>>(_: O) {}
        takes(());
    }
}
