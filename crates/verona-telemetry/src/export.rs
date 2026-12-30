//! Project live commits to local tracing and optional OpenTelemetry (#263, #631, #1072, #1073).
//!
//! Both sinks project successful commits on this writer. Both use
//! the reviewed vocabulary. Neither sink replays old inferences.
//! Operations and their originating chat invocations share the enclosing
//! attempt as parent. A tool-owned auxiliary inference nests in its operation.
//! No context guard crosses an await or affects an unrelated session.

mod events;
mod fields;
#[cfg(test)]
mod local_tests;
#[cfg(test)]
mod otlp_tests;
mod report;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    time::Duration,
};

use opentelemetry::{
    Context,
    propagation::TextMapPropagator,
    trace::{TraceContextExt, TracerProvider},
};
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::{
    Resource,
    propagation::TraceContextPropagator,
    trace::{SdkTracer, SdkTracerProvider},
};
use verona_log::{Late, Span};
use verona_model::{
    id::{AttemptId, InvocationId, ObjectRef, OperationId, ScopeId, SessionId},
    scope::ScopeAttempt,
};
use verona_provider::http::{BlockingHttpClient, HttpConfig};
use verona_types::{HttpEndpoint, endpoint::Otlp};

use crate::span::{self, InvocationFields, OperationKind, OperationName, Outcome};
pub use events::Batch;
use events::Change;
use report::{ReportingExporter, WatchedClient};

/// A configured provider, shared by a host's session writers.
#[derive(Debug, Clone)]
pub struct Exporter(SdkTracerProvider);

/// Exporter initialization failed. The endpoint and any headers stay private.
#[derive(Debug, thiserror::Error)]
pub enum ExporterError {
    /// The SDK could not initialize its exporter.
    #[error("could not initialize the OpenTelemetry HTTP exporter")]
    Exporter,
}

/// A full OTLP/HTTP traces endpoint, such as
/// `http://127.0.0.1:4318/v1/traces`.
///
/// It is an `http` or `https` URL with a host and no user name, password,
/// query or fragment. Parse it with [`str::parse`] or [`TryFrom`]; an
/// invalid value fails with [`verona_types::InvalidEndpoint`], which never repeats it.
pub type OtlpEndpoint = HttpEndpoint<Otlp>;

/// The longest wait for the collector's answer, and then for each read of its
/// body. The SDK also stops retrying an export once this time has passed.
const TIMEOUT: Duration = Duration::from_secs(2);

/// Verona's blocking client policy for the SDK's worker thread. Redirects are
/// off, so the spans and the headers from the environment, which often hold
/// the collector's key, reach only the checked endpoint (#1307).
fn http_client() -> Result<reqwest::blocking::Client, ExporterError> {
    // A host can build its exporter on an async runtime, where a debug build
    // of reqwest panics when it makes a blocking client.
    #[expect(
        clippy::map_err_ignore,
        reason = "a cause can hold a proxy's URL from the environment, and ExporterError shows nothing from there"
    )]
    std::thread::Builder::new()
        .spawn(|| {
            BlockingHttpClient::new(
                HttpConfig::default(),
                reqwest::redirect::Policy::none(),
                TIMEOUT,
            )
            .map(|client| client.reqwest().clone())
        })
        .map_err(|_| ExporterError::Exporter)?
        .join()
        .map_err(|_| ExporterError::Exporter)?
        .map_err(|_| ExporterError::Exporter)
}

impl Exporter {
    /// Use an existing SDK provider, for example with an in-memory collector.
    /// Its owner reports its failed exports and rejected spans. Verona logs
    /// only those of [`Self::otlp`].
    #[must_use]
    pub fn new(provider: SdkTracerProvider) -> Self {
        Self(provider)
    }

    /// Send batched OTLP/HTTP protobuf requests to the supplied full endpoint.
    /// The SDK's dedicated worker owns network I/O and drains on shutdown.
    /// The exporter follows no redirect: a 3xx answer is a failed export,
    /// which is not retried. A failed export, or one of which the collector
    /// rejects some spans, is logged as a warning, at most once in ten
    /// minutes, and never reaches the caller. Spans that the SDK drops because
    /// its queue is full are not reported.
    ///
    /// # Errors
    /// Returns [`ExporterError::Exporter`] when the SDK cannot initialize its
    /// exporter. The endpoint was already checked when it was parsed.
    pub fn otlp(endpoint: &OtlpEndpoint) -> Result<Self, ExporterError> {
        let client = WatchedClient::new(http_client()?);
        #[expect(
            clippy::map_err_ignore,
            reason = "a cause can hold the endpoint or a header from the environment, and ExporterError shows neither"
        )]
        let exporter = ReportingExporter::build(client, |client| {
            opentelemetry_otlp::SpanExporter::builder()
                .with_http()
                .with_endpoint(endpoint.as_str())
                .with_timeout(TIMEOUT)
                .with_http_client(client)
                .build()
        })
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
        Writer::new(Some(self), id, tools, None)
    }
}

