//! Scripted attempts, retries, rejected calls and replay (#263, #631, #1066, #1072, #1073, #1077).

use super::*;
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use tracing::instrument::WithSubscriber;
use verona_model::{id::OperationId, scope::ScopeAttempt};
use verona_provider::{
    error::{ErrorDetail, ProviderError},
    event::Usage,
};
use verona_telemetry::export::Exporter;
use verona_telemetry::init::{FileSink, LogConfig};
use verona_tools::meta::ToolMeta;
use verona_types::BilledTokens;

async fn locally<T>(fixture: &Fixture, open: impl Future<Output = T>) -> T {
    let dispatch = LogConfig {
        filter: Some("verona_telemetry::span=info".into()),
        stderr: None,
        file: Some(FileSink::json(fixture.root.join("local.jsonl"))),
        ..LogConfig::default()
    }
    .build()
    .expect("local JSON subscriber");
    // Only opening runs under this subscriber, also its blocking part on
    // another thread. The engine commits from other tasks.
    open.with_subscriber(dispatch).await
}

fn local_events(fixture: &Fixture) -> Vec<Value> {
    let log = std::fs::read_to_string(fixture.root.join("local.jsonl")).expect("local output");
    assert!(!log.contains("private-") && !log.contains("Hello."));
    log.lines()
        .map(|line| {
            let event: Value = serde_json::from_str(line).expect("structured log record");
            assert_eq!(event["target"], "verona_telemetry::span");
            assert_eq!(event["level"], "INFO");
            assert_eq!(event["fields"], json!({"message": "finished"}));
            assert_eq!(event["spans"][0]["name"], "session");
            assert_eq!(
                event["spans"].as_array().unwrap().last(),
                Some(&event["span"])
            );
            event
        })
        .collect()
}

fn assert_local_tree(
    events: &[Value],
    session: SessionId,
    attempt: &SpanData,
    recorded: &ScopeAttempt,
) {
    assert_eq!(events.len(), 5, "{events:#?}");
    let id = attr(attempt, "verona.attempt.id").expect("exported attempt ID");
    let scope = attr(attempt, "verona.scope.id").expect("exported scope ID");
    assert_eq!(id, recorded.id.to_string());
    assert_eq!(scope, recorded.scope_id.to_string());
    for event in &events[..4] {
        assert_eq!(event["spans"][0]["session_id"], session.to_string());
        assert_eq!(event["spans"][1]["attempt_id"], id);
        assert_eq!(event["spans"][1]["scope_id"], scope);
        assert_eq!(event["span"]["outcome"], "ok");
    }
    assert_eq!(events[0]["span"]["input_tokens"], 18);
    assert_eq!(events[0]["span"]["output_tokens"], 4);
    assert_eq!(events[1]["span"]["kind"], "tool");
    assert_eq!(events[1]["span"]["operation_name"], "unknown");
    assert_eq!(events[3]["span"]["operation_name"], "scope_finish");
    assert_eq!(
        events[4]["spans"]
            .as_array()
            .expect("root invocation stack")
            .len(),
        2
    );
    assert_eq!(events[4]["span"]["name"], "invocation");
    for index in [0, 2, 4] {
        // The scripted provider and model are outside the reviewed labels.
        assert_eq!(events[index]["span"]["provider"], "unknown");
        assert_eq!(events[index]["span"]["model"], "unknown");
    }
    for index in [2, 4] {
        assert!(events[index]["span"].get("input_tokens").is_none());
        assert!(events[index]["span"].get("output_tokens").is_none());
    }
}

fn collector() -> (Exporter, InMemorySpanExporter) {
    let memory = InMemorySpanExporter::default();
    let sdk = SdkTracerProvider::builder()
        .with_simple_exporter(memory.clone())
        .build();
    (Exporter::new(sdk), memory)
}

