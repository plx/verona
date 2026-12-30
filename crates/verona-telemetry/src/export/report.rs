//! One local warning when trace exports fail (#1333), or when the collector
//! takes an export but rejects some of its spans (#1349).
//!
//! The SDK reports a failed export only through its own log, whose events
//! hold the URL and the response body, so it stays off. [`WatchedClient`] notes
//! how each request failed as a fixed [`ExportFailure`], and
//! [`ReportingExporter`] logs it once the SDK has given up on the export.
//!
//! The events go to the local log from the SDK's own thread. The export sends
//! only the spans that [`super::Writer`] makes, so a report is never exported.

use std::error::Error;
use std::io;
use std::num::NonZeroU64;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use opentelemetry_http::{Bytes, HttpClient, HttpError, Request, Response};
use opentelemetry_sdk::{
    Resource,
    error::OTelSdkResult,
    trace::{SpanData, SpanExporter},
};
use prost::Message;
use verona_log::{
    Loggable, RenderResult, Visible,
    policy::{Public, Rules},
};
use verona_provider::http::{is_refused, proxy::ProxyVariableError};

/// The shortest time between two warnings from one exporter.
const WARNING_INTERVAL: Duration = Duration::from_mins(10);

/// Why spans of an export are lost. It holds no text from the collector, the
/// configuration or an error message. Behind a proxy, the address and the
/// answer can be the proxy's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExportFailure {
    /// Nothing listens at the collector's address.
    Refused,
    /// No connection for another reason, such as an unknown host or a
    /// certificate that is not trusted.
    Connect,
    /// The client did not connect, because it cannot read a proxy variable.
    /// `verona doctor` and a model call name the variable.
    Proxy,
    /// The collector did not answer in time.
    Timeout,
    /// The collector answered with this status, which is not a success.
    Status(u16),
    /// The collector answered with a success, but rejected this many spans.
    Rejected(NonZeroU64),
    /// Any other failure, such as a connection that closed early.
    Other,
}

impl ExportFailure {
    fn from_error(error: &(dyn Error + 'static)) -> Self {
        // The client puts its error inside an I/O error while it reads a body.
        let error = error.downcast_ref::<reqwest::Error>().or_else(|| {
            let read = error.downcast_ref::<io::Error>()?;
            read.get_ref()?.downcast_ref()
        });
        match error {
            Some(error) if ProxyVariableError::find(error).is_some() => Self::Proxy,
            Some(error) if error.is_timeout() => Self::Timeout,
            Some(error) if is_refused(error) => Self::Refused,
            Some(error) if error.is_connect() => Self::Connect,
            Some(_) | None => Self::Other,
        }
    }
}

impl Loggable for ExportFailure {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        // Fixed text, and at most the number of the status (#1333). The log
        // has the rejected spans as a total in their own field.
        match self {
            Self::Refused => out.text("connection refused"),
            Self::Connect => out.text("could not connect"),
            Self::Proxy => out.text("unreadable proxy variable"),
            Self::Timeout => out.text("timed out"),
            Self::Status(status) => out.text(&format!("HTTP status {status}")),
            Self::Rejected(_) => out.text("spans rejected"),
            Self::Other => out.text("request failed"),
        }
    }
}

/// The part of the OTLP `ExportTraceServiceResponse` that counts rejected
/// spans. The answer can also hold an `error_message`, which can quote the
/// spans. It is left out here, so Verona never decodes it. The SDK does, but
/// only for its own log, which stays off.
#[derive(Clone, PartialEq, Eq, prost::Message)]
struct TraceResponse {
    #[prost(message, optional, tag = "1")]
    partial_success: Option<PartialSuccess>,
}

/// The part of the OTLP `ExportTracePartialSuccess` that Verona reads.
#[derive(Clone, PartialEq, Eq, prost::Message)]
struct PartialSuccess {
    #[prost(int64, tag = "1")]
    rejected_spans: i64,
}

/// The spans that a collector rejected, from the body of its success.
fn rejected_spans(body: &[u8]) -> Option<NonZeroU64> {
    // A body that is not an OTLP answer names no rejected spans. The status is
    // a success, so the export stays one, as it does for the SDK.
    let rejected = TraceResponse::decode(body)
        .ok()?
        .partial_success?
        .rejected_spans;
    // Zero means that the collector took every span, and a negative count
    // means nothing.
    NonZeroU64::new(u64::try_from(rejected).ok()?)
}

/// How the latest request of an export failed. The client writes it, and the
/// exporter reads it after the SDK's last retry.
#[derive(Clone, Debug, Default)]
struct Latest(Arc<Mutex<Option<ExportFailure>>>);

impl Latest {
    fn set(&self, failure: Option<ExportFailure>) {
        *lock(&self.0) = failure;
    }