/// One lifecycle and one set of object reads regardless of enabled sinks.
#[derive(Debug)]
struct Active {
    local: Option<Span>,
    remote: Option<Context>,
}

impl Active {
    fn local_child<T>(&self, create: impl FnOnce() -> T) -> Option<T> {
        // A filtered parent cannot authorize a child on the current worker.
        self.local
            .as_ref()
            .filter(|s| !s.is_disabled())
            .map(|s| s.in_scope(create))
    }

    fn finish(&self, field: Option<&Late<Outcome>>, outcome: Outcome) {
        if let (Some(local), Some(field)) = (&self.local, field) {
            span::finished(local, field, outcome);
        }
        self.end_export(outcome.into());
    }

    fn end_export(&self, outcome: ExportOutcome) {
        if let Some(cx) = &self.remote {
            remote::end(cx, outcome);
        }
    }
}

/// An invocation or operation keeps its own local setters until settlement.
/// The active interval may still have a remote sink when local logging is off.
#[derive(Debug)]
struct Pending<F> {
    active: Active,
    fields: Option<F>,
}

impl<F> Pending<F> {
    fn new(local: Option<(Span, F)>, remote: Option<Context>) -> Self {
        let (local, fields) = local.unzip();
        Self {
            active: Active { local, remote },
            fields,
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
    calls: BTreeMap<InvocationId, Pending<InvocationFields>>,
    operations: BTreeMap<OperationId, Pending<Late<Outcome>>>,
}

impl Writer {
    /// Observe new commits with the current local tracing subscriber and
    /// optional exporter. Only approved, registered tool names enter either sink.
    /// When both sinks are off, the engine skips projection and object reads.
    #[must_use]
    pub fn for_session<'a>(
        exporter: Option<&Exporter>,
        id: SessionId,
        tools: impl Iterator<Item = &'a str>,
    ) -> Option<Self> {
        let local = span::session_span(id);
        let local = (!local.is_disabled()).then_some(local);
        (exporter.is_some() || local.is_some()).then(|| Self::new(exporter, id, tools, local))
    }

    fn new<'a>(
        exporter: Option<&Exporter>,
        id: SessionId,
        tools: impl Iterator<Item = &'a str>,
        local: Option<Span>,
    ) -> Self {
        let tracer = exporter.map(|e| e.0.tracer("verona"));
        let remote = tracer.as_ref().map(|tracer| remote::session(tracer, id));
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
        let remote = self.remote_child(parent, |tracer, cx| remote::attempt(tracer, cx, id, scope));
        self.attempts.insert(id, Active { local, remote });
    }

