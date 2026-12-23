//! The trace exporter's HTTP client: no redirects, and a time limit (#1307).

use std::{env, process::Command, thread};

use verona_model::id::{IdGen, SequentialIdGen};
use verona_testkit::redirect::{TARGET_SECRET, refused};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

use super::*;
use crate::init::{FileSink, LogConfig, init};

const KEY: &str = "synthetic-collector-key";

/// Exports one session span to the collector at `base` and returns the SDK's
/// result. The exporter is built on the test's async runtime, as a host does.
async fn export(base: String) -> Result<(), impl std::error::Error> {
    let endpoint = format!("{base}/v1/traces").parse().unwrap();
    let exporter = Exporter::otlp(&endpoint).unwrap();
    drop(exporter.writer(SequentialIdGen::new().next_id(), std::iter::empty()));
    tokio::task::spawn_blocking(move || exporter.0.force_flush())
        .await
        .unwrap()
}

/// Runs in a fresh process, because the SDK reads the header from the
/// environment and the log is the process's own.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test reruns itself with the collector's header in the child's environment"
)]
async fn a_redirected_export_fails_without_sending_the_key_or_the_spans_on() {
    const CHILD: &str = "VERONA_TEST_OTLP_REDIRECT";
    if env::var_os(CHILD).is_none() {
        let child = Command::new(env::current_exe().unwrap())
            .args(["--exact", thread::current().name().unwrap()])
            .env_clear()
            .env(CHILD, "1")
            .env("OTEL_EXPORTER_OTLP_HEADERS", format!("x-api-key={KEY}"))
            .output()
            .unwrap();
        assert!(child.status.success(), "{child:?}");
        assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join("trace.jsonl");
    init(&LogConfig {
        filter: Some("trace".into()),
        stderr: None,
        file: Some(FileSink::json(&log)),
        ..LogConfig::default()
    })
    .unwrap();

    // The collector itself gets the key.
    let collector = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/traces"))
        .and(header("x-api-key", KEY))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&collector)
        .await;
    export(collector.uri()).await.unwrap();

    for (status, error) in refused(export).await {
        let expected = format!("HTTP export failed with status code: {}", status.as_u16());
        assert!(error.to_string().contains(&expected), "{error}");
        assert!(!error.to_string().contains(KEY), "{error}");
    }

    let log = std::fs::read_to_string(log).unwrap();
    assert!(log.contains("reqwest"), "{log}");
    for private in [KEY, TARGET_SECRET] {
        assert!(!log.contains(private), "{log}");
    }
}

#[tokio::test]
async fn an_export_gives_up_on_a_collector_that_does_not_answer() {
    let collector = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&collector)
        .await;
    // Without the client's limit, the flush itself times out first.
    let error = export(collector.uri()).await.unwrap_err();
    let expected = "HTTP export failed: network error";
    assert!(error.to_string().contains(expected), "{error}");
}