    fn get(&self) -> Option<ExportFailure> {
        *lock(&self.0)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The SDK's HTTP client, with a note of how the latest request failed.
#[derive(Debug)]
pub(super) struct WatchedClient {
    inner: reqwest::blocking::Client,
    latest: Latest,
}

impl WatchedClient {
    pub(super) fn new(inner: reqwest::blocking::Client) -> Self {
        Self {
            inner,
            latest: Latest::default(),
        }
    }
}

#[async_trait::async_trait]
impl HttpClient for WatchedClient {
    async fn send_bytes(&self, request: Request<Bytes>) -> Result<Response<Bytes>, HttpError> {
        let result = self.inner.send_bytes(request).await;
        self.latest.set(match &result {
            Ok(response) if response.status().is_success() => {
                rejected_spans(response.body()).map(ExportFailure::Rejected)
            }
            Ok(response) => Some(ExportFailure::Status(response.status().as_u16())),
            Err(error) => Some(ExportFailure::from_error(error.as_ref())),
        });
        result
    }
}

/// What the log says about an export.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Report {
    /// Traces are not arriving, or not all of them.
    Failing(ExportFailure),
    /// Traces arrive again, after a warning.
    Recovered,
}

/// Decides which exports to report.
#[derive(Debug, Default)]
struct Health {
    /// Failed exports since the exporter was built.
    failed: u64,
    /// Rejected spans since the exporter was built.
    rejected: u64,
    /// When the last warning was logged.
    warned: Option<Instant>,
    /// Whether the latest report was a warning.
    failing: bool,
}

impl Health {
    /// Records an export that ended at `now`, with its `failure` unless every
    /// span arrived, and returns what to log. At most one warning falls in each
    /// [`WARNING_INTERVAL`], even if exports fail and succeed by turns, and
    /// each is followed by at most one recovery.
    fn record(&mut self, failure: Option<ExportFailure>, now: Instant) -> Option<Report> {
        let Some(failure) = failure else {
            return std::mem::take(&mut self.failing).then_some(Report::Recovered);
        };
        match failure {
            ExportFailure::Rejected(spans) => {
                self.rejected = self.rejected.saturating_add(spans.get());
            }
            ExportFailure::Refused
            | ExportFailure::Connect
            | ExportFailure::Proxy
            | ExportFailure::Timeout
            | ExportFailure::Status(_)
            | ExportFailure::Other => self.failed = self.failed.saturating_add(1),
        }
        if self
            .warned
            .is_some_and(|warned| now.duration_since(warned) < WARNING_INTERVAL)
        {
            return None;
        }
        self.warned = Some(now);
        self.failing = true;
        Some(Report::Failing(failure))
    }
}

/// The SDK's exporter, with a report of its failures in the local log.
#[derive(Debug)]
pub(super) struct ReportingExporter<E> {
    inner: E,
    latest: Latest,
    health: Mutex<Health>,
}

impl<E> ReportingExporter<E> {
    /// Wraps the exporter that `build` makes with `client`.
    pub(super) fn build<F>(
        client: WatchedClient,
        build: impl FnOnce(WatchedClient) -> Result<E, F>,
    ) -> Result<Self, F> {
        let latest = client.latest.clone();
        Ok(Self {
            inner: build(client)?,
            latest,
            health: Mutex::default(),
        })
    }

    fn report(&self, failure: Option<ExportFailure>, now: Instant) {
        let (report, failed_exports, rejected_spans) = {
            let mut health = lock(&self.health);
            let report = health.record(failure, now);
            (report, health.failed, health.rejected)
        };
        match report {
            Some(Report::Failing(failure)) => {
                verona_log::warn!(
                    "traces are not reaching the OpenTelemetry collector";
                    failure,
                    failed_exports,
                    rejected_spans
                );
            }
            Some(Report::Recovered) => {
                verona_log::info!(
                    "traces are reaching the OpenTelemetry collector again";
                    failed_exports,
                    rejected_spans
                );
            }
            None => {}
        }
    }
}

impl<E: SpanExporter> SpanExporter for ReportingExporter<E> {
    #[expect(
        clippy::disallowed_methods,
        reason = "the SDK's thread has no tokio runtime, and the tests pass their own instants to `report`"
    )]
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        self.latest.set(None);
        let result = self.inner.export(batch).await;
        let failure = match &result {
            // The collector can reject some spans of an export that it takes.
            Ok(()) => self.latest.get(),
            // An export can fail before it sends a request.
            Err(_) => Some(self.latest.get().unwrap_or(ExportFailure::Other)),
        };
        self.report(failure, Instant::now());
        result
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn shutdown(&self) -> OTelSdkResult {
        self.inner.shutdown()
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}

#[cfg(test)]
mod tests;
