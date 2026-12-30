//! Wall-clock time: one instant type and one injectable clock.
//!
//! Owned by #762: One timestamp type and one injectable clock, reachable
//! from every crate.
//!
//! - [`Timestamp`] is a moment, in milliseconds since the Unix epoch (spec
//!   3.2). Its helpers convert from [`SystemTime`] and to and from whole
//!   seconds, and add and subtract [`Duration`]s, each with a stated rule
//!   for values past the range of `i64` milliseconds. Because the spec
//!   names it, `verona_model::refs::Timestamp` names it too; it lives here
//!   so that every crate can reach it.
//! - [`Clock`] is where code gets the current time. Code that stamps or
//!   compares wall-clock times takes a `&dyn Clock` or `Arc<dyn Clock>` from
//!   its caller, so that a test or a replay can fix the times it sees.
//! - [`SystemClock`] reads the system's wall clock. It is the only sanctioned
//!   way to read the wall clock for a timestamp: a host or a binary makes one
//!   where it starts and passes it down. It is the one item in this crate
//!   that reads anything outside the process. `verona-model` and
//!   `verona-content` never name it, which
//!   `crates/verona-core/tests/workspace_layout.rs` checks: their code takes
//!   a `&dyn Clock` from its caller, and the reducer reads no clock at all.
//! - [`ManualClock`] returns the time it was last set to, for tests in any
//!   crate.
//!
//! Timestamps never decide the order of events; the session's sequence
//! numbers do (spec 2). Monotonic time for timeouts and elapsed spans is an
//! `Instant`, not this module: `tokio::time::Instant` on a tokio runtime, so
//! a test that pauses time controls it, and `std::time::Instant` in a wait
//! that blocks its thread.
//!
//! [`SystemTime`]: std::time::SystemTime
//!
//! # Rules
//!
//! - Document what each [`Timestamp`] helper does at the ends of the `i64`
//!   range, and test it there and before the epoch.

use std::fmt;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// A moment in time, as milliseconds since the Unix epoch in UTC (spec 3.2).
///
/// Timestamps help with display, duration, and diagnosis. They never decide
/// event order or context membership (spec 2); the session sequence number
/// does that.
///
/// It serializes as a bare JSON number of milliseconds. Every `i64` is a
/// valid timestamp, including the negative values before the epoch. The
/// helpers that could leave that range saturate at [`Timestamp::MIN`] or
/// [`Timestamp::MAX`], as each one documents.
///
/// `verona_model::refs::Timestamp` names the same type.
///
/// ```
/// use std::time::Duration;
/// use verona_types::time::Timestamp;
///
/// let at = Timestamp::from_unix_secs(1_767_225_600);
/// assert_eq!(at.as_millis(), 1_767_225_600_000);
/// let later = at.saturating_add(Duration::from_millis(1_500));
/// assert_eq!(later.saturating_duration_since(at), Duration::from_millis(1_500));
/// assert_eq!(at.saturating_duration_since(later), Duration::ZERO);
/// assert_eq!(serde_json::to_string(&later).unwrap(), "1767225601500");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Timestamp(i64);

impl Timestamp {
    /// The Unix epoch, 1970-01-01T00:00:00Z.
    pub const UNIX_EPOCH: Self = Self(0);

    /// The earliest timestamp, `i64::MIN` milliseconds.
    pub const MIN: Self = Self(i64::MIN);

    /// The latest timestamp, `i64::MAX` milliseconds.
    pub const MAX: Self = Self(i64::MAX);

    /// Builds a timestamp from milliseconds since the Unix epoch.
    #[must_use]
    pub const fn from_millis(millis: i64) -> Self {
        Self(millis)
    }

    /// Milliseconds since the Unix epoch.
    #[must_use]
    pub const fn as_millis(self) -> i64 {
        self.0
    }

    /// The timestamp `secs` whole seconds after the Unix epoch, for a value
    /// stored in seconds, such as an OAuth token's expiry.
    ///
    /// A value whose milliseconds do not fit in an `i64` saturates at
    /// [`Timestamp::MIN`] or [`Timestamp::MAX`].
    #[must_use]
    pub const fn from_unix_secs(secs: i64) -> Self {
        Self(secs.saturating_mul(1_000))
    }

