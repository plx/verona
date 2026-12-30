//! Observe native span creation, updates and execution before any sink (#1063).
#![cfg(test)]

#[path = "support/observer.rs"]
mod observer;

use std::{
    cell::Cell,
    collections::BTreeMap,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
    thread,
};

use observer::{
    Capture,
    Datum::{Bool, Text, U64},
    Observation,
};
use tracing::{
    Event, Level,
    span::{Attributes, Id, Record},
    subscriber::with_default,
};
use tracing_subscriber::{
    Layer, Registry,
    filter::filter_fn,
    layer::{Context as LayerContext, SubscriberExt},
    registry,
};
use verona_log::{
    self as vl, CorrelationInput, CorrelationWriter, Loggable, RenderResult, Span, Visible,
    policy::{Correlate, Public, Rules, Sensitive},
};
use verona_types::secret::REDACTED;

use Call::{Close, Deliver, Enter, Exit, New, Update};

#[derive(Debug, PartialEq)]
enum Call {
    New(&'static str, Option<&'static str>),
    Update(&'static str),
    Enter(&'static str),
    Exit(&'static str),
    Deliver(Option<&'static str>),
    Close(&'static str),
}

#[derive(Clone, Default)]
struct Probe {
    calls: Arc<Mutex<Vec<Call>>>,
    values: Capture,
}

impl Probe {
    fn run<T>(&self, work: impl FnOnce() -> T) -> T {
        with_default(registry().with(self.clone()), work)
    }

    fn push(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }

    fn check(&self, expected: &[Call]) {
        assert_eq!(self.calls.lock().unwrap().as_slice(), expected);
    }
}

impl Layer<Registry> for Probe {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: LayerContext<'_, Registry>) {
        let span = ctx.span(id).unwrap();
        self.push(New(span.name(), span.parent().map(|parent| parent.name())));
        let mut initial = Observation {
            metadata: attrs.metadata(),
            fields: BTreeMap::new(),
        };
        attrs.record(&mut initial);
        self.values.push(initial);
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: LayerContext<'_, Registry>) {
        let mut update = Observation {
            metadata: ctx.metadata(id).unwrap(),
            fields: BTreeMap::new(),
        };
        self.push(Update(update.metadata.name()));
        values.record(&mut update);
        self.values.push(update);
    }

    fn on_event(&self, event: &Event<'_>, ctx: LayerContext<'_, Registry>) {
        self.push(Deliver(ctx.event_span(event).map(|span| span.name())));
        self.values.on_event(event, ctx);
    }

    fn on_enter(&self, id: &Id, ctx: LayerContext<'_, Registry>) {
        self.push(Enter(ctx.metadata(id).unwrap().name()));
    }

    fn on_exit(&self, id: &Id, ctx: LayerContext<'_, Registry>) {
        self.push(Exit(ctx.metadata(id).unwrap().name()));
    }

    fn on_close(&self, id: Id, ctx: LayerContext<'_, Registry>) {
        self.push(Close(ctx.metadata(&id).unwrap().name()));
    }
}

struct Counter(Cell<u64>);

impl Loggable for Counter {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        self.0.set(self.0.get() + 1);
        self.0.get().write_visible(out)
    }
}

#[test]
fn native_filter_sees_initial_and_empty_fields_before_evaluation() {
    let probe = Probe::default();
    let filter = filter_fn(|metadata| {
        metadata.is_span()
            && metadata.fields().field("attempt").is_some()
            && metadata.fields().field("elapsed").is_some()
    });
    let writes = Counter(Cell::new(0));
    let evaluations = Cell::new(0);
    let next = || {
        evaluations.set(evaluations.get() + 1);
        &writes
    };
    with_default(registry().with(probe.clone()).with(filter), || {
        let (denied, skipped) = vl::span!(INFO, "denied"; other = next(), elapsed: Counter);
        assert!(denied.is_disabled());
        skipped.elapsed.record(&writes);
        assert_eq!((evaluations.get(), writes.0.get()), (0, 0));

        let (active, late) = vl::span!(INFO, "active"; attempt = next(), elapsed: Counter);
        assert!(!active.is_disabled());
        late.elapsed.record(&writes);
        assert_eq!((evaluations.get(), writes.0.get()), (1, 2));
    });
    let [initial, update] = probe.values.take();
    assert_eq!(initial.fields, BTreeMap::from([("attempt", U64(1))]));
    assert_eq!(update.fields, BTreeMap::from([("elapsed", U64(2))]));
    probe.check(&[New("active", None), Update("active"), Close("active")]);
}

struct RequestId;

impl Loggable for RequestId {
    type Policy = Rules<Sensitive, Correlate>;

    fn write_visible(&self, _: &mut Visible<'_>) -> RenderResult {
        panic!("the request ID must remain hidden")
    }
}

impl CorrelationInput for RequestId {
    const DOMAIN: &'static str = "test/span-request/v1";

    fn encode(&self, input: &mut CorrelationWriter<'_>) -> RenderResult {
        input.component(b"fixture request ID")
    }
}

#[test]
fn native_fields_share_projection_across_creation_updates_and_events() {
    vl::install_strict().unwrap();
    let probe = Probe::default();
    let id = RequestId;
    let tag = vl::render(vl::current(), &id);
    assert!(tag.starts_with("tag:"));
    let line = probe.run(|| {
        let description = String::from("initial sentinel");
        let line = line!() + 1;
        let (work, fields) = vl::span!(target: "transport", INFO, "invocation";
            attempt = 2_u16, streaming = true, description, id,
            label = public!(String::from("tcp").as_str(), "Known transport sentinel"),
            input_tokens: u64, output_tokens: u64, hidden: sensitive!(str),
            code: sensitive!(u64), same_id: RequestId,
        );
        fields.input_tokens.record(&3);
        fields.hidden.record("late sentinel");
        fields.code.record(&42);
        fields.same_id.record(&id);
        work.in_scope(|| vl::info!("finished"; id));
        assert_eq!(description, "initial sentinel");
        line
    });
    let observations = probe.values.take::<6>();
    let observed = format!("{observations:?}");
    for raw in [
        "initial sentinel",
        "late sentinel",
        "Known transport sentinel",
        "fixture request ID",
    ] {
        assert!(!observed.contains(raw));
    }
    let [initial, count, hidden, code, same, event] = observations;
    let metadata = initial.metadata;
    assert_eq!(metadata.name(), "invocation");
    assert_eq!(metadata.target(), "transport");
    assert_eq!(*metadata.level(), Level::INFO);
    assert_eq!(metadata.line(), Some(line));
    assert_eq!(metadata.file(), Some(file!()));
    assert_eq!(metadata.module_path(), Some(module_path!()));
    assert_eq!(metadata.fields().len(), 10);
    assert!(metadata.fields().field("output_tokens").is_some());
    assert_eq!(
        initial.fields,
        BTreeMap::from([
            ("attempt", U64(2)),
            ("streaming", Bool(true)),
            ("description", Text(REDACTED.to_owned())),
            ("id", Text(tag.clone())),
            ("label", Text("tcp".to_owned())),
        ])
    );
    assert_eq!(count.fields, BTreeMap::from([("input_tokens", U64(3))]));
    assert_eq!(
        hidden.fields,
        BTreeMap::from([("hidden", Text(REDACTED.to_owned()))])
    );
    assert_eq!(
        code.fields,
        BTreeMap::from([("code", Text(REDACTED.to_owned()))])
    );
    assert_eq!(
        same.fields,
        BTreeMap::from([("same_id", Text(tag.clone()))])
    );
    assert_eq!(
        event.fields,
        BTreeMap::from([("message", Text("finished".to_owned())), ("id", Text(tag))])
    );
}

#[test]
fn explicit_parents_select_their_dispatcher_before_filtering() {
    let owner = Probe::default();
    let caller = Probe::default();
    let origin = registry()
        .with(owner.clone())
        .with(filter_fn(|m| m.name() != "denied"));
    let local = registry()
        .with(caller.clone())
        .with(filter_fn(|m| m.name() != "remote"));
    let ancestor = with_default(origin, || vl::span!(INFO, "ancestor"));
    with_default(local, || {
        vl::span!(INFO, "caller").in_scope(|| {
            let calls = Cell::new(0);
            let parent = || {
                calls.set(calls.get() + 1);
                &ancestor
            };
            let (remote, fields) = vl::span!(target: "transport", parent: parent(),
                INFO, "remote"; attempt = 1_u64, count: u64);
            assert_eq!(calls.get(), 1);
            assert!(!remote.is_disabled());
            remote.in_scope(|| vl::info!("finished"));
            // The last setter closes the child while the caller's registry
            // has a live, unrelated span with the same ID as the parent.
            let count = fields.count.clone();
            drop((remote, fields));
            count.record(&7);

            let denied = vl::span!(parent: &ancestor, INFO, "denied"; value = calls.replace(99));
            assert!(denied.is_disabled());
            assert_eq!(calls.get(), 1);
            drop(vl::span!(INFO, "contextual"));
            drop(vl::span!(parent: None, DEBUG, "root"));
            vl::info!("restored");
        });
    });
    drop(ancestor);
    owner.check(&[
        New("ancestor", None),
        New("remote", Some("ancestor")),
        Enter("remote"),
        Deliver(Some("remote")),
        Exit("remote"),
        Update("remote"),
        Close("remote"),
        Close("ancestor"),
    ]);
    let [_, initial, _, update] = owner.values.take();
    assert_eq!(initial.metadata.target(), "transport");
    assert_eq!(initial.fields, BTreeMap::from([("attempt", U64(1))]));
    assert_eq!(update.fields, BTreeMap::from([("count", U64(7))]));
    caller.check(&[
        New("caller", None),
        Enter("caller"),
        New("contextual", Some("caller")),
        Close("contextual"),
        New("root", None),
        Close("root"),
        Deliver(Some("caller")),
        Exit("caller"),
        Close("caller"),
    ]);
}

// The unrelated span must survive the handoff. Each event logged after
// returning from the original dispatcher must reach this worker again.
#[expect(clippy::disallowed_methods, reason = "the function joins the thread")]
fn on_worker(restored_events: usize, work: impl FnOnce() + Send + 'static) {
    thread::spawn(move || {
        let worker = Probe::default();
        worker.run(|| vl::span!(INFO, "worker").in_scope(work));
        let mut expected = vec![New("worker", None), Enter("worker")];
        expected.extend((0..restored_events).map(|_| Deliver(Some("worker"))));
        expected.extend([Exit("worker"), Close("worker")]);
        worker.check(&expected);
    })
    .join()
    .unwrap();
}

#[test]
fn current_restores_the_original_dispatcher_even_without_a_current_span() {
    let owner = Probe::default();
    let (idle, captured) = owner.run(|| {
        let idle = Span::current();
        assert!(idle.is_disabled());
        assert!(Span::none().is_disabled());
        let captured = vl::span!(INFO, "origin").in_scope(Span::current);
        assert!(!captured.is_disabled());
        (idle, captured)
    });
    on_worker(1, move || {
        idle.in_scope(|| vl::info!("outside"));
        captured.in_scope(|| {
            vl::span!(INFO, "nested").in_scope(|| vl::info!("inside"));
        });
        vl::info!("restored");
    });
    owner.check(&[
        New("origin", None),
        Enter("origin"),
        Exit("origin"),
        Deliver(None),
        Enter("origin"),
        New("nested", Some("origin")),
        Enter("nested"),
        Deliver(Some("nested")),
        Exit("nested"),
        Close("nested"),
        Exit("origin"),
        Close("origin"),
    ]);
}

// Log on destruction even when the executor never polled the future.
struct Task {
    id: u8,
    started: bool,
}

impl Task {
    fn new(id: u8) -> Self {
        Self { id, started: false }
    }
}

impl Future for Task {
    type Output = u8;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<u8> {
        vl::info!("poll {id}", id = self.id);
        if self.started {
            Poll::Ready(self.id)
        } else {
            self.started = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        vl::info!("drop {id}", id = self.id);
    }
}

#[test]
fn polling_and_cancellation_follow_the_span_across_workers() {
    let owner = Probe::default();
    let span = owner.run(|| {
        let parent = vl::span!(INFO, "origin");
        vl::span!(parent: &parent, INFO, "work")
    });
    let unpolled = span.instrument(Task::new(1));
    let mut cancelled = Box::pin(span.instrument(async { Task::new(2).await }));
    let mut moved = Box::pin(span.instrument(Task::new(3)));
    drop(span);

    let mut cx = Context::from_waker(Waker::noop());
    let mut expected = vec![New("origin", None), New("work", Some("origin"))];
    let interval = || [Enter("work"), Deliver(Some("work")), Exit("work")];
    assert!(cancelled.as_mut().poll(&mut cx).is_pending());
    expected.extend(interval());
    assert!(moved.as_mut().poll(&mut cx).is_pending());
    expected.extend(interval());
    // A suspension must release the scope before a different task can run.
    owner.check(&expected);

    on_worker(4, move || {
        drop(unpolled);
        vl::info!("after unpolled");
        drop(cancelled);
        vl::info!("after cancellation");
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(moved.as_mut().poll(&mut cx), Poll::Ready(3));
        vl::info!("after completion");
        drop(moved);
        vl::info!("after destruction");
    });

    for _ in 0..4 {
        expected.extend(interval());
    }
    expected.extend([Close("work"), Close("origin")]);
    owner.check(&expected);
    let [_, _, messages @ ..] = owner.values.take::<8>();
    let expected = ["poll 2", "poll 3", "drop 1", "drop 2", "poll 3", "drop 3"];
    for (message, text) in messages.iter().zip(expected) {
        assert_eq!(message.fields["message"], Text(text.to_owned()));
    }
}
