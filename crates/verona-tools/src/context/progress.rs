//! Scope progress to one call and bound its execution time (#226).

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use super::{Progress, ProgressSink, ToolContext};

/// Host deadlines for one qualified tool. The global scheduler limit
/// and any shorter timeout enforced by the tool still apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolTimeouts {
    /// Execution time when the tool call supplies no duration.
    pub default: Duration,
    /// Maximum execution time, even when a call requests longer.
    pub maximum: Duration,
}

impl ToolTimeouts {
    /// Resolve the execution deadline, excluding time spent awaiting approval.
    /// A zero limit leaves no time to dispatch the call.
    #[must_use]
    pub fn resolve(self, requested: Option<Duration>, host: Duration) -> Duration {
        requested
            .unwrap_or(self.default)
            .min(self.maximum)
            .min(host)
    }
}

// A tool may keep a clone of its context in another task. Close the sink on
// return *or* when the registry future is dropped, without cancelling a
// token shared with its caller. A report and closure take the same lock.
struct Window {
    sink: Arc<dyn ProgressSink>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    last: Option<f64>,
    closed: bool,
}

impl ProgressSink for Window {
    fn report(&self, progress: Progress) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let value = progress.progress;
        if state.closed
            || !value.is_finite()
            || value < 0.0
            || state.last.is_some_and(|last| value <= last)
            || progress
                .total
                .is_some_and(|total| !total.is_finite() || total < value)
        {
            return;
        }
        state.last = Some(value);
        self.sink.report(progress);
    }
}

struct Close(Arc<Window>);

impl Drop for Close {
    fn drop(&mut self) {
        self.0
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed = true;
    }
}

impl ToolContext {
    pub(crate) fn for_call(&self) -> (Self, impl Drop) {
        let window = Arc::new(Window {
            sink: Arc::clone(&self.progress),
            state: Mutex::default(),
        });
        (
            self.clone().with_progress(Arc::<Window>::clone(&window)),
            Close(window),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::test_operation_id;
    use proptest::prelude::*;

    #[derive(Default)]
    struct Seen(Mutex<Vec<f64>>);

    impl ProgressSink for Seen {
        fn report(&self, progress: Progress) {
            self.0.lock().unwrap().push(progress.progress);
        }
    }

    proptest! {
        #[test]
        fn only_increasing_finite_amounts_reach_the_listener(
            sequence in proptest::collection::vec(-25i32..80, 0..128)
        ) {
            let seen = Arc::new(Seen::default());
            let ctx =
                ToolContext::new(test_operation_id(1)).with_progress(Arc::<Seen>::clone(&seen));
            let (call, active) = ctx.for_call();
            let mut expected = Vec::new();
            for value in sequence {
                let amount = f64::from(value);
                call.report_progress(Progress::new(amount).with_total(50.0));
                if (0..=50).contains(&value) && expected.iter().all(|&prev| amount > prev) {
                    expected.push(amount);
                }
            }
            call.report_progress(Progress::new(f64::INFINITY));
            call.report_progress(Progress::new(f64::NAN));
            call.report_progress(Progress::new(51.0).with_total(f64::NAN));
            drop(active);
            call.report_progress(Progress::new(52.0));
            prop_assert_eq!(&*seen.0.lock().unwrap(), &expected);
        }

        #[test]
        fn timeouts_cannot_exceed_either_ceiling(
            default_ms: u64, maximum_ms: u64, host_ms: u64, requested_ms: Option<u64>
        ) {
            let limits = ToolTimeouts {
                default: Duration::from_millis(default_ms),
                maximum: Duration::from_millis(maximum_ms),
            };
            let resolved = limits.resolve(requested_ms.map(Duration::from_millis), Duration::from_millis(host_ms));
            let expected = requested_ms.unwrap_or(default_ms).min(maximum_ms).min(host_ms);
            prop_assert_eq!(resolved, Duration::from_millis(expected));
        }
    }
}
