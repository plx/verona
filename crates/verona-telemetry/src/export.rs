//! Project live commits to local tracing and optional OpenTelemetry (#263, #631).
//!
//! Both sinks receive the same selected metadata
//! from successful commits on this writer, never a replay of old inferences.
//! Operations and their originating chat invocations share the enclosing
//! attempt as parent. A tool-owned auxiliary inference nests in its operation.
//! No context guard crosses an await or affects an unrelated session.

mod events;
mod fields;
#[cfg(test)]
mod local_tests;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt,
    str::FromStr,
    time::Duration,
};

use opentelemetry::{
    Context, KeyValue,
    propagation::TextMapPropagator,
    trace::{SpanKind, Status, TraceContextExt, Tracer, TracerProvider},
};
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_sdk::{
    Resource,
    propagation::TraceContextPropagator,
    trace::{SdkTracer, SdkTracerProvider},
};
use url::Url;
use verona_model::{
    id::{AttemptId, InvocationId, ObjectRef, OperationId, ScopeId, SessionId},
    scope::ScopeAttempt,
};

use crate::span::{self, OperationKind, Outcome};
pub use events::Batch;
use events::Change;

/// A configured provider, shared by a host's session writers.
#[derive(Debug, Clone)]
pub struct Exporter(SdkTracerProvider);

/// Parsing or initialization failed. The endpoint and any headers stay private.
#[derive(Debug, thiserror::Error)]
pub enum ExporterError {
    /// [`OtlpEndpoint`] rejected the supplied URL: it is not a URL, is not
    /// HTTP(S), has no host, or includes credentials, a query or a fragment.
    #[error("expected an HTTP(S) traces endpoint without credentials, a query or a fragment")]
    Endpoint,
    /// The SDK could not initialize its exporter.
    #[error("could not initialize the OpenTelemetry HTTP exporter")]
    Exporter,
}

/// A full OTLP/HTTP traces endpoint, such as
/// `http://127.0.0.1:4318/v1/traces`.
///
/// It is an `http` or `https` URL with a host and no user name, password,
/// query or fragment. Parse it with [`str::parse`] or [`TryFrom`]; an
/// invalid value fails with [`ExporterError::Endpoint`], which never repeats it.
/// [`as_str`](Self::as_str) returns the normalized URL.
#[derive(Clone, PartialEq, Eq)]
pub struct OtlpEndpoint(Url);

impl OtlpEndpoint {
    /// The normalized URL, as the exporter sends requests to it.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

// jscpd:ignore-start verona-provider-openai's endpoint() checks the same; HttpEndpoint replaces both, #768
impl FromStr for OtlpEndpoint {
    type Err = ExporterError;

    fn from_str(endpoint: &str) -> Result<Self, ExporterError> {
        let url = Url::parse(endpoint).map_err(|_| ExporterError::Endpoint)?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(ExporterError::Endpoint);
        }
        Ok(Self(url))
    }
}
// jscpd:ignore-end

impl TryFrom<&str> for OtlpEndpoint {
    type Error = ExporterError;

    fn try_from(endpoint: &str) -> Result<Self, ExporterError> {
        endpoint.parse()
    }
}

impl fmt::Debug for OtlpEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("OtlpEndpoint").field(&self.as_str()).finish()
    }
}

impl Exporter {
    /// Use an existing SDK provider, for example with an in-memory collector.
    #[must_use]
    pub fn new(provider: SdkTracerProvider) -> Self {
        Self(provider)
    }

    /// Send batched OTLP/HTTP protobuf requests to the supplied full endpoint.
    /// The SDK's dedicated worker owns network I/O and drains on shutdown.
    ///
    /// # Errors
    /// Returns [`ExporterError::Exporter`] when the SDK cannot initialize its
    /// exporter. The endpoint was already checked when it was parsed.
    pub fn otlp(endpoint: &OtlpEndpoint) -> Result<Self, ExporterError> {
        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_endpoint(endpoint.as_str())
            .with_timeout(Duration::from_secs(2))
            .build()
            .map_err(|_| ExporterError::Exporter)?;
        let provider = SdkTracerProvider::builder()
            .with_resource(
                Resource::builder_empty()
                    .with_service_name("verona")
                    .build(),
            )
            .with_batch_exporter(exporter)
            .build();
        Ok(Self(provider))
    }

    /// Start an export-only writer. [`Writer::for_session`] also observes
    /// the local logging subscriber.
    #[must_use]
    pub fn writer<'a>(&self, id: SessionId, tools: impl Iterator<Item = &'a str>) -> Writer {
        Writer::new(Some(self), id, tools, tracing::Span::none())
    }
}

