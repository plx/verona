//! Scripted command attempts, parent chats, rejected calls and replay (#263).

use super::*;
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use verona_provider::{
    error::{ErrorDetail, ProviderError},
    event::Usage,
};
use verona_telemetry::export::Exporter;

fn collector() -> (Exporter, InMemorySpanExporter) {
    let memory = InMemorySpanExporter::default();
    let sdk = SdkTracerProvider::builder()
        .with_simple_exporter(memory.clone())
        .build();
    (Exporter::new(sdk), memory)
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

#[tokio::test]
async fn scripted_writer_exports_a_scoped_tree_without_content_or_replayed_work() {
    let (exporter, memory) = collector();
    let f = Fixture::new();
    let script = Script::new()
        .turn(
            Turn::new()
                .tool_call(
                    "private-call",
                    "change",
                    json!({"record":"private-argument"}),
                )
                .usage(Usage {
                    input_tokens: Some(10),
                    cache_read_tokens: Some(6),
                    cache_write_tokens: Some(2),
                    output_tokens: Some(4),
                    ..Usage::default()
                }),
        )
        .turn(Turn::new().tool_call("exit", "scope_finish", json!({"structured":true})))
        .turn(Turn::new().text("private-reply"));
    let provider = ScriptedProvider::new(script);
    let commands = registry(&[(
        "task",
        "---\ndescription: Task\ntool_grants: [change, scope_finish]\nresult_contract: {type: boolean}\n---\nprivate-goal",
    )]);
    let engine = f
        .configured_builder(provider.clone(), true)
        .with_commands(commands)
        .telemetry(Some(exporter.clone()))
        .build();
    let handle = engine.open(start()).unwrap();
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
    let next = engine
        .open(ClientCommand::new(
            "resume",
            Command::ResumeSession { session: id },
        ))
        .unwrap();
    next.submit(command).await.unwrap();
    drop((next, engine));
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
    let handle = engine.open(start()).unwrap();
    handle.submit(message(&handle)).await.unwrap();
    assert!(handle.wait_idle().await.is_err());
    drop((handle, engine));
    let spans = memory.get_finished_spans().unwrap();
    assert_eq!(spans.len(), 4, "{spans:#?}");
    let unknown = one(&spans, "execute_tool unknown");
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
