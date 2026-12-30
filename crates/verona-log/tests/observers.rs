//! Capture native values before a scoped sink has a chance to change them (#1062).
#![cfg(test)]

#[path = "support/observer.rs"]
mod observer;

use std::{cell::Cell, collections::BTreeMap, sync::Mutex};

use observer::{
    Capture,
    Datum::{Bool, F64, I64, Text, U64},
};
use serde_json::json;
use tracing::{Level, subscriber::with_default};
use tracing_subscriber::{filter::filter_fn, fmt::MakeWriter, layer::SubscriberExt};
use verona_log::{
    self as vl, CorrelationInput, CorrelationWriter, Loggable, Numeric, Placeholder, RenderResult,
    Visible,
    policy::{Correlate, Public, Rules, Sensitive},
};
use verona_types::secret::REDACTED;

#[test]
fn native_events_use_the_scoped_dispatch_and_real_callsite_metadata() {
    let capture = Capture::default();
    let calls = Cell::new(0);
    let next = || {
        calls.set(calls.get() + 1);
        calls.get()
    };
    let accepted = || {
        vl::event!(target: "routed", INFO, "first {n}", n = next(); accepted = next());
    };
    // The very same callsite must work when a dispatcher appears later.
    accepted();
    assert_eq!(calls.get(), 0);
    let filter = filter_fn(|meta| {
        meta.target() != "routed"
            || (meta.is_event()
                && *meta.level() == Level::INFO
                && meta.fields().field("message").is_some()
                && meta.fields().field("accepted").is_some())
    });
    let subscriber = tracing_subscriber::registry()
        .with(capture.clone())
        .with(filter);
    with_default(subscriber, || {
        vl::info!(target: "routed", "denied {n}", n = next(); denied = next());
        vl::warn!(target: "routed", "denied {n}", n = next(); accepted = next());
        vl::log!(INFO, "plain {n}", n = next());
        assert_eq!(calls.get(), 0, "an inactive site evaluated an argument");
        accepted();
        assert_eq!(calls.get(), 2);
        let [event] = capture.take();
        assert_eq!(event.metadata.target(), "routed");
        assert_eq!(
            event.fields,
            BTreeMap::from([
                ("message", Text("first 1".to_owned())),
                ("accepted", I64(2)),
            ])
        );
        check_levels(&capture);
        check_bindings(&capture);
        check_extensions(&capture);
        check_identity(&capture);
    });
    // Keep registration sequential. This test starts without a dispatcher.
    check_json();
}

fn check_levels(capture: &Capture) {
    use vl::debug as diagnostic;

    vl::trace!("TRACE");
    diagnostic!("DEBUG");
    vl::info!("INFO");
    vl::warn!("WARN");
    vl::error!("ERROR");

    let levels = [
        Level::TRACE,
        Level::DEBUG,
        Level::INFO,
        Level::WARN,
        Level::ERROR,
    ];
    for (event, level) in capture.take::<5>().into_iter().zip(levels) {
        assert_eq!(*event.metadata.level(), level);
        assert_eq!(event.metadata.target(), module_path!());
        assert_eq!(
            event.fields,
            BTreeMap::from([("message", Text(level.to_string()))])
        );
    }
}

struct Number<'a>(u16, &'a Cell<usize>);

impl Loggable for Number<'_> {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        self.1.set(self.1.get() + 1);
        self.0.write_visible(out)
    }
}

impl Numeric for Number<'_> {
    type Primitive = u16;
}

fn check_bindings(capture: &Capture) {
    let writes = Cell::new(0);
    let mut order = Vec::new();
    let mut number = |value| {
        order.push(value);
        Number(value, &writes)
    };
    let r#type = true;
    let confidential = String::from("unpublished sample");
    let source = line!() + 1;
    vl::event!(target: "typed", DEBUG, "{second} {first:04X} {first} {second:08}",
        first = number(42), second = sensitive!(number(8));
        field = number(3), hidden = sensitive!(number(4)), r#type, confidential,
        label = public!(String::from("tcp").as_str(), "Transport reason sentinel"),
        owned = public!(String::from("unix"), "Transport reason sentinel"),
        target = 1, level = 2, file = 3, line = 4, parent = 5, name = 6, module_path = 7,
    );
    assert_eq!(order, [42, 8, 3, 4]);
    assert_eq!(writes.get(), 2, "each visible binding is projected once");
    assert_eq!(confidential, "unpublished sample");
    let [event] = capture.take();
    assert_eq!(*event.metadata.level(), Level::DEBUG);
    assert_eq!(event.metadata.target(), "typed");
    assert_eq!(event.metadata.line(), Some(source));
    assert_eq!(event.metadata.file(), Some(file!()));
    assert_eq!(event.metadata.module_path(), Some(module_path!()));
    assert_eq!(
        event.fields,
        BTreeMap::from([
            ("message", Text(format!("{REDACTED} 002A 42 {REDACTED}"))),
            ("field", U64(3)),
            ("hidden", Text(REDACTED.to_owned())),
            ("type", Bool(true)),
            ("confidential", Text(REDACTED.to_owned())),
            ("label", Text("tcp".to_owned())),
            ("owned", Text("unix".to_owned())),
            ("target", I64(1)),
            ("level", I64(2)),
            ("file", I64(3)),
            ("line", I64(4)),
            ("parent", I64(5)),
            ("name", I64(6)),
            ("module_path", I64(7)),
        ])
    );
    for sentinel in ["Transport reason sentinel", &confidential] {
        assert!(!format!("{event:?}").contains(sentinel));
    }
}