/// One lifecycle and one set of object reads regardless of enabled sinks.
#[derive(Debug)]
struct Active {
    local: tracing::Span,
    remote: Option<Context>,
}

impl Active {
    fn local_child(&self, create: impl FnOnce() -> tracing::Span) -> tracing::Span {
        span::within(&self.local, create).unwrap_or_else(tracing::Span::none)
    }

    fn finish(&self, outcome: Outcome) {
        span::finished(&self.local, outcome);
        self.end_export(outcome.into());
    }

    fn end_export(&self, outcome: ExportOutcome) {
        if let Some(cx) = &self.remote {
            end(cx, outcome);
        }
    }
}

/// How an exported span ended: as its invocation or operation did, or
/// because the work left this writer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExportOutcome {
    /// It finished normally.
    Ok,
    /// It failed.
    Error,
    /// It was cancelled before it finished.
    Cancelled,
    /// The operation was transferred to another session.
    Transferred,
    /// The writer was dropped while the work was still open.
    Detached,
}

impl ExportOutcome {
    /// The value of the `verona.outcome` attribute.
    const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
            Self::Transferred => "transferred",
            Self::Detached => "detached",
        }
    }

    /// Whether the span ends with an error status, and an `error.type`
    /// attribute that repeats [`Self::as_str`].
    const fn is_error(self) -> bool {
        match self {
            Self::Error => true,
            Self::Ok | Self::Cancelled | Self::Transferred | Self::Detached => false,
        }
    }
}

impl From<Outcome> for ExportOutcome {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Ok => Self::Ok,
            Outcome::Error => Self::Error,
            Outcome::Cancelled => Self::Cancelled,
        }
    }
}

/// Open spans for one live session. Retention is bounded by active work.
#[derive(Debug)]
pub struct Writer {
    id: SessionId,
    tracer: Option<SdkTracer>,
    session: Active,
    tools: BTreeSet<String>,
    attempts: BTreeMap<AttemptId, Active>,
    calls: BTreeMap<InvocationId, Active>,
    operations: BTreeMap<OperationId, Active>,
}

