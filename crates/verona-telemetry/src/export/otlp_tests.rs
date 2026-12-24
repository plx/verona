//! The trace exporter's HTTP client: no redirects, and a time limit (#1307).
//! What the log says about a failed export (#1333).

use std::{
    env,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::Command,
    thread,
};

use serde_json::{Value, json};
use verona_model::id::{IdGen, SequentialIdGen};
use verona_testkit::redirect::{TARGET_SECRET, refused};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

use super::*;
use crate::init::{FileSink, LogConfig, init};

const KEY: &str = "synthetic-collector-key";

/// Reruns the calling test in a fresh process, because the SDK reads the header
/// from the environment and the log is the process's own. Returns true once that
/// process has passed, and false inside it.
#[expect(
    clippy::disallowed_methods,
    reason = "the test reruns itself with the collector's header in the child's environment"
)]
fn passed_in_a_fresh_process() -> bool {
    const CHILD: &str = "VERONA_TEST_OTLP_CHILD";
    if env::var_os(CHILD).is_some() {
        return false;
    }
    let child = Command::new(env::current_exe().unwrap())
        .args(["--exact", thread::current().name().unwrap()])
        .env_clear()
        .env(CHILD, "1")
        .env("OTEL_EXPORTER_OTLP_HEADERS", format!("x-api-key={KEY}"))
        .output()
        .unwrap();
    assert!(child.status.success(), "{child:?}");
    assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
    true
}

/// The process's log. It holds every level.
struct Log {
    _directory: tempfile::TempDir,
    path: PathBuf,
}

impl Log {
    fn install() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("trace.jsonl");
        init(&LogConfig {
            filter: Some("trace".into()),
            stderr: None,
            file: Some(FileSink::json(&path)),
            ..LogConfig::default()
        })
        .unwrap();
        Self {
            _directory: directory,
            path,
        }
    }

    /// The level and all the fields of each report about an export, after a
    /// check that no line at any level holds a secret.
    fn reports(&self) -> Vec<(String, Value)> {
        let log = std::fs::read_to_string(&self.path).unwrap();
        assert!(log.contains("reqwest"), "{log}");
        for private in [KEY, TARGET_SECRET] {
            assert!(!log.contains(private), "{log}");
        }
        log.lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|event| event["target"] == "verona_telemetry::export::report")
            .map(|event| {
                let level = event["level"].as_str().unwrap().to_owned();
                (level, event["fields"].clone())
            })
            .collect()
    }
}

/// The warning for one failed export.
fn warning(failure: &str) -> (String, Value) {
    let fields = json!({
        "message": "traces are not reaching the OpenTelemetry collector",
        "failure": failure,
        "failed_exports": 1,
    });
    ("WARN".to_owned(), fields)
}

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

#[tokio::test]
async fn a_redirected_export_fails_without_sending_the_key_or_the_spans_on() {
    if passed_in_a_fresh_process() {
        return;
    }
    let log = Log::install();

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

    let mut warnings = Vec::new();
    for (status, error) in refused(export).await {
        let expected = format!("HTTP export failed with status code: {}", status.as_u16());
        assert!(error.to_string().contains(&expected), "{error}");
        assert!(!error.to_string().contains(KEY), "{error}");
        warnings.push(warning(&format!("HTTP status {}", status.as_u16())));
    }
    assert_eq!(log.reports(), warnings);
}

/// Starts a server that reads the start of each request and then lets `answer`
/// have the connection. Returns its address.
#[expect(
    clippy::disallowed_methods,
    reason = "the server thread accepts connections until the test process ends"
)]
fn raw_server(mut answer: impl FnMut(TcpStream) + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        for connection in listener.incoming() {
            let mut connection = connection.unwrap();
            let _read = connection.read(&mut [0; 1024]).unwrap();
            answer(connection);
        }
    });
    format!("http://{address}")
}

#[tokio::test]
async fn a_failed_export_gives_one_warning_with_the_kind_of_failure_and_no_secret() {
    if passed_in_a_fresh_process() {
        return;
    }
    let log = Log::install();

    // An export that the SDK's own retry saves is not reported.
    let busy = MockServer::start().await;
    for (status, times) in [(503, 1), (200, 2)] {
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status))
            .up_to_n_times(times)
            .expect(1)
            .mount(&busy)
            .await;
    }
    export(busy.uri()).await.unwrap();

    let down = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    // The answer quotes the key back, as a proxy's error page can.
    let refusing = MockServer::start().await;
    Mock::given(header("x-api-key", KEY))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("www-authenticate", format!("Bearer realm=\"{KEY}\""))
                .set_body_string(format!("the key {KEY} is not valid")),
        )
        .expect(1)
        .mount(&refusing)
        .await;
    let not_tls = refusing.uri().replace("http://", "https://");
    let silent = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&silent)
        .await;
    let mut open = Vec::new();
    let stalled = raw_server(move |mut connection| {
        connection
            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\nhalf")
            .unwrap();
        open.push(connection);
    });
    let closing = raw_server(drop);

    let mut warnings = Vec::new();
    for (collector, failure) in [
        (down, "connection refused"),
        (refusing.uri(), "HTTP status 401"),
        (not_tls, "could not connect"),
        (silent.uri(), "timed out"),
        (stalled, "timed out"),
        (closing, "request failed"),
    ] {
        assert!(export(collector).await.is_err(), "{failure}");
        warnings.push(warning(failure));
    }
    assert_eq!(log.reports(), warnings);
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
