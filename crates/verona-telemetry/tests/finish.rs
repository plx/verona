//! The end of the global log (#1538). This test needs a fresh process, because
//! the log never starts again.

use std::io;
use std::time::Duration;

use tracing::dispatcher::with_default;
use verona_log as vl;
use verona_telemetry::init::{FileSink, LogConfig, finish};

#[test]
fn finish_ends_only_the_global_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let config = LogConfig {
        filter: Some("info".into()),
        stderr: None,
        file: Some(FileSink::json(&path)),
        ..LogConfig::default()
    };
    verona_telemetry::init(&config).unwrap();
    // The host's own subscriber.
    let own = dir.path().join("own.jsonl");
    let scoped = LogConfig {
        file: Some(FileSink::json(&own)),
        ..config
    }
    .build_with_writer(io::sink, None)
    .unwrap();

    vl::info!("before");
    finish(Duration::ZERO);
    vl::info!("after");
    with_default(&scoped, || vl::info!("scoped"));
    // A second call has nothing left to do.
    finish(Duration::MAX);

    let messages = |text: &str| -> Vec<String> {
        text.lines()
            .map(|line| {
                let event: serde_json::Value = serde_json::from_str(line).unwrap();
                event["fields"]["message"].as_str().unwrap().to_owned()
            })
            .collect()
    };
    let read = |path| std::fs::read_to_string(path).unwrap();
    assert_eq!(messages(&read(path)), ["before"]);
    assert_eq!(messages(&read(own)), ["scoped"]);
}
