//! Scripted command attempts, parent chats, rejected calls and replay (#263, #631).

use super::*;
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use tracing::instrument::WithSubscriber;
use verona_provider::{
    error::{ErrorDetail, ProviderError},
    event::Usage,
};
use verona_telemetry::export::Exporter;
use verona_telemetry::init::{FileSink, LogConfig};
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
        .map(|line| serde_json::from_str(line).expect("structured log record"))
        .collect()
}

fn assert_local_tree(events: &[Value], session: SessionId, attempt: &SpanData) {
    assert_eq!(events.len(), 5, "{events:#?}");
    let id = attr(attempt, "verona.attempt.id").expect("exported attempt ID");
    for event in &events[..4] {
        assert_eq!(event["spans"][0]["session_id"], session.to_string());
        assert_eq!(event["spans"][1]["attempt_id"], id);
        assert_eq!(event["span"]["outcome"], "ok");
    }
    assert_eq!(events[0]["span"]["input_tokens"], 18);
    assert_eq!(events[1]["span"]["operation_name"], "change");
    assert_eq!(events[3]["span"]["operation_name"], "scope_finish");
    assert_eq!(
        events[4]["spans"]
            .as_array()
            .expect("root invocation stack")
            .len(),
        2
    );
    assert_eq!(events[4]["span"]["name"], "invocation");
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
        let mut writer = exporter.writer(session, ["known"].into_iter());
        let request = br#"{"name":"known","arguments":{"text":"private-argument"}}"#;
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
            assert_eq!(span.name, "execute_tool known");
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

fn one<'a>(spans: &'a [SpanData], name: &str) -> &'a SpanData {
    let mut found = spans.iter().filter(|s| s.name == name);
    let first = found
        .next()
        .unwrap_or_else(|| panic!("missing {name} in {spans:#?}"));
    assert!(found.next().is_none(), "multiple {name} spans");
    first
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
    drop((handle, engine));

    let spans = memory.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 7, "{spans:#?}");
    let root = one(&spans, "invoke_agent verona");
    let attempt = one(&spans, "attempt");
    let local = local_events(&f);
    assert_local_tree(&local, id, attempt);
    let change = one(&spans, "execute_tool change");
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
    let chats: Vec<_> = spans.iter().filter(|s| s.name == "chat scripted").collect();
    assert_eq!(chats.len(), 3);
    assert_eq!(chats[0].parent_span_id, attempt.span_context.span_id());
    assert_eq!(chats[1].parent_span_id, attempt.span_context.span_id());
    assert_eq!(chats[2].parent_span_id, root.span_context.span_id());
    for (key, expected) in [
        ("gen_ai.provider.name", "scripted"),
        ("gen_ai.operation.name", "chat"),
        ("gen_ai.request.model", "scripted"),
        ("gen_ai.usage.input_tokens", "18"),
        ("gen_ai.usage.output_tokens", "4"),
        ("gen_ai.usage.cache_read.input_tokens", "6"),
        ("gen_ai.usage.cache_write.input_tokens", "2"),
    ] {
        assert_eq!(attr(chats[0], key).as_deref(), Some(expected), "{key}");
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
async fn failed_dispatch_and_rejected_tool_are_closed_without_raw_errors_or_untrusted_names() {
    let (exporter, memory) = collector();
    let f = Fixture::new();
    let engine = f
        .builder(
            Script::new()
                .turn(Turn::new().tool_call(
                    "call",
                    "private-tool",
                    json!({"text":"private-value"}),
                ))
                .turn(Turn::error(ProviderError::InvalidRequest(
                    ErrorDetail::new("private-error"),
                ))),
        )
        .telemetry(Some(exporter.clone()))
        .build();
    let handle = locally(&f, engine.open(start())).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    assert!(handle.wait_idle().await.is_err());
    drop((handle, engine));
    let spans = memory.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 4, "{spans:#?}");
    let unknown = one(&spans, "execute_tool unknown");
    let local = local_events(&f);
    assert_eq!(local.len(), 3);
    assert_eq!(local[1]["span"]["operation_name"], "unknown");
    assert_eq!(local[1]["span"]["outcome"], "error");
    assert_eq!(local[2]["span"]["outcome"], "error");
    assert_eq!(attr(unknown, "verona.outcome").as_deref(), Some("error"));
    assert_eq!(
        spans
            .iter()
            .filter(|s| attr(s, "error.type").is_some())
            .count(),
        2
    );
    let debug = format!("{spans:?}");
    assert!(!debug.contains("private-") && !debug.contains("Hello."));
}