proptest::proptest! {
    #[test]
    fn only_committed_settlements_or_foreign_transfers_finish_live_operations(
        cases in proptest::collection::vec((0..3_u8, 0..4_u8), 1..9),
    ) {
        use verona_model::{
            apply::Payload,
            id::{IdGen, ObjectRef, SequentialIdGen},
            operation::{
                OperationCancellationRequested, OperationDisposition, OperationDispositionKind,
                OperationOutcomeUnknown, OperationOwner, OperationRecord, OperationSettled,
            },
        };
        use verona_telemetry::export::Batch;
        let ids = SequentialIdGen::new();
        let session = ids.next_id();
        let (exporter, memory) = collector();
        let mut writer = exporter.writer(session, ["read"].into_iter());
        let request = br#"{"name":"read","arguments":{"text":"private-argument"}}"#;
        let mut pending = Vec::new();
        let mut parents = std::collections::BTreeSet::new();
        let transfer = |operation_id, to| Payload::OperationTransferred(OperationDisposition {
            operation_id,
            disposition: OperationDispositionKind::Transferred,
            new_owner: Some(OperationOwner::Session(to)),
        });
        for (phase, response) in cases {
            let operation_id = ids.next_id();
            let open = Payload::OperationRequested(OperationRecord::requested(
                operation_id, session, None, None, ObjectRef::of(request),
            ));
            let mut abandoned = Batch::default();
            abandoned.push(&open, None);
            drop(abandoned);
            assert!(writer.traceparent(operation_id).is_none());
            let mut batch = Batch::default();
            batch.push(&open, None);
            writer.commit(batch, |_| Some(request.to_vec()));
            let parent = writer.traceparent(operation_id).expect("live operation");
            assert!(parents.insert(parent.clone()));
            let uncertain = match phase {
                0 => Payload::OperationCancellationRequested(OperationCancellationRequested { operation_id }),
                1 => Payload::OperationOutcomeUnknown(OperationOutcomeUnknown { operation_id, reason_ref: None }),
                _ => transfer(operation_id, session),
            };
            let mut batch = Batch::default();
            batch.push(&uncertain, None);
            writer.commit(batch, |_| None);
            pending.push((operation_id, parent, response));
        }
        assert_eq!(memory.get_finished_spans().unwrap(), Vec::<SpanData>::new());
        for (index, (operation_id, parent, response)) in pending.into_iter().rev().enumerate() {
            assert_eq!(writer.traceparent(operation_id), Some(parent));
            let result = OperationSettled { operation_id, result_ref: None };
            let (event, outcome) = match response {
                0 => (Payload::OperationCompleted(result), "ok"),
                1 => (Payload::OperationFailed(result), "error"),
                2 => (Payload::OperationCancelled(result), "cancelled"),
                _ => (transfer(operation_id, ids.next_id()), "transferred"),
            };
            let mut batch = Batch::default();
            batch.push(&event, None);
            writer.commit(batch, |_| None);
            assert!(writer.traceparent(operation_id).is_none());
            let spans = memory.get_finished_spans().unwrap();
            assert_eq!(spans.len(), index + 1);
            let span = &spans[index];
            assert_eq!(span.name, "execute_tool read");
            assert_eq!(attr(span, "verona.operation.id"), Some(operation_id.to_string()));
            assert_eq!(attr(span, "verona.outcome").as_deref(), Some(outcome));
            assert!(!format!("{span:?}").contains("private-"));
        }
    }
}

fn attr(span: &SpanData, name: &str) -> Option<String> {
    span.attributes
        .iter()
        .find(|kv| kv.key.as_str() == name)
        .map(|kv| kv.value.to_string())
}

// Compare the SDK's signed wire value directly. Later calls report no usage.
fn assert_first_chat_usage(chats: &[&SpanData], key: &str, expected: i64) {
    for (index, chat) in chats.iter().enumerate() {
        let mut values = chat.attributes.iter().filter(|kv| kv.key.as_str() == key);
        if index == 0 {
            assert_eq!(values.next().expect(key).value, expected.into(), "{key}");
        }
        assert!(values.next().is_none(), "unexpected {key} on chat {index}");
    }
}

