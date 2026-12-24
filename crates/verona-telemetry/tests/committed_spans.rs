//! Raw local trace contract across resume and a worker change (#1066, #1072).
//!
//! Keep the first-use test in `scoped_dispatch.rs` in its own process. This
//! subscriber observes individual writes before any formatter or redactor.

#![cfg(test)]

use std::{collections::BTreeMap, fmt, sync::mpsc};

use serde_json::{Map, Value, json};
use tracing::{
    Event, Level, Metadata,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
    subscriber,
};
use tracing_subscriber::{
    Layer, Registry,
    layer::{Context, SubscriberExt},
};
use verona_model::{
    apply::Payload,
    event::Attribution,
    id::{IdGen, InvocationId, ObjectRef, OperationId, Seq, SequentialIdGen},
    invocation::{InvocationInput, InvocationProgress, InvocationProgressed},
    operation::{OperationRecord, OperationSettled},
    refs::EventRef,
    scope::{Execution, ScopeAttempt},
};
use verona_provider::event::Usage;
use verona_telemetry::{
    export::{Batch, Writer},
    span::{fields, names},
};
use verona_types::BilledTokens;

#[derive(Default)]
struct Fields(Map<String, Value>);

impl Visit for Fields {
    fn record_u64(&mut self, field: &Field, value: u64) {
        assert!(self.0.insert(field.name().into(), value.into()).is_none());
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        assert!(self.0.insert(field.name().into(), value.into()).is_none());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        panic!(
            "expected native text or u64 for {}: {value:?}",
            field.name()
        );
    }
}

#[derive(Debug, PartialEq)]
enum Delivery {
    Open(&'static str, Option<Id>, Value),
    Update(Value),
    Event(Value),
}

struct Observer(mpsc::Sender<(Id, Delivery)>);

fn check_site(meta: &Metadata<'_>) {
    assert_eq!(meta.target(), "verona_telemetry::span");
    assert_eq!(*meta.level(), Level::INFO);
}

impl Layer<Registry> for Observer {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, Registry>) {
        check_site(attrs.metadata());
        let name = attrs.metadata().name();
        assert_eq!(attrs.is_root(), name == names::SESSION);
        let schema: &[&str] = match name {
            names::SESSION => &[fields::SESSION_ID],
            names::ATTEMPT => &[fields::ATTEMPT_ID, fields::SCOPE_ID],
            names::INVOCATION => &[
                fields::INVOCATION_ID,
                fields::PROVIDER,
                fields::MODEL,
                fields::OUTCOME,
                fields::INPUT_TOKENS,
                fields::OUTPUT_TOKENS,
            ],
            names::OPERATION => &[
                fields::OPERATION_ID,
                fields::KIND,
                fields::NAME,
                fields::OUTCOME,
            ],
            _ => panic!("unexpected span {name}"),
        };
        assert!(
            attrs
                .metadata()
                .fields()
                .iter()
                .map(|f| f.name())
                .eq(schema.iter().copied())
        );
        let parent = ctx.span(id).unwrap().parent().map(|span| span.id());
        let mut fields = Fields::default();
        attrs.record(&mut fields);
        self.0
            .send((id.clone(), Delivery::Open(name, parent, fields.0.into())))
            .unwrap();
    }

    fn on_record(&self, id: &Id, record: &Record<'_>, _: Context<'_, Registry>) {
        let mut fields = Fields::default();
        record.record(&mut fields);
        self.0
            .send((id.clone(), Delivery::Update(fields.0.into())))
            .unwrap();
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, Registry>) {
        check_site(event.metadata());
        let parent = ctx.event_span(event).expect("terminal event has a parent");
        let mut fields = Fields::default();
        event.record(&mut fields);
        self.0
            .send((parent.id(), Delivery::Event(fields.0.into())))
            .unwrap();
    }
}

fn invocation(
    ids: &SequentialIdGen,
    attempt: &ScopeAttempt,
    model_config_ref: ObjectRef,
) -> InvocationInput {
    InvocationInput {
        invocation_id: ids.next_id(),
        context_revision_id: attempt.started_revision_id,
        epoch_id: ids.next_id(),
        preamble_ref: ObjectRef::of(b"private-preamble"),
        observed_through_seq: Seq::new(8),
        included_source_refs: vec![],
        control_revision_ref: attempt.defined_by,
        adapter_id: "private-adapter".into(),
        adapter_version: "1".into(),
        wire_dialect: None,
        model_config_ref,
        request_ref: ObjectRef::of(b"private-request"),
        source_map_ref: None,
        omitted_bound_content: vec![],
        cache_marks: None,
        reported_transformations_ref: None,
    }
}