    /// Whole seconds since the Unix epoch, for a value stored in seconds.
    ///
    /// A fraction of a second is dropped by rounding down, toward the
    /// earlier second, so a timestamp before the epoch gives the second that
    /// holds it: -1 ms gives -1 s. Every result fits, so nothing saturates.
    /// [`Timestamp::from_unix_secs`] of the result is never later than the
    /// timestamp.
    #[must_use]
    pub const fn as_unix_secs(self) -> i64 {
        self.0.div_euclid(1_000)
    }

    /// The timestamp `by` after this one.
    ///
    /// Only whole milliseconds of `by` count; a finer part is dropped. A sum
    /// past the latest timestamp saturates at [`Timestamp::MAX`].
    #[must_use]
    pub fn saturating_add(self, by: Duration) -> Self {
        // A `Duration` longer than `u64::MAX` milliseconds takes even
        // `Timestamp::MIN` past the latest timestamp, so clamping it there
        // keeps the result.
        let millis = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
        Self(self.0.saturating_add_unsigned(millis))
    }

    /// The time from `earlier` to this timestamp, or [`Duration::ZERO`] if
    /// `earlier` is not before it.
    ///
    /// No two timestamps are more than `u64::MAX` milliseconds apart, so the
    /// result is exact.
    #[must_use]
    pub const fn saturating_duration_since(self, earlier: Self) -> Duration {
        if self.0 <= earlier.0 {
            Duration::ZERO
        } else {
            Duration::from_millis(self.0.abs_diff(earlier.0))
        }
    }
}

/// Converts a system time to whole milliseconds since the Unix epoch.
///
/// A fraction of a millisecond is dropped, which rounds toward the epoch:
/// 1.5 ms after it gives 1 ms, and 1.5 ms before it gives -1 ms. A time
/// whose milliseconds do not fit in an `i64` saturates at
/// [`Timestamp::MIN`] or [`Timestamp::MAX`].
impl From<SystemTime> for Timestamp {
    fn from(time: SystemTime) -> Self {
        match time.duration_since(UNIX_EPOCH) {
            Ok(after) => Self(i64::try_from(after.as_millis()).unwrap_or(i64::MAX)),
            Err(before) => Self(
                i64::try_from(before.duration().as_millis()).map_or(i64::MIN, |millis| -millis),
            ),
        }
    }
}

/// A source of the current wall-clock time.
///
/// Event order never depends on it (spec 2): the journal's sequence numbers
/// order events. Code takes a clock from its caller instead of reading the
/// system's, so that tests and replay can fix the times it records.
/// [`SystemClock`] is the clock a host passes down; [`ManualClock`] is a
/// settable one for tests.
pub trait Clock: Send + Sync + fmt::Debug {
    /// The current time.
    fn now(&self) -> Timestamp;
}

/// The system's wall clock.
///
/// This is the only sanctioned way to read the wall clock for a timestamp.
/// A host or a binary makes one where it starts and passes it down as a
/// `&dyn Clock` or `Arc<dyn Clock>`; library code takes the clock from its
/// caller instead of naming this type. `verona-model` and `verona-content`
/// never name it.
///
/// Each reading asks the operating system, so two readings can differ, and
/// a later one can be earlier when the system clock is set back.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    #[expect(
        clippy::disallowed_methods,
        reason = "SystemClock is the one sanctioned wall-clock read that the injected clock (#762) wraps"
    )]
    fn now(&self) -> Timestamp {
        Timestamp::from(SystemTime::now())
    }
}

/// A clock that returns the time it was last set to, for tests.
///
/// It never moves on its own; [`ManualClock::set`] and
/// [`ManualClock::advance`] move it. It takes `&self` throughout, so one
/// clock in an `Arc` can be shared by everything under test. The default
/// clock reads [`Timestamp::UNIX_EPOCH`].
///
/// ```
/// use std::time::Duration;
/// use verona_types::time::{Clock, ManualClock, Timestamp};
///
/// let clock = ManualClock::new(Timestamp::from_millis(1_000));
/// assert_eq!(clock.now(), Timestamp::from_millis(1_000));
/// clock.advance(Duration::from_secs(2));
/// assert_eq!(clock.now(), Timestamp::from_millis(3_000));
/// clock.set(Timestamp::UNIX_EPOCH);
/// assert_eq!(clock.now(), Timestamp::UNIX_EPOCH);
/// ```
#[derive(Debug, Default)]
pub struct ManualClock(AtomicI64);

impl ManualClock {
    /// A clock that reads `at` until it is moved.
    #[must_use]
    pub const fn new(at: Timestamp) -> Self {
        Self(AtomicI64::new(at.0))
    }