fn one<'a>(spans: &'a [SpanData], name: &str) -> &'a SpanData {
    let mut found = spans.iter().filter(|s| s.name == name);
    let first = found
        .next()
        .unwrap_or_else(|| panic!("missing {name} in {spans:#?}"));
    assert!(found.next().is_none(), "multiple {name} spans");
    first
}

// Observe the scheduler's MCP handoff without a server or a transport.
struct Probe(std::sync::mpsc::Sender<(OperationId, Option<String>)>);

#[async_trait]
impl Tool for Probe {
    fn name(&self) -> &'static str {
        "probe"
    }
    fn description(&self) -> &'static str {
        "Record the operation context"
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object"})
    }
    async fn call(&self, ctx: &ToolContext, _: Value) -> Result<ToolResult, ToolError> {
        verona_log::info!(target: "worker", "before yield");
        tokio::task::yield_now().await;
        verona_log::info!(target: "worker", "after yield");
        self.0
            .send((ctx.operation_id(), ctx.traceparent().map(str::to_owned)))
            .unwrap();
        Ok(ToolResult::text("private-result"))
    }
}

async fn submit_with_another_subscriber(f: &Fixture, next: &SessionHandle) {
    // Scope only submission to a second subscriber. Its span must follow
    // the driver and every worker poll. Committed events belong to the opener.
    let worker_log = f.root.join("worker.jsonl");
    let dispatch = LogConfig {
        filter: Some("worker=info,verona_telemetry::span=info".into()),
        stderr: None,
        file: Some(FileSink::json(&worker_log)),
        ..LogConfig::default()
    }
    .build()
    .unwrap();
    async {
        let span = verona_log::span!(target: "worker", INFO, "submit"; sequence = 2_u32);
        let command = ClientCommand::new(
            "msg/2",
            Command::SendMessage {
                session: next.id(),
                content: vec![InputPart::text("private-prompt")],
            },
        );
        span.instrument(next.submit(command)).await.unwrap();
    }
    .with_subscriber(dispatch)
    .await;
    next.wait_idle().await.unwrap();
    let log = std::fs::read_to_string(worker_log).unwrap();
    let events: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events.len(), 2, "{log}");
    for (event, message) in events.iter().zip(["before yield", "after yield"]) {
        assert_eq!(event["target"], "worker");
        assert_eq!(event["fields"]["message"], message);
        assert_eq!(event["spans"], json!([{"name":"submit", "sequence":2}]));
    }
}