    fn request(
        &mut self,
        id: OperationId,
        attempt: Option<AttemptId>,
        invocation: Option<InvocationId>,
        label: Option<OperationName>,
    ) {
        let (kind, label) = match label {
            Some(label) => (OperationKind::Tool, label),
            None => (OperationKind::Other, OperationName::UNKNOWN),
        };
        let parent = self.parent(attempt);
        let local = parent.local_child(|| span::operation_span(id, kind, label));
        let remote = self.remote_child(parent, |tracer, cx| {
            remote::operation(tracer, cx, self.id, id, invocation, label)
        });
        self.operations.insert(id, Pending::new(local, remote));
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
                    let labels = fields::model(&get, config);
                    let parent = operation
                        .and_then(|op| self.operations.get(&op))
                        .map_or_else(|| self.parent(attempt), |op| &op.active);
                    let local = parent.local_child(|| span::invocation_with_labels(id, labels));
                    let remote = self.remote_child(parent, |tracer, cx| {
                        remote::invocation(tracer, cx, self.id, id, labels)
                    });
                    self.calls.insert(id, Pending::new(local, remote));
                }
                Change::Received(id, output) => {
                    if let Some(cx) = self.calls.remove(&id) {
                        let outcome = if let Some(output) = output {
                            fields::counts(&cx, &get, output);
                            Outcome::Ok
                        } else {
                            Outcome::Error
                        };
                        cx.active
                            .finish(cx.fields.as_ref().map(|f| &f.outcome), outcome);
                    }
                }
                Change::Requested {
                    id,
                    request,
                    attempt,
                    invocation,
                } => self.request(
                    id,
                    attempt,
                    invocation,
                    fields::tool(&get, request, &self.tools),
                ),
                Change::Settled(id, outcome) => {
                    if let Some(cx) = self.operations.remove(&id) {
                        cx.active.finish(cx.fields.as_ref(), outcome);
                    }
                }
                Change::Transfer(id, recipient) => {
                    if recipient != self.id
                        && let Some(cx) = self.operations.remove(&id)
                    {
                        cx.active.end_export(ExportOutcome::Transferred);
                    }
                }
            }
        }
    }

    /// The W3C trace parent for one live operation. Never carry process
    /// baggage, user-supplied headers, or a different operation's context.
    #[must_use]
    pub fn traceparent(&self, operation: OperationId) -> Option<String> {
        let cx = self.operations.get(&operation)?.active.remote.as_ref()?;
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
            .map(|call| &call.active)
            .chain(self.operations.values().map(|op| &op.active))
            .chain(self.attempts.values())
        {
            open.end_export(ExportOutcome::Detached);
        }
        if let Some(cx) = &self.session.remote {
            cx.span().end();
        }
    }
}

/// The SDK sees only these fixed shapes, even in a process with private
/// logging enabled. Keep the raw constructor private to this adapter (#1073).
mod remote {
    use opentelemetry::{
        Context, KeyValue,
        trace::{SpanKind, Status, TraceContextExt, Tracer},
    };
    use opentelemetry_sdk::trace::SdkTracer;
    use verona_log::{ModelLabels, render};
    use verona_model::id::{AttemptId, InvocationId, OperationId, ScopeId, SessionId};
    use verona_types::BilledTokens;

    use super::{ExportOutcome, OperationName};

    // Never consult the local observer's disclosure policy or correlation key.
    const STRICT: verona_log::Context = verona_log::Context::strict();

    fn conversation(id: SessionId) -> KeyValue {
        KeyValue::new("gen_ai.conversation.id", render(&STRICT, &id))
    }

    pub(super) fn session(tracer: &SdkTracer, id: SessionId) -> Context {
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
    }

    pub(super) fn attempt(
        tracer: &SdkTracer,
        parent: &Context,
        id: AttemptId,
        scope: ScopeId,
    ) -> Context {
        start(
            tracer,
            parent,
            "attempt".into(),
            SpanKind::Internal,
            [
                KeyValue::new("verona.attempt.id", render(&STRICT, &id)),
                KeyValue::new("verona.scope.id", render(&STRICT, &scope)),
            ],
        )
    }

    pub(super) fn operation(
        tracer: &SdkTracer,
        parent: &Context,
        session: SessionId,
        id: OperationId,
        invocation: Option<InvocationId>,
        label: OperationName,
    ) -> Context {
        let name = render(&STRICT, &label);
        let cx = start(
            tracer,
            parent,
            format!("execute_tool {name}"),
            SpanKind::Internal,
            [
                conversation(session),
                KeyValue::new("verona.operation.id", render(&STRICT, &id)),
                KeyValue::new("gen_ai.operation.name", "execute_tool"),
                KeyValue::new("gen_ai.tool.name", name),
                KeyValue::new("gen_ai.agent.name", "verona"),
            ],
        );
        if let Some(id) = invocation {
            cx.span()
                .set_attribute(KeyValue::new("verona.invocation.id", render(&STRICT, &id)));
        }
        cx
    }

    pub(super) fn invocation(
        tracer: &SdkTracer,
        parent: &Context,
        session: SessionId,
        id: InvocationId,
        labels: ModelLabels,
    ) -> Context {
        let model = render(&STRICT, &labels.model());
        start(
            tracer,
            parent,
            format!("chat {model}"),
            SpanKind::Client,
            [
                conversation(session),
                KeyValue::new("verona.invocation.id", render(&STRICT, &id)),
                KeyValue::new("gen_ai.operation.name", "chat"),
                KeyValue::new("gen_ai.provider.name", render(&STRICT, &labels.provider())),
                KeyValue::new("gen_ai.request.model", model),
            ],
        )
    }

