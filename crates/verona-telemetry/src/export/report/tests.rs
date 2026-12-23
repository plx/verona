//! How often a failed export is reported, and what the wrapper forwards.

use std::future::ready;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Waker};

use opentelemetry_sdk::error::OTelSdkError;
use serde_json::Value;

use super::*;
use crate::init::{LogConfig, LogFormat, tests::capture};

/// An exporter that fails while `down` is set, without a request, and that
/// notes the calls which the wrapper must pass on.
#[derive(Debug, Default)]
struct Fake {
    down: AtomicBool,
    calls: Mutex<Vec<&'static str>>,
}

impl Fake {
    fn note(&self, call: &'static str) {
        lock(&self.calls).push(call);
    }
}

impl SpanExporter for Fake {
    fn export(&self, _: Vec<SpanData>) -> impl Future<Output = OTelSdkResult> + Send {
        ready(if self.down.load(Ordering::Relaxed) {
            // The SDK's text can name private data, so the log leaves it out.
            Err(OTelSdkError::InternalFailure("private-detail".to_owned()))
        } else {
            Ok(())
        })
    }

    fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
        self.note("shutdown_with_timeout");
        Ok(())
    }

    fn shutdown(&self) -> OTelSdkResult {
        self.note("shutdown");
        Ok(())
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.note("force_flush");
        Ok(())
    }

    fn set_resource(&mut self, _: &Resource) {
        self.note("set_resource");
    }
}

fn reporting() -> ReportingExporter<Fake> {
    ReportingExporter {
        inner: Fake::default(),
        latest: Latest::default(),
        health: Mutex::default(),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the test only adds to one starting instant"
)]
fn start() -> Instant {
    Instant::now()
}

#[test]
fn warnings_are_ten_minutes_apart_and_each_has_one_recovery() {
    let mut health = Health::default();
    let start = start();
    let mut at =
        |seconds, succeeded| health.record(succeeded, start + Duration::from_secs(seconds));

    assert_eq!(at(0, true), None);
    assert_eq!(at(5, false), Some(Report::Failing));
    assert_eq!(at(10, false), None);
    assert_eq!(at(15, true), Some(Report::Recovered));
    assert_eq!(at(20, true), None);
    // An outage that comes and goes stays quiet until the interval has passed.
    assert_eq!(at(25, false), None);
    assert_eq!(at(30, true), None);
    assert_eq!(at(604, false), None);
    assert_eq!(at(605, false), Some(Report::Failing));
    assert_eq!(at(1204, false), None);
    assert_eq!(at(1205, false), Some(Report::Failing));
    assert_eq!(at(1210, true), Some(Report::Recovered));
    assert_eq!(health.failed, 7);
}

#[test]
fn the_log_counts_failed_exports_and_leaves_out_the_error_text() {
    let config = LogConfig {
        filter: Some("trace".into()),
        stderr: Some(LogFormat::Json),
        ..LogConfig::default()
    };
    let exporter = reporting();
    let log = capture(&config, None, || {
        for down in [true, true, false] {
            exporter.inner.down.store(down, Ordering::Relaxed);
            let export = pin!(exporter.export(Vec::new()));
            let Poll::Ready(result) = export.poll(&mut Context::from_waker(Waker::noop())) else {
                panic!("the fake exporter does not wait");
            };
            // The caller still gets the SDK's own result.
            assert_eq!(result.is_err(), down);
        }
    });
    let events: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let [failing, recovered] = events.as_slice() else {
        panic!("{log}");
    };
    assert_eq!(failing["level"], "WARN");
    assert_eq!(failing["fields"]["failure"], "request failed");
    assert_eq!(failing["fields"]["failed_exports"], 1);
    assert_eq!(recovered["level"], "INFO");
    assert_eq!(recovered["fields"]["failed_exports"], 2);
    assert!(!log.contains("private-detail"), "{log}");
}

#[test]
fn the_sdk_reaches_the_wrapped_exporter() {
    let mut exporter = reporting();
    exporter.set_resource(&Resource::builder_empty().build());
    exporter.force_flush().unwrap();
    exporter.shutdown().unwrap();
    exporter.shutdown_with_timeout(Duration::ZERO).unwrap();
    assert_eq!(
        *lock(&exporter.inner.calls),
        [
            "set_resource",
            "force_flush",
            "shutdown",
            "shutdown_with_timeout"
        ]
    );
}