#[tokio::test]
async fn resuming_an_unobserved_session_traces_only_new_work_and_propagates_its_operation() {
    let f = Fixture::new();
    let (send, received) = std::sync::mpsc::channel();
    let mut tools = ToolRegistry::new();
    let name = tools
        .register(
            ToolOrigin::mcp("configured".parse().unwrap()),
            Arc::new(Probe(send)),
        )
        .unwrap();
    let builder = |call: &str| {
        let script = Script::new()
            .turn(Turn::new().tool_call(call, name.as_str(), json!({"text":"private-argument"})))
            .turn(Turn::new().text("private-reply"));
        f.builder_with_tools(
            ScriptedProvider::new(script),
            tools.clone(),
            false,
            &[],
            None,
        )
    };

    let quiet = builder("first").build();
    let handle = quiet.open(start()).await.unwrap();
    let id = handle.id();
    handle.submit(message(&handle)).await.unwrap();
    handle.wait_idle().await.unwrap();
    let (previous, parent) = received.try_recv().unwrap();
    assert!(parent.is_none());
    drop((handle, quiet));

    let (exporter, memory) = collector();
    let engine = builder("second").telemetry(Some(exporter.clone())).build();
    let resume = ClientCommand::new("resume", Command::ResumeSession { session: id });
    let next = locally(&f, engine.open(resume)).await.unwrap();
    assert_eq!(next.id(), id);
    assert_eq!(memory.get_finished_spans().unwrap(), Vec::<SpanData>::new());
    assert_eq!(local_events(&f), Vec::<Value>::new());
    submit_with_another_subscriber(&f, &next).await;
    let (operation, parent) = received.try_recv().unwrap();
    assert_ne!(operation, previous);
    assert!(received.try_recv().is_err());
    let state = replayed(&next).await;
    assert!(state.operations.get(previous).is_some());
    let invocation = state
        .operations
        .get(operation)
        .unwrap()
        .origin_invocation_id
        .unwrap();
    drop((next, engine));

    let local = local_events(&f);
    assert_eq!(local.len(), 3);
    for event in &local {
        assert_eq!(event["spans"].as_array().unwrap().len(), 2);
        assert_eq!(event["spans"][0]["session_id"], id.to_string());
    }
    assert_eq!(local[0]["span"]["invocation_id"], invocation.to_string());
    assert_eq!(local[1]["span"]["operation_id"], operation.to_string());
    assert_eq!(local[1]["span"]["kind"], "tool");

    let spans = memory.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 4, "{spans:#?}");
    assert!(!format!("{spans:?}").contains("private-"));
    assert!(spans.iter().all(|span| span.events.is_empty()));
    let root = one(&spans, "invoke_agent verona");
    let chats: Vec<_> = spans.iter().filter(|s| s.name == "chat unknown").collect();
    assert_eq!(chats.len(), 2);
    for (chat, index) in chats.iter().zip([0, 2]) {
        assert_eq!(chat.parent_span_id, root.span_context.span_id());
        let chat_id = attr(chat, "verona.invocation.id").unwrap();
        assert_eq!(local[index]["span"]["invocation_id"], chat_id);
    }
    // Registration preserves the kind. Neither sink names the configured server.
    assert_eq!(local[1]["span"]["operation_name"], "unknown");
    assert!(!format!("{local:?}").contains(name.as_str()));
    assert!(!format!("{spans:?}").contains(name.as_str()));
    let tool = one(&spans, "execute_tool unknown");
    assert_eq!(attr(tool, "gen_ai.tool.name").as_deref(), Some("unknown"));
    assert_eq!(attr(tool, "gen_ai.conversation.id"), Some(id.to_string()));
    assert_eq!(
        attr(tool, "verona.operation.id"),
        Some(operation.to_string())
    );
    assert_eq!(
        attr(tool, "verona.invocation.id"),
        Some(invocation.to_string())
    );
    assert_eq!(tool.parent_span_id, root.span_context.span_id());
    let trace = root.span_context.trace_id();
    assert_eq!(tool.span_context.trace_id(), trace);
    assert_eq!(
        parent.unwrap(),
        format!("00-{trace}-{}-01", tool.span_context.span_id())
    );
}

#[tokio::test]
async fn an_engine_that_replaces_another_exports_through_its_exporter() {
    let fixture = Fixture::new();
    let answers = || Script::new().turn(Turn::new().text("private-reply"));
    // Each collector forgets its spans when its last exporter is dropped.
    let (exporter, memory) = collector();
    let first = fixture
        .builder(answers())
        .telemetry(Some(exporter.clone()))
        .build();
    let (unused, other) = collector();
    let second = fixture
        .builder(answers())
        .telemetry(Some(unused.clone()))
        .build_replacing(&first);
    drop(first);

    let handle = second.open(start()).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    handle.wait_idle().await.unwrap();
    drop((handle, second));
    one(&memory.get_finished_spans().unwrap(), "invoke_agent verona");
    assert_eq!(other.get_finished_spans().unwrap(), Vec::<SpanData>::new());
}

fn scoped_script() -> Script {
    Script::new()
        .turn(
            Turn::new()
                .tool_call(
                    "private-call",
                    "change",
                    json!({"record":"private-argument"}),
                )
                .usage(Usage {
                    input_tokens: Some(BilledTokens::new(10)),
                    cache_read_tokens: Some(BilledTokens::new(6)),
                    cache_write_tokens: Some(BilledTokens::new(2)),
                    output_tokens: Some(BilledTokens::new(4)),
                    ..Usage::default()
                }),
        )
        .turn(Turn::new().tool_call("exit", "scope_finish", json!({"structured":true})))
        .turn(Turn::new().text("private-reply"))
}

