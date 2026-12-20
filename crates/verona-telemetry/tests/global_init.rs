//! Installing the global subscriber. Kept in its own test binary because a
//! process can install only one.

use verona_telemetry::init::{FileSink, InitError, LogConfig};
use verona_types::secret::REDACTED;

#[test]
fn init_installs_once() {
    let early = verona_log::current();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.jsonl");
    let config = LogConfig {
        filter: Some("info".into()),
        stderr: None,
        file: Some(FileSink::json(&path)),
        ..LogConfig::default()
    };
    verona_telemetry::init(&config).expect("first install succeeds");
    assert!(tracing::dispatcher::has_been_set());
    assert!(log::log_enabled!(log::Level::Info));
    let err = verona_telemetry::init(&config).expect_err("second install fails");
    assert!(matches!(err, InitError::AlreadyInitialized(_)), "{err}");
    // An embedded subscriber never claims process privacy, even on retry.
    assert!(std::ptr::eq(early, verona_log::current()));
    verona_log::log!(INFO, "before {sample}", sample = "synthetic-private");
    verona_log::install_strict().unwrap();
    verona_log::info!("after"; sample = "synthetic-private");
    let text = std::fs::read_to_string(path).unwrap();
    assert!(!text.contains("synthetic-private"));
    let events: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["fields"]["message"], format!("before {REDACTED}"));
    assert_eq!(events[1]["fields"]["sample"], REDACTED);
}
