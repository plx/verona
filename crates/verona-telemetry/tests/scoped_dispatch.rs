//! First use of a shared session callsite with a scoped subscriber (#652).
//!
//! This test needs a fresh process. Other tests can register callsites or
//! create a second dispatcher, changing tracing's interest cache.

use tracing::dispatcher::with_default;
use verona_model::id::{IdGen, SequentialIdGen};
use verona_telemetry::{LogConfig, export::Writer};

fn quiet_session() {
    let tools = std::iter::from_fn(|| panic!("unobserved writer read the tool catalog"));
    assert!(Writer::for_session(None, SequentialIdGen::new().next_id(), tools).is_none());
}

#[test]
fn unobserved_first_use_does_not_disable_a_scoped_writer() {
    let subscriber = LogConfig {
        filter: Some("verona_telemetry::span=info".into()),
        ..LogConfig::default()
    }
    .build_with_writer(std::io::sink, None)
    .unwrap();
    with_default(&subscriber, || {
        // The other thread opens a regular session after the subscriber
        // exists but before its owner opens the first traced session.
        std::thread::spawn(quiet_session).join().unwrap();
        let session = SequentialIdGen::new().next_id();
        assert!(Writer::for_session(None, session, ["read"].into_iter()).is_some());
    });
    quiet_session();
}