#[tokio::test]
async fn scripted_writer_exports_a_scoped_tree_without_content_or_replayed_work() {
    let (exporter, memory) = collector();
    let f = Fixture::new();
    let provider = ScriptedProvider::new(scoped_script());
    let commands = registry(&[(
        "task",
        "---\ndescription: Task\ntool_grants: [change, scope_finish]\nresult_contract: {type: boolean}\n---\nprivate-goal",
    )]);
    let engine = f
        .configured_builder(provider.clone(), true)
        .with_commands(commands)
        .telemetry(Some(exporter.clone()))
        .build();
    let handle = locally(&f, engine.open(start())).await.unwrap();
    let id = handle.id();
    let command = invoke(&handle, "private-id", "task", &["change", "scope_finish"]);
    handle.submit(command.clone()).await.unwrap();
    handle.wait_idle().await.unwrap();
    provider.assert_finished();
    let state = replayed(&handle).await;
    let recorded = state.attempts.attempts().next().unwrap();
    drop((handle, engine));

    let spans = memory.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 7, "{spans:#?}");
    let root = one(&spans, "invoke_agent verona");
    let attempt = one(&spans, "attempt");
    let local = local_events(&f);
    assert_local_tree(&local, id, attempt, recorded);
    let change = one(&spans, "execute_tool unknown");
    let finish = one(&spans, "execute_tool scope_finish");
    assert_eq!(attr(root, "gen_ai.conversation.id"), Some(id.to_string()));
    assert_eq!(attempt.parent_span_id, root.span_context.span_id());
    assert!(
        spans
            .iter()
            .all(|s| s.span_context.trace_id() == root.span_context.trace_id())
    );
    for op in [change, finish] {
        assert_eq!(op.parent_span_id, attempt.span_context.span_id());
        assert_eq!(attr(op, "verona.outcome").as_deref(), Some("ok"));
    }
    let chats: Vec<_> = spans.iter().filter(|s| s.name == "chat unknown").collect();
    assert_eq!(chats.len(), 3);
    assert_eq!(chats[0].parent_span_id, attempt.span_context.span_id());
    assert_eq!(chats[1].parent_span_id, attempt.span_context.span_id());
    assert_eq!(chats[2].parent_span_id, root.span_context.span_id());
    for (key, expected) in [
        ("gen_ai.provider.name", "unknown"),
        ("gen_ai.operation.name", "chat"),
        ("gen_ai.request.model", "unknown"),
    ] {
        assert_eq!(attr(chats[0], key).as_deref(), Some(expected), "{key}");
    }
    for (key, count) in [
        ("gen_ai.usage.input_tokens", 18_i64),
        ("gen_ai.usage.output_tokens", 4),
        ("gen_ai.usage.cache_read.input_tokens", 6),
        ("gen_ai.usage.cache_write.input_tokens", 2),
    ] {
        assert_first_chat_usage(&chats, key, count);
    }
    assert_eq!(
        attr(chats[0], "verona.invocation.id"),
        attr(change, "verona.invocation.id")
    );
    assert!(!format!("{spans:?}").contains("private-"));

    memory.reset();
    let engine = f
        .configured_builder(ScriptedProvider::new(Script::new()), true)
        .telemetry(Some(exporter.clone()))
        .build();
    let next = locally(
        &f,
        engine.open(ClientCommand::new(
            "resume",
            Command::ResumeSession { session: id },
        )),
    )
    .await
    .unwrap();
    next.submit(command).await.unwrap();
    drop((next, engine));
    assert_eq!(local_events(&f), local);
    let resume = memory.get_finished_spans().unwrap();
    assert_eq!(resume.len(), 1, "{resume:#?}");
    let new_root = one(&resume, "invoke_agent verona");
    assert_eq!(
        attr(new_root, "gen_ai.conversation.id"),
        Some(id.to_string())
    );
    assert_ne!(
        new_root.span_context.trace_id(),
        root.span_context.trace_id()
    );
}