    pub(super) fn counts(
        cx: &Context,
        input: Option<BilledTokens>,
        output: Option<BilledTokens>,
        cache_read: Option<BilledTokens>,
        cache_write: Option<BilledTokens>,
    ) {
        // An unreported or unrepresentable count has no signed OTLP value.
        let signed = |value: Option<BilledTokens>| value.and_then(|n| i64::try_from(n.get()).ok());
        cx.span().set_attributes(
            [
                signed(input).map(|n| KeyValue::new("gen_ai.usage.input_tokens", n)),
                signed(output).map(|n| KeyValue::new("gen_ai.usage.output_tokens", n)),
                signed(cache_read)
                    .map(|n| KeyValue::new("gen_ai.usage.cache_read.input_tokens", n)),
                signed(cache_write)
                    .map(|n| KeyValue::new("gen_ai.usage.cache_write.input_tokens", n)),
            ]
            .into_iter()
            .flatten(),
        );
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

    pub(super) fn end(cx: &Context, outcome: ExportOutcome) {
        let span = cx.span();
        let value = outcome.as_str();
        if outcome.is_error() {
            span.set_attribute(KeyValue::new("error.type", value));
            span.set_status(Status::error(value));
        }
        span.set_attribute(KeyValue::new("verona.outcome", value));
        span.end();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Arc, Mutex, PoisonError};
    use verona_model::id::{IdGen, SequentialIdGen};

    use opentelemetry::{
        Value,
        trace::{SpanKind, Status},
    };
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

    impl Ended {
        fn exporter(&self) -> Exporter {
            Exporter::new(
                SdkTracerProvider::builder()
                    .with_span_processor(self.clone())
                    .build(),
            )
        }

        fn take(&self) -> Vec<SpanData> {
            std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
        }
    }

    fn attributes(span: &SpanData, expected: &[(&str, Value)]) {
        assert_eq!(span.attributes.len(), expected.len(), "{span:?}");
        for (key, value) in expected {
            assert_eq!(attribute(span, key).as_ref(), Some(value), "{key}");
        }
        assert_eq!(span.dropped_attributes_count, 0);
        assert!(span.events.is_empty() && span.links.is_empty());
        assert_eq!(span.status, Status::Unset);
        assert_eq!(span.span_context.trace_state().header(), "");
    }

    // Also run under actual process disclosure in init::cli::tests. The SDK
    // processor sees the finished spans without a local writer or scrubber.
    #[test]
    pub(crate) fn only_reviewed_metadata_reaches_the_exporter() {
        for (provider, model, tool, expected) in [
            (
                "anthropic",
                "claude-opus-5-5",
                "read",
                ["anthropic", "claude-opus-5-5", "read"],
            ),
            (
                "anthropic",
                "private-model\n",
                "private-tool",
                ["anthropic", "unknown", "unknown"],
            ),
            (
                "private-provider",
                "claude-opus-5-5",
                "shell",
                ["unknown", "unknown", "unknown"],
            ),
            (
                "openai",
                "claude-opus-5-5",
                "read",
                ["openai", "unknown", "read"],
            ),
        ] {
            check_export(provider, model, tool, expected);
        }
    }

    // Both sinks once hid these built-in names as `unknown` (#1193).
    #[test]
    fn registered_archive_skill_and_script_tools_keep_their_names_in_both_sinks() {
        use crate::init::{LogConfig, LogFormat, tests::capture};
        use serde_json::json;

        let tools = [
            "archive_load",
            "archive_search",
            "load_skill",
            "run_script",
            "script_tools",
        ];
        let ids = SequentialIdGen::new();
        let ended = Ended::default();
        let config = LogConfig {
            stderr: Some(LogFormat::Json),
            ..LogConfig::default()
        };
        let log = capture(&config, None, || {
            let exporter = ended.exporter();
            let mut writer =
                Writer::for_session(Some(&exporter), ids.next_id(), tools.into_iter()).unwrap();
            for tool in tools {
                let id = ids.next_id();
                writer.commit(
                    Batch(vec![
                        Change::Requested {
                            id,
                            request: ObjectRef::of(b"request"),
                            attempt: None,
                            invocation: None,
                        },
                        Change::Settled(id, Outcome::Ok),
                    ]),
                    |_| Some(serde_json::to_vec(&json!({ "name": tool })).unwrap()),
                );
            }
        });

        let logged: Vec<serde_json::Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let mut spans = ended.take();
        assert_eq!(spans.pop().unwrap().name, "invoke_agent verona");
        assert_eq!([logged.len(), spans.len()], [tools.len(); 2]);
        for ((tool, event), span) in tools.into_iter().zip(&logged).zip(&spans) {
            assert_eq!(event["span"]["operation_name"], tool);
            assert_eq!(event["span"]["kind"], "tool");
            assert_eq!(span.name, format!("execute_tool {tool}"));
            assert_eq!(attribute(span, "gen_ai.tool.name"), Some(tool.into()));
        }
    }

    fn check_tree([chat, op, work, root]: [&SpanData; 4], parent: &str, expected: [&str; 3]) {
        let [_, model_label, tool_label] = expected;
        assert_eq!(root.name, "invoke_agent verona");
        assert_eq!(work.name, "attempt");
        assert_eq!(op.name, format!("execute_tool {tool_label}"));
        assert_eq!(chat.name, format!("chat {model_label}"));
        assert_eq!(chat.span_kind, SpanKind::Client);
        for span in [root, work, op] {
            assert_eq!(span.span_kind, SpanKind::Internal);
        }
        let trace = root.span_context.trace_id();
        assert_eq!(
            parent,
            format!("00-{trace}-{}-01", op.span_context.span_id())
        );
        for (child, ancestor) in [(chat, op), (op, work), (work, root)] {
            assert_eq!(child.span_context.trace_id(), trace);
            assert_eq!(child.parent_span_id, ancestor.span_context.span_id());
        }
    }

    fn check_export(provider: &str, model: &str, tool: &str, expected: [&str; 3]) {
        use serde_json::json;
        let [_, _, tool_label] = expected;
        let ids = SequentialIdGen::new();
        let session = ids.next_id();
        let attempt = ids.next_id();
        let scope = ids.next_id();
        let operation = ids.next_id();
        let origin = ids.next_id();
        let call = ids.next_id();
        let ended = Ended::default();
        let mut writer = ended
            .exporter()
            .writer(session, ["read", "private-tool"].into_iter());
        let request = ObjectRef::of(b"request");
        let config = ObjectRef::of(b"config");
        let resolution = ObjectRef::of(b"resolution");
        let output = ObjectRef::of(b"output");
        writer.commit(
            Batch(vec![
                Change::Open(attempt, scope, None),
                Change::Requested {
                    id: operation,
                    request,
                    attempt: Some(attempt),
                    invocation: Some(origin),
                },
            ]),
            |key| {
                assert_eq!(key, request);
                Some(serde_json::to_vec(&json!({"name":tool,"input":"private-arguments"})).unwrap())
            },
        );
        let parent = writer.traceparent(operation).unwrap();
        writer.commit(Batch(vec![
            Change::Infer { id: call, config, attempt: None, operation: Some(operation) },
            Change::Received(call, Some(output)),
            Change::Settled(operation, Outcome::Cancelled),
            Change::Close(attempt),
        ]), |key| {
            let value = if key == config {
                json!({"model":model, "role_resolution_ref":resolution, "messages":"private-prompt"})
            } else if key == resolution {
                json!({"provider":provider, "key":"private-credential"})
            } else {
                assert_eq!(key, output);
                json!({"blocks":"private-response", "usage": {
                    "input_tokens":5, "cache_read_tokens":2, "cache_write_tokens":3,
                    "output_tokens":0, "service_tier":"private-tier",
                    "server_tool_requests":{"private-server":27}, "reasoning_tokens":0
                }})
            };
            Some(serde_json::to_vec(&value).unwrap())
        });
        assert!(writer.traceparent(operation).is_none());
        drop(writer);
        let spans = ended.take();
        let [chat, op, work, root] = spans.as_slice() else {
            panic!("{spans:?}")
        };
        assert!(!format!("{spans:?}").contains("private-"));
        check_tree([chat, op, work, root], &parent, expected);
        attributes(
            root,
            &[
                ("gen_ai.operation.name", "invoke_agent".into()),
                ("gen_ai.agent.name", "verona".into()),
                ("gen_ai.conversation.id", session.to_string().into()),
            ],
        );
        attributes(
            work,
            &[
                ("verona.attempt.id", attempt.to_string().into()),
                ("verona.scope.id", scope.to_string().into()),
            ],
        );
        attributes(
            op,
            &[
                ("gen_ai.conversation.id", session.to_string().into()),
                ("verona.operation.id", operation.to_string().into()),
                ("verona.invocation.id", origin.to_string().into()),
                ("gen_ai.operation.name", "execute_tool".into()),
                ("gen_ai.tool.name", tool_label.to_owned().into()),
                ("gen_ai.agent.name", "verona".into()),
                ("verona.outcome", "cancelled".into()),
            ],
        );
        check_invocation(chat, session, call, expected);
    }

    fn check_invocation(
        chat: &SpanData,
        session: SessionId,
        call: InvocationId,
        [provider_label, model_label, _]: [&str; 3],
    ) {
        attributes(
            chat,
            &[
                ("gen_ai.conversation.id", session.to_string().into()),
                ("verona.invocation.id", call.to_string().into()),
                ("gen_ai.operation.name", "chat".into()),
                ("gen_ai.provider.name", provider_label.to_owned().into()),
                ("gen_ai.request.model", model_label.to_owned().into()),
                ("gen_ai.usage.input_tokens", 10_i64.into()),
                ("gen_ai.usage.cache_read.input_tokens", 2_i64.into()),
                ("gen_ai.usage.cache_write.input_tokens", 3_i64.into()),
                ("gen_ai.usage.output_tokens", 0_i64.into()),
                ("verona.outcome", "ok".into()),
            ],
        );
    }

    #[test]
    fn missing_objects_and_out_of_range_counts_are_best_effort() {
        use serde_json::json;
        let ids = SequentialIdGen::new();
        let ended = Ended::default();
        let session = ids.next_id();
        let mut writer = ended.exporter().writer(session, std::iter::empty());
        let call = ids.next_id();
        let config = ObjectRef::of(b"config");
        let missing = ObjectRef::of(b"missing");
        let output = ObjectRef::of(b"output");
        writer.commit(
            Batch(vec![
                Change::Infer {
                    id: call,
                    config,
                    attempt: None,
                    operation: None,
                },
                Change::Received(call, Some(output)),
            ]),
            |key| {
                let value = if key == config {
                    json!({"model":"claude-opus-5-5", "role_resolution_ref":missing})
                } else if key == output {
                    json!({"usage": {
                        "input_tokens":i64::MAX, "cache_read_tokens":1,
                        "cache_write_tokens":0, "output_tokens":u64::MAX,
                        "server_tool_requests":"ignored-malformed-object"
                    }})
                } else {
                    assert_eq!(key, missing);
                    return None;
                };
                Some(serde_json::to_vec(&value).unwrap())
            },
        );
        drop(writer);
        let spans = ended.take();
        let [chat, _] = spans.as_slice() else {
            panic!("{spans:?}")
        };
        assert_eq!(chat.name, "chat unknown");
        attributes(
            chat,
            &[
                ("gen_ai.conversation.id", session.to_string().into()),
                ("verona.invocation.id", call.to_string().into()),
                ("gen_ai.operation.name", "chat".into()),
                ("gen_ai.provider.name", "unknown".into()),
                ("gen_ai.request.model", "unknown".into()),
                ("gen_ai.usage.cache_read.input_tokens", 1_i64.into()),
                ("gen_ai.usage.cache_write.input_tokens", 0_i64.into()),
                ("verona.outcome", "ok".into()),
            ],
        );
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
        let exporter = ended.exporter();
        let tracer = exporter.0.tracer("test");
        let ids = SequentialIdGen::new();
        for (outcome, text, error) in cases {
            assert_eq!(outcome.as_str(), text);
            assert_eq!(outcome.is_error(), error);
            let cx = remote::attempt(&tracer, &Context::new(), ids.next_id(), ids.next_id());
            remote::end(&cx, outcome);
        }

        let spans = ended.0.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(spans.len(), cases.len());
        for (span, (_, text, error)) in spans.iter().zip(cases) {
            assert_eq!(span.name, "attempt");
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
            "http://collector.example:4318/v1/traces",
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
            "http:///x",
            "https://",
            "ftp://collector.example/v1/traces",
            "https://user:private@collector.example/v1/traces",
            "https://private@collector.example/v1/traces",
            "https://collector.example/v1/traces?x=1",
            "https://collector.example/v1/traces#frag",
        ] {
            let err = url.parse::<OtlpEndpoint>().expect_err(url);
            assert_eq!(
                OtlpEndpoint::try_from(url).expect_err(url).to_string(),
                err.to_string()
            );
            assert!(!err.to_string().contains("private"), "{url}: {err}");
        }
    }
}
