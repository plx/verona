//! Installing the global subscriber. Kept in its own test binary because a
//! process can install only one.

use verona_telemetry::init::{InitError, LogConfig};

#[test]
fn init_installs_once() {
    let config = LogConfig {
        stderr: None,
        ..LogConfig::default()
    };
    verona_telemetry::init(&config).expect("first install succeeds");
    assert!(tracing::dispatcher::has_been_set());
    let err = verona_telemetry::init(&config).expect_err("second install fails");
    assert!(matches!(err, InitError::AlreadyInitialized(_)), "{err}");
}