impl Writer {
    /// Observe new commits with the current local tracing subscriber and
    /// optional exporter. Only registered tool names enter either sink.
    /// When both sinks are off, the engine skips projection and object reads.
    #[must_use]
    pub fn for_session<'a>(
        exporter: Option<&Exporter>,
        id: SessionId,
        tools: impl Iterator<Item = &'a str>,
    ) -> Option<Self> {
        let local = span::session_span(id);
        (exporter.is_some() || !local.is_disabled()).then(|| Self::new(exporter, id, tools, local))
    }

    fn new<'a>(
        exporter: Option<&Exporter>,
        id: SessionId,
        tools: impl Iterator<Item = &'a str>,
        local: tracing::Span,
    ) -> Self {
        let tracer = exporter.map(|e| e.0.tracer("verona"));
        let remote = tracer.as_ref().map(|tracer| {
            start(
                tracer,
                &Context::new(),
                "invoke_agent verona".into(),
                SpanKind::Internal,
                [
                    KeyValue::new("gen_ai.operation.name", "invoke_agent"),
                    KeyValue::new("gen_ai.agent.name", "verona"),
                    conversation(id),
                ],
            )
        });
        Self {
            id,
            tracer,
            session: Active { local, remote },
            tools: tools.map(str::to_owned).collect(),
            attempts: BTreeMap::new(),
            calls: BTreeMap::new(),
            operations: BTreeMap::new(),
        }
    }

    fn remote_child(
        &self,
        parent: &Active,
        create: impl FnOnce(&SdkTracer, &Context) -> Context,
    ) -> Option<Context> {
        Some(create(self.tracer.as_ref()?, parent.remote.as_ref()?))
    }

    /// Recreate the enclosing span of an attempt still open on resume, from
    /// the outermost to the innermost. Does not replay its earlier work.
    pub fn resume(&mut self, attempt: &ScopeAttempt) {
        self.open(attempt.id, attempt.scope_id, attempt.parent_attempt_id);
    }

    fn parent(&self, attempt: Option<AttemptId>) -> &Active {
        attempt
            .and_then(|id| self.attempts.get(&id))
            .unwrap_or(&self.session)
    }

    fn open(&mut self, id: AttemptId, scope: ScopeId, parent: Option<AttemptId>) {
        let parent = self.parent(parent);
        let local = parent.local_child(|| span::attempt_span(id, scope));
        let remote = self.remote_child(parent, |tracer, cx| {
            start(
                tracer,
                cx,
                "attempt".into(),
                SpanKind::Internal,
                [
                    KeyValue::new("verona.attempt.id", id.to_string()),
                    KeyValue::new("verona.scope.id", scope.to_string()),
                ],
            )
        });
        self.attempts.insert(id, Active { local, remote });
    }

    fn request(
        &mut self,
        id: OperationId,
        attempt: Option<AttemptId>,
        invocation: Option<InvocationId>,
        name: Option<String>,
    ) {
        let name = name.filter(|n| self.tools.contains(n));
        let kind = if name.is_some() {
            OperationKind::Tool
        } else {
            OperationKind::Other
        };
        let name = name.unwrap_or_else(|| "unknown".into());
        let parent = self.parent(attempt);
        let local = parent.local_child(|| span::operation_span(id, kind, &name));
        let remote = self.remote_child(parent, |tracer, parent| {
            let cx = start(
                tracer,
                parent,
                format!("execute_tool {name}"),
                SpanKind::Internal,
                [
                    conversation(self.id),
                    KeyValue::new("verona.operation.id", id.to_string()),
                    KeyValue::new("gen_ai.operation.name", "execute_tool"),
                    KeyValue::new("gen_ai.tool.name", name),
                    KeyValue::new("gen_ai.agent.name", "verona"),
                ],
            );
            if let Some(id) = invocation {
                cx.span()
                    .set_attribute(KeyValue::new("verona.invocation.id", id.to_string()));
            }
            cx
        });
        self.operations.insert(id, Active { local, remote });
    }

    /// Apply one committed batch. Object reads are best effort. An unavailable
    /// object can omit a counter or label, never fail the committed action.
    pub fn commit(&mut self, batch: Batch, get: impl Fn(ObjectRef) -> Option<Vec<u8>>) {
        for change in batch.0 {
            match change {
                Change::Open(id, scope, parent) => self.open(id, scope, parent),
                Change::Close(id) => {
                    if let Some(cx) = self.attempts.remove(&id).and_then(|active| active.remote) {
                        cx.span().end();
                    }
                }
                Change::Infer {
                    id,
                    config,
                    attempt,
                    operation,
                } => {
                    let (model, provider) = fields::model(&get, config);
                    let parent = operation
                        .and_then(|op| self.operations.get(&op))
                        .unwrap_or_else(|| self.parent(attempt));
                    let local = parent.local_child(|| span::invocation_span(id, &provider, &model));
                    let remote = self.remote_child(parent, |tracer, cx| {
                        start(
                            tracer,
                            cx,
                            format!("chat {model}"),
                            SpanKind::Client,
                            [
                                conversation(self.id),
                                KeyValue::new("verona.invocation.id", id.to_string()),
                                KeyValue::new("gen_ai.operation.name", "chat"),
                                KeyValue::new("gen_ai.provider.name", provider.to_string()),
                                KeyValue::new("gen_ai.request.model", model.to_string()),
                            ],
                        )
                    });
                    self.calls.insert(id, Active { local, remote });
                }
                Change::Received(id, output) => {
                    if let Some(cx) = self.calls.remove(&id) {
                        if let Some(output) = output {
                            fields::counts(&cx, &get, output);
                            cx.finish(Outcome::Ok);
                        } else {
                            cx.finish(Outcome::Error);
                        }
                    }
                }
                Change::Requested {
                    id,
                    request,
                    attempt,
                    invocation,
                } => self.request(id, attempt, invocation, fields::tool(&get, request)),
                Change::Settled(id, outcome) => {
                    if let Some(cx) = self.operations.remove(&id) {
                        cx.finish(outcome);
                    }
                }
                Change::Transfer(id, recipient) => {
                    if recipient != self.id
                        && let Some(cx) = self.operations.remove(&id)
                    {
                        cx.end_export(ExportOutcome::Transferred);
                    }
                }
            }
        }
    }

    /// The W3C trace parent for one live operation. Never carry process
    /// baggage, user-supplied headers, or a different operation's context.
    #[must_use]
    pub fn traceparent(&self, operation: OperationId) -> Option<String> {
        let cx = self.operations.get(&operation)?.remote.as_ref()?;
        let mut carrier = HashMap::new();
        TraceContextPropagator::new().inject_context(cx, &mut carrier);
        carrier.remove("traceparent")
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        for open in self
            .calls
            .values()
            .chain(self.operations.values())
            .chain(self.attempts.values())
        {
            open.end_export(ExportOutcome::Detached);
        }
        if let Some(cx) = &self.session.remote {
            cx.span().end();
        }
    }
}

fn conversation(id: SessionId) -> KeyValue {
    KeyValue::new("gen_ai.conversation.id", id.to_string())
}