#[tokio::test]
async fn a_retry_then_a_rejected_tool_and_failed_dispatch_keep_separate_outcomes() {
    let (exporter, memory) = collector();
    let f = Fixture::new();
    let provider = ScriptedProvider::new(
        Script::new()
            .turn(Turn::error(ProviderError::Overloaded {
                detail: ErrorDetail::new("private-retry"),
                retry_after: Some(Duration::ZERO),
                should_retry: None,
            }))
            .turn(
                Turn::new()
                    .tool_call(
                        "private-call",
                        "private-tool",
                        json!({"text":"private-value"}),
                    )
                    .tokens(17, 0),
            )
            .turn(
                Turn::error(ProviderError::InvalidRequest(ErrorDetail {
                    request_id: Some("private-request".into()),
                    ..ErrorDetail::new("private-error")
                }))
                .expect(Matcher::tool_result("private-call")),
            ),
    );
    let engine = f
        .builder_with_provider(provider.clone())
        .telemetry(Some(exporter.clone()))
        .build();
    let handle = locally(&f, engine.open(start())).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    // The client still gets the cause and support ID. Neither belongs in a trace.
    let error = handle.wait_idle().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("private-error"));
    assert_eq!(error.request_id, Some("private-request".into()));
    provider.assert_finished();
    let state = replayed(&handle).await;
    let rejected = state.operations.records().next().unwrap();
    let retried = state
        .invocations
        .get(rejected.origin_invocation_id.unwrap())
        .unwrap();
    let failed = state
        .invocations
        .records()
        .find(|record| record.error_ref.is_some())
        .expect("failed invocation");
    assert_eq!(retried.transport_attempts.len(), 2);
    drop((handle, engine));

    // Two sends of the same frozen request settle one successful invocation.
    // Its reported zero must stay distinct from the failed invocation's missing usage.
    let spans = memory.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 4, "{spans:#?}");
    let chats: Vec<_> = spans.iter().filter(|s| s.name == "chat unknown").collect();
    assert_eq!(chats.len(), 2);
    let local = local_events(&f);
    assert_eq!(local.len(), 3);
    for (index, chat, record, outcome) in
        [(0, chats[0], retried, "ok"), (2, chats[1], failed, "error")]
    {
        let id = record.invocation_id();
        assert_eq!(local[index]["span"]["invocation_id"], id.to_string());
        assert_eq!(attr(chat, "verona.invocation.id"), Some(id.to_string()));
        assert_eq!(local[index]["span"]["outcome"], outcome);
        assert_eq!(attr(chat, "verona.outcome").as_deref(), Some(outcome));
    }
    for (field, count) in [("input_tokens", 17_i64), ("output_tokens", 0)] {
        assert_eq!(local[0]["span"][field], count);
        assert!(local[2]["span"].get(field).is_none());
        assert_first_chat_usage(&chats, &format!("gen_ai.usage.{field}"), count);
    }
    let unknown = one(&spans, "execute_tool unknown");
    assert_eq!(local[1]["span"]["operation_id"], rejected.id.to_string());
    assert_eq!(
        attr(unknown, "verona.operation.id"),
        Some(rejected.id.to_string())
    );
    assert_eq!(
        attr(unknown, "verona.invocation.id"),
        Some(retried.invocation_id().to_string())
    );
    assert_eq!(local[1]["span"]["operation_name"], "unknown");
    assert_eq!(local[1]["span"]["kind"], "other");
    assert_eq!(
        attr(unknown, "gen_ai.tool.name").as_deref(),
        Some("unknown")
    );
    assert_eq!(local[1]["span"]["outcome"], "error");
    assert_eq!(attr(unknown, "verona.outcome").as_deref(), Some("error"));
    assert_eq!(attr(chats[0], "error.type"), None);
    for failed in [unknown, chats[1]] {
        assert_eq!(attr(failed, "error.type").as_deref(), Some("error"));
    }
    assert_eq!(attr(one(&spans, "invoke_agent verona"), "error.type"), None);
    let debug = format!("{spans:?}");
    assert!(!debug.contains("private-") && !debug.contains("Hello."));
}
