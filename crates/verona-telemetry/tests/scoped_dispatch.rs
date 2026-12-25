//! First use of a shared session callsite with a scoped subscriber (#652).
//!
//! This test needs a fresh process. Other tests can register callsites or
//! create a second dispatcher, changing tracing's interest cache.

#![cfg(test)]

use tracing::dispatcher::with_default;
use verona_model::id::{IdGen, SequentialIdGen};
use verona_telemetry::{LogConfig, export::Writer};
use verona_types::secret::REDACTED;

fn quiet_session() {
    let tools = std::iter::from_fn(|| panic!("unobserved writer read the tool catalog"));
    assert!(Writer::for_session(None, SequentialIdGen::new().next_id(), tools).is_none());
}

#[test]
#[expect(clippy::disallowed_methods, reason = "the test joins the thread")]
fn unobserved_first_use_does_not_disable_a_scoped_writer() {
    let early = verona_log::current();
    let subscriber = LogConfig {
        filter: Some("verona_telemetry::span=info".into()),
        ..LogConfig::default()
    }
    .build_with_writer(std::io::sink, None)
    .unwrap();
    with_default(&subscriber, || {
        assert_eq!(
            verona_log::render(verona_log::current(), "private"),
            REDACTED
        );
        // The other thread opens a regular session after the subscriber
        // exists but before its owner opens the first traced session.
        std::thread::spawn(quiet_session).join().unwrap();
        let session = SequentialIdGen::new().next_id();
        assert!(Writer::for_session(None, session, ["read"].into_iter()).is_some());
    });
    quiet_session();
    // Building and entering a scoped dispatch leaves process privacy to
    // the host. Even an early projection cannot consume its one install.
    assert!(std::ptr::eq(early, verona_log::current()));
    verona_log::install_strict().unwrap();
    assert!(!std::ptr::eq(early, verona_log::current()));
}