fn check_extensions(capture: &Capture) {
    // A blanket caller method by value takes precedence over a borrowed method.
    trait Extension {
        fn native(self) -> &'static str;
        #[expect(
            clippy::wrong_self_convention,
            reason = "#1062 reproduce a caller method outranking the borrowed as_str"
        )]
        fn as_str(self) -> &'static str;
    }
    impl<T> Extension for T {
        fn native(self) -> &'static str {
            "foreign field"
        }
        fn as_str(self) -> &'static str {
            "foreign message"
        }
    }
    assert_eq!(
        (1.native(), 1.as_str()),
        ("foreign field", "foreign message")
    );
    vl::info!("native"; answer = 42_u16);
    let [event] = capture.take();
    assert_eq!(event.fields["message"], Text("native".to_owned()));
    assert_eq!(event.fields["answer"], U64(42));
}

struct Ticket(Cell<usize>);

impl Loggable for Ticket {
    type Policy = Rules<Sensitive, Correlate>;

    fn write_visible(&self, _: &mut Visible<'_>) -> RenderResult {
        panic!("no observer may receive the original ID")
    }
}

impl CorrelationInput for Ticket {
    const DOMAIN: &'static str = "test/booking/v1";

    fn encode(&self, input: &mut CorrelationWriter<'_>) -> RenderResult {
        self.0.set(self.0.get() + 1);
        input.component(b"synthetic issuer")?;
        input.component(b"booking sentinel")
    }
}

impl Placeholder for Ticket {
    const PLACEHOLDER: &'static str = "<booking>";
}

fn check_identity(capture: &Capture) {
    let ticket = Ticket(Cell::new(0));
    vl::info!("{ticket}", ticket; id = &ticket);
    let [early] = capture.take();
    assert_eq!(early.fields["message"], Text(REDACTED.to_owned()));
    assert_eq!(early.fields["id"], Text(REDACTED.to_owned()));
    assert_eq!(ticket.0.get(), 0);

    vl::install_strict().unwrap();
    let tag = vl::render(vl::current(), &ticket);
    assert!(tag.starts_with("tag:"));
    assert_eq!(ticket.0.replace(0), 1);
    vl::info!("ticket {ticket} {ticket}", ticket;
        id = &ticket, masked = sensitive!(ticket),
        fixed = fallback!(ticket, placeholder, "Only the booking category"),
    );
    let [event] = capture.take();
    assert_eq!(ticket.0.get(), 2);
    assert_eq!(
        event.fields,
        BTreeMap::from([
            ("message", Text(format!("ticket {tag} {tag}"))),
            ("id", Text(tag)),
            ("masked", Text(REDACTED.to_owned())),
            ("fixed", Text(Ticket::PLACEHOLDER.to_owned())),
        ])
    );
}

fn check_json() {
    static JSON: Mutex<Vec<u8>> = Mutex::new(Vec::new());
    let capture = Capture::default();
    let json = tracing_subscriber::fmt::layer()
        .json()
        .without_time()
        .with_writer(|| JSON.make_writer());
    let subscriber = tracing_subscriber::registry()
        .with(capture.clone())
        .with(json);
    let upper = i128::from(u64::MAX);
    let fraction = 1.2_f32;
    let path = "private\nlabel";
    with_default(subscriber, || {
        vl::info!(target: "numeric", "count {n:04X}\n\t{{ok}}", n = 42_u16;
            count = 42_u16, active = true, small = 7_u128, signed = -3_i128,
            upper, above = upper + 1, below = i128::from(i64::MIN) - 1,
            large = u128::MAX, fraction, zero = -0.0_f64, nan = f32::NAN,
            plus = f64::INFINITY, minus = f32::NEG_INFINITY, path,
            text = public!("quoted \"label\"\n\t", "Only a known fixture"),
        );
    });
    let [event] = capture.take();
    assert_eq!(event.fields["signed"], I64(-3));
    assert_eq!(event.fields["small"], U64(7));
    assert_eq!(event.fields["upper"], U64(u64::MAX));
    assert_eq!(event.fields["fraction"], F64(f64::from(fraction)));
    assert!(matches!(event.fields["zero"], F64(n) if n.is_sign_negative()));

    let bytes = JSON.lock().unwrap();
    let decoded: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        decoded["fields"],
        json!({
            "message": "count 002A\\n\\t{ok}",
            "count": 42, "active": true, "small": 7, "signed": -3,
            "upper": u64::MAX, "above": (upper + 1).to_string(),
            "below": (i128::from(i64::MIN) - 1).to_string(), "large": u128::MAX.to_string(),
            "fraction": f64::from(fraction), "zero": -0.0, "nan": "NaN",
            "plus": "inf", "minus": "-inf", "path": REDACTED,
            "text": "quoted \"label\"\\n\\t",
        })
    );
}
