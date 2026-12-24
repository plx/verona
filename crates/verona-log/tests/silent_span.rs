//! Discard what a dependency logs, and only that (#1312).
//! A fresh test process leaves tracing's global interest cache cold.
#![cfg(test)]

#[path = "support/observer.rs"]
mod observer;

use std::{future::pending, pin::pin, task::Poll};

use observer::{Capture, Datum::U64};
use tracing::{Dispatch, dispatcher::with_default};
use tracing_subscriber::layer::SubscriberExt;
use verona_log::{self as vl, Span};

/// One callsite of each kind, as in a dependency.
fn work(step: u64) {
    vl::span!(ERROR, "work"; step).in_scope(|| vl::error!("reached"; step));
}

struct LogsOnDrop;

impl Drop for LogsOnDrop {
    fn drop(&mut self) {
        work(3);
    }
}

#[test]
fn silent_work_logs_nothing_and_leaves_its_callsites_on() {
    let capture = Capture::default();
    // tracing asks only the current dispatcher while there is one, so the
    // first use below would decide for the whole process.
    let only = Dispatch::new(tracing_subscriber::registry().with(capture.clone()));
    with_default(&only, || {
        assert_eq!(Span::silent().in_scope(|| (work(1), 7).1), 7);
        assert!(!Span::silent().in_scope(Span::has_subscriber));
        assert!(Span::has_subscriber());

        let future = Span::silent().instrument(async {
            let _guard = LogsOnDrop;
            work(2);
            pending::<()>().await;
        });
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        {
            let mut future = pin!(future);
            assert_eq!(future.as_mut().poll(&mut cx), Poll::Pending);
            // Between polls and after a cancellation the log is back.
            work(4);
        }
        work(5);
    });
    let [between, after] = capture.take();
    assert_eq!(between.fields["step"], U64(4));
    assert_eq!(after.fields["step"], U64(5));
}