fn start<const N: usize>(
    tracer: &SdkTracer,
    parent: &Context,
    name: String,
    kind: SpanKind,
    attrs: [KeyValue; N],
) -> Context {
    let span = tracer
        .span_builder(name)
        .with_kind(kind)
        .with_attributes(attrs)
        .start_with_context(tracer, parent);
    Context::new().with_span(span)
}

fn end(cx: &Context, outcome: ExportOutcome) {
    let span = cx.span();
    let value = outcome.as_str();
    if outcome.is_error() {
        span.set_attribute(KeyValue::new("error.type", value));
        span.set_status(Status::error(value));
    }
    span.set_attribute(KeyValue::new("verona.outcome", value));
    span.end();
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, PoisonError};

    use opentelemetry::Value;
    use opentelemetry_sdk::{
        error::OTelSdkResult,
        trace::{SpanData, SpanProcessor},
    };

    use super::*;

    /// Keeps every span that ends.
    #[derive(Debug, Clone, Default)]
    struct Ended(Arc<Mutex<Vec<SpanData>>>);

    impl SpanProcessor for Ended {
        fn on_start(&self, _span: &mut opentelemetry_sdk::trace::Span, _cx: &Context) {}

        fn on_end(&self, span: SpanData) {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(span);
        }

        fn force_flush(&self) -> OTelSdkResult {
            Ok(())
        }

        fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
            Ok(())
        }
    }

    fn attribute(span: &SpanData, key: &str) -> Option<Value> {
        span.attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .map(|kv| kv.value.clone())
    }

    #[test]
    fn each_export_outcome_keeps_its_attributes_and_status() {
        let cases = [
            (ExportOutcome::Ok, "ok", false),
            (ExportOutcome::Error, "error", true),
            (ExportOutcome::Cancelled, "cancelled", false),
            (ExportOutcome::Transferred, "transferred", false),
            (ExportOutcome::Detached, "detached", false),
        ];
        let ended = Ended::default();
        let provider = SdkTracerProvider::builder()
            .with_span_processor(ended.clone())
            .build();
        let tracer = provider.tracer("test");
        for (outcome, text, error) in cases {
            assert_eq!(outcome.as_str(), text);
            assert_eq!(outcome.is_error(), error);
            let cx = start(
                &tracer,
                &Context::new(),
                text.into(),
                SpanKind::Internal,
                [],
            );
            end(&cx, outcome);
        }

        let spans = ended.0.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(spans.len(), cases.len());
        for (span, (_, text, error)) in spans.iter().zip(cases) {
            assert_eq!(span.name, text);
            assert_eq!(attribute(span, "verona.outcome"), Some(text.into()));
            if error {
                assert_eq!(attribute(span, "error.type"), Some(text.into()));
                assert_eq!(span.status, Status::error(text));
            } else {
                assert_eq!(attribute(span, "error.type"), None);
                assert_eq!(span.status, Status::Unset);
            }
        }
    }

    #[test]
    fn a_span_outcome_exports_as_itself() {
        for (outcome, exported) in [
            (Outcome::Ok, ExportOutcome::Ok),
            (Outcome::Error, ExportOutcome::Error),
            (Outcome::Cancelled, ExportOutcome::Cancelled),
        ] {
            assert_eq!(ExportOutcome::from(outcome), exported);
            assert_eq!(exported.as_str(), outcome.as_str());
        }
    }

    #[test]
    fn otlp_endpoint_accepts_http_and_https_urls_with_a_host() {
        for url in [
            "http://127.0.0.1:4318/v1/traces",
            "https://collector.example/v1/traces",
        ] {
            let parsed: OtlpEndpoint = url.parse().expect(url);
            assert_eq!(parsed.as_str(), url);
            assert_eq!(OtlpEndpoint::try_from(url).expect(url), parsed);
        }
    }

    #[test]
    fn otlp_endpoint_rejects_other_urls_without_repeating_them() {
        for url in [
            "not-a-url",
            "ftp://collector.example/v1/traces",
            "https://user:private@collector.example/v1/traces",
            "https://private@collector.example/v1/traces",
            "https://collector.example/v1/traces?x=1",
            "https://collector.example/v1/traces#frag",
        ] {
            let err = url.parse::<OtlpEndpoint>().expect_err(url);
            assert!(matches!(err, ExporterError::Endpoint), "{url}: {err:?}");
            assert!(matches!(
                OtlpEndpoint::try_from(url),
                Err(ExporterError::Endpoint)
            ));
            assert!(!err.to_string().contains("private"), "{url}: {err}");
        }
    }
}
