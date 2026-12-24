//! Register the first root only on a worker that can observe it (#1063, #652).
//! A fresh test process leaves tracing's global interest cache cold.
#![cfg(test)]

use std::thread;

use tracing::{Dispatch, dispatcher::with_default};
use verona_log::{self as vl, Span};

fn root() -> Span {
    if !Span::has_subscriber() {
        return Span::none();
    }
    vl::span!(target: "verona_telemetry::span", parent: None, INFO, "session")
}

#[test]
#[expect(clippy::disallowed_methods, reason = "the test joins the thread")]
fn an_unobserved_worker_does_not_disable_the_only_scoped_subscriber() {
    let only = Dispatch::new(tracing_subscriber::registry());
    with_default(&only, || {
        assert!(Span::has_subscriber());
        let quiet = thread::spawn(root).join().unwrap();
        assert!(quiet.is_disabled());
        assert!(!quiet.in_scope(Span::has_subscriber));
        let span = root();
        assert!(!span.is_disabled());
        span.in_scope(|| assert!(!Span::current().is_disabled()));
    });
    assert!(root().is_disabled());
}