#[expect(clippy::disallowed_methods, reason = "the function joins the thread")]
fn commit_tool_call(
    mut writer: Writer,
    ids: &SequentialIdGen,
    attempt: &ScopeAttempt,
    output: Option<BilledTokens>,
    [provider, model, tool]: [&str; 3],
) -> (OperationId, InvocationId) {
    let mut objects = BTreeMap::new();
    let mut freeze = |value: Value| {
        let bytes = serde_json::to_vec(&value).unwrap();
        let key = ObjectRef::of(&bytes);
        objects.insert(key, bytes);
        key
    };
    let resolution = freeze(json!({"provider": provider, "key": "private-key"}));
    let config = freeze(json!({"model": model, "role_resolution_ref": resolution}));
    let request = freeze(json!({"name": tool, "input": "private-path"}));
    let usage = Usage {
        input_tokens: Some(BilledTokens::new(7)),
        cache_read_tokens: Some(BilledTokens::new(3)),
        cache_write_tokens: Some(BilledTokens::new(2)),
        output_tokens: output,
        ..Usage::default()
    };
    let response = freeze(json!({"text": "private-reply", "usage": usage}));
    let operation_id = ids.next_id();
    let input = invocation(ids, attempt, config);
    let invocation_id = input.invocation_id;
    let mut batch = Batch::default();
    batch.push(
        &Payload::OperationRequested(OperationRecord::requested(
            operation_id,
            attempt.defined_by.session_id,
            Some(attempt.id),
            None,
            request,
        )),
        None,
    );
    batch.push(
        &Payload::InvocationPrepared(input),
        Some(&Attribution {
            attempt_id: Some(attempt.id),
            operation_id: Some(operation_id),
            ..Attribution::default()
        }),
    );
    batch.push(
        &Payload::InvocationCompleted(InvocationProgressed {
            invocation_id,
            progress: InvocationProgress::OutputReceived {
                output_ref: response,
            },
        }),
        None,
    );
    batch.push(
        &Payload::OperationCancelled(OperationSettled {
            operation_id,
            result_ref: None,
        }),
        None,
    );
    // A repeated settlement must not publish a second event.
    batch.push(
        &Payload::OperationCancelled(OperationSettled {
            operation_id,
            result_ref: None,
        }),
        None,
    );
    std::thread::spawn(move || {
        writer.commit(batch, |key| objects.get(&key).cloned());
    })
    .join()
    .unwrap();

    (operation_id, invocation_id)
}

#[test]
fn resumed_work_keeps_its_parents_and_reports_only_present_counts_before_each_finish() {
    let labels = ["anthropic", "claude-haiku-4-5", "read"];
    for output in [None, Some(0), Some(13)] {
        observe(output.map(BilledTokens::new), labels, labels, "tool");
    }
}

#[test]
fn registration_and_approved_spellings_are_independent_before_scrubbing() {
    for (input, expected, kind) in [
        (
            ["anthropic", "claude-opus-5-5", "private-name"],
            ["anthropic", "claude-opus-5-5", "unknown"],
            "tool",
        ),
        (
            ["anthropic", "gpt-6.2-astra", "private__read"],
            ["anthropic", "unknown", "unknown"],
            "tool",
        ),
        (
            ["private-provider", "claude-opus-5-5", "shell"],
            ["unknown", "unknown", "unknown"],
            "other",
        ),
        (
            ["openai", "private-model", "private-unregistered"],
            ["openai", "unknown", "unknown"],
            "other",
        ),
    ] {
        observe(None, input, expected, kind);
    }
}

fn observe(
    output: Option<BilledTokens>,
    input: [&str; 3],
    [provider, model, operation_name]: [&str; 3],
    kind: &str,
) {
    let ids = SequentialIdGen::new();
    let session_id = ids.next_id();
    let attempt = ScopeAttempt {
        id: ids.next_id(),
        scope_id: ids.next_id(),
        parent_attempt_id: None,
        retry_of: None,
        continues: None,
        execution: Execution::Inline,
        opened_by: None,
        covers: None,
        child_session_id: None,
        started_revision_id: ids.next_id(),
        defined_by: EventRef {
            session_id,
            event_id: ids.next_id(),
        },
    };
    let (send, receive) = mpsc::channel();
    let mut writer = subscriber::with_default(Registry::default().with(Observer(send)), || {
        Writer::for_session(
            None,
            session_id,
            ["read", "private-name", "private__read"].into_iter(),
        )
        .unwrap()
    });
    writer.resume(&attempt);

    let (operation_id, invocation_id) = commit_tool_call(writer, &ids, &attempt, output, input);

    let mut seen = receive.try_iter();
    let mut open = |name, parent, fields| {
        let (id, delivery) = seen.next().expect("missing span");
        assert_eq!(delivery, Delivery::Open(name, parent, fields));
        id
    };
    let session = open("session", None, json!({ "session_id": session_id }));
    let resumed = open(
        "attempt",
        Some(session),
        json!({"attempt_id": attempt.id, "scope_id": attempt.scope_id}),
    );
    let tool = open(
        "operation",
        Some(resumed),
        json!({"operation_id": operation_id, "kind": kind, "operation_name": operation_name}),
    );
    let call = open(
        "invocation",
        Some(tool.clone()),
        json!({"invocation_id": invocation_id, "provider": provider, "model": model}),
    );
    let update = |span: &Id, fields| (span.clone(), Delivery::Update(fields));
    let finish = |span| (span, Delivery::Event(json!({"message": "finished"})));
    let mut expected = vec![update(&call, json!({"input_tokens": 12}))];
    if let Some(count) = output {
        expected.push(update(&call, json!({"output_tokens": count.get()})));
    }
    expected.extend([
        update(&call, json!({"outcome": "ok"})),
        finish(call),
        update(&tool, json!({"outcome": "cancelled"})),
        finish(tool),
    ]);
    assert_eq!(seen.collect::<Vec<_>>(), expected);
}