    /// Sets the time the clock reads.
    pub fn set(&self, at: Timestamp) {
        self.0.store(at.0, Ordering::SeqCst);
    }

    /// Moves the clock later by `by`, by the rule of
    /// [`Timestamp::saturating_add`].
    pub fn advance(&self, by: Duration) {
        self.0.update(Ordering::SeqCst, Ordering::SeqCst, |millis| {
            Timestamp(millis).saturating_add(by).0
        });
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Timestamp {
        Timestamp(self.0.load(Ordering::SeqCst))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const I64_MAX_MILLIS: u64 = i64::MAX.unsigned_abs();
    const I64_MIN_MILLIS_ABS: u64 = i64::MIN.unsigned_abs();

    /// `SystemTime` cannot hold every `Duration` on every platform. Each
    /// case that needs a time far from the epoch runs only where it fits.
    fn after_epoch(duration: Duration) -> Option<SystemTime> {
        UNIX_EPOCH.checked_add(duration)
    }

    fn before_epoch(duration: Duration) -> Option<SystemTime> {
        UNIX_EPOCH.checked_sub(duration)
    }

    #[test]
    fn from_system_time_counts_whole_milliseconds_toward_the_epoch() {
        assert_eq!(Timestamp::from(UNIX_EPOCH), Timestamp::UNIX_EPOCH);
        assert_eq!(
            Timestamp::from(UNIX_EPOCH + Duration::from_micros(1_500)),
            Timestamp::from_millis(1)
        );
        assert_eq!(
            Timestamp::from(UNIX_EPOCH - Duration::from_micros(1_500)),
            Timestamp::from_millis(-1)
        );
        assert_eq!(
            Timestamp::from(UNIX_EPOCH - Duration::from_micros(999)),
            Timestamp::from_millis(0)
        );
        assert_eq!(
            Timestamp::from(UNIX_EPOCH - Duration::from_millis(20)),
            Timestamp::from_millis(-20)
        );
    }

    #[test]
    fn from_system_time_saturates_past_the_i64_range() {
        let cases = [
            (
                after_epoch(Duration::from_millis(I64_MAX_MILLIS)),
                Timestamp::MAX,
            ),
            (
                after_epoch(Duration::from_millis(I64_MAX_MILLIS + 1)),
                Timestamp::MAX,
            ),
            (after_epoch(Duration::MAX), Timestamp::MAX),
            (
                before_epoch(Duration::from_millis(I64_MAX_MILLIS)),
                Timestamp::from_millis(-i64::MAX),
            ),
            (
                before_epoch(Duration::from_millis(I64_MIN_MILLIS_ABS)),
                Timestamp::MIN,
            ),
            (
                before_epoch(Duration::from_millis(I64_MIN_MILLIS_ABS + 1)),
                Timestamp::MIN,
            ),
            (before_epoch(Duration::MAX), Timestamp::MIN),
        ];
        for (time, expected) in cases {
            if let Some(time) = time {
                assert_eq!(Timestamp::from(time), expected, "{time:?}");
            }
        }
    }

    #[test]
    fn unix_seconds_round_down_and_saturate() {
        assert_eq!(Timestamp::from_unix_secs(0), Timestamp::UNIX_EPOCH);
        assert_eq!(Timestamp::from_unix_secs(-2).as_millis(), -2_000);
        assert_eq!(
            Timestamp::from_unix_secs(1_767_225_600).as_millis(),
            1_767_225_600_000
        );
        assert_eq!(Timestamp::from_unix_secs(i64::MAX), Timestamp::MAX);
        assert_eq!(Timestamp::from_unix_secs(i64::MIN), Timestamp::MIN);
        assert_eq!(
            Timestamp::from_unix_secs(i64::MAX / 1_000).as_millis(),
            i64::MAX / 1_000 * 1_000
        );

        assert_eq!(Timestamp::from_millis(1_999).as_unix_secs(), 1);
        assert_eq!(Timestamp::from_millis(2_000).as_unix_secs(), 2);
        assert_eq!(Timestamp::from_millis(-1).as_unix_secs(), -1);
        assert_eq!(Timestamp::from_millis(-1_000).as_unix_secs(), -1);
        assert_eq!(Timestamp::from_millis(-1_001).as_unix_secs(), -2);
        assert_eq!(Timestamp::MAX.as_unix_secs(), i64::MAX / 1_000);
        assert_eq!(Timestamp::MIN.as_unix_secs(), i64::MIN / 1_000 - 1);
        for at in [
            Timestamp::MIN,
            Timestamp::from_millis(-1_001),
            Timestamp::from_millis(-1),
            Timestamp::UNIX_EPOCH,
            Timestamp::from_millis(1_999),
            Timestamp::MAX,
        ] {
            assert!(Timestamp::from_unix_secs(at.as_unix_secs()) <= at, "{at:?}");
        }
    }

    #[test]
    fn saturating_add_drops_sub_millisecond_parts_and_saturates() {
        let at = Timestamp::from_millis(-5);
        assert_eq!(at.saturating_add(Duration::ZERO), at);
        assert_eq!(
            at.saturating_add(Duration::from_micros(10_999)),
            Timestamp::from_millis(5)
        );
        assert_eq!(
            Timestamp::MAX.saturating_add(Duration::from_millis(1)),
            Timestamp::MAX
        );
        assert_eq!(
            Timestamp::from_millis(i64::MAX - 1).saturating_add(Duration::from_millis(1)),
            Timestamp::MAX
        );
        assert_eq!(
            Timestamp::UNIX_EPOCH.saturating_add(Duration::MAX),
            Timestamp::MAX
        );
        assert_eq!(
            Timestamp::MIN.saturating_add(Duration::from_millis(u64::MAX)),
            Timestamp::MAX
        );
        assert_eq!(
            Timestamp::MIN.saturating_add(Duration::from_millis(I64_MAX_MILLIS)),
            Timestamp::from_millis(-1)
        );
    }

    #[test]
    fn saturating_duration_since_is_exact_or_zero() {
        let earlier = Timestamp::from_millis(-1_500);
        let later = Timestamp::from_millis(2_500);
        assert_eq!(
            later.saturating_duration_since(earlier),
            Duration::from_millis(4_000)
        );
        assert_eq!(earlier.saturating_duration_since(later), Duration::ZERO);
        assert_eq!(later.saturating_duration_since(later), Duration::ZERO);
        assert_eq!(
            Timestamp::MAX.saturating_duration_since(Timestamp::MIN),
            Duration::from_millis(u64::MAX)
        );
        assert_eq!(
            Timestamp::MIN.saturating_duration_since(Timestamp::MAX),
            Duration::ZERO
        );
        assert_eq!(
            Timestamp::UNIX_EPOCH.saturating_duration_since(Timestamp::MIN),
            Duration::from_millis(I64_MIN_MILLIS_ABS)
        );
    }

    #[test]
    fn serializes_as_a_bare_number_at_the_limits() {
        for (at, text) in [
            (Timestamp::UNIX_EPOCH, "0"),
            (Timestamp::from_millis(-20), "-20"),
            (Timestamp::MAX, "9223372036854775807"),
            (Timestamp::MIN, "-9223372036854775808"),
        ] {
            assert_eq!(serde_json::to_string(&at).unwrap(), text);
            assert_eq!(serde_json::from_str::<Timestamp>(text).unwrap(), at);
        }
        assert!(serde_json::from_str::<Timestamp>("9223372036854775808").is_err());
        assert!(serde_json::from_str::<Timestamp>("\"0\"").is_err());
    }

    #[test]
    fn manual_clock_reads_what_it_was_set_to() {
        let clock = ManualClock::default();
        assert_eq!(clock.now(), Timestamp::UNIX_EPOCH);
        clock.set(Timestamp::from_millis(-7));
        assert_eq!(clock.now(), Timestamp::from_millis(-7));
        assert_eq!(clock.now(), Timestamp::from_millis(-7));
        clock.advance(Duration::from_millis(10));
        assert_eq!(clock.now(), Timestamp::from_millis(3));
        clock.set(Timestamp::from_millis(i64::MAX - 1));
        clock.advance(Duration::from_secs(1));
        assert_eq!(clock.now(), Timestamp::MAX);
    }

    #[test]
    fn clocks_are_object_safe_and_shareable() {
        let clocks: [std::sync::Arc<dyn Clock>; 2] = [
            std::sync::Arc::new(ManualClock::new(Timestamp::from_millis(42))),
            std::sync::Arc::new(SystemClock),
        ];
        assert_eq!(clocks[0].now(), Timestamp::from_millis(42));
        assert!(clocks[1].now() > Timestamp::UNIX_EPOCH);
    }
}
