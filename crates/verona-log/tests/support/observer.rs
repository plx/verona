//! Observe the first typed delivery before any sink or scrubber (#1062, #1063).

use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex},
};

use tracing::{
    Event, Metadata, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{Layer, layer::Context};

#[derive(Debug, PartialEq)]
pub(super) enum Datum {
    I64(i64),
    U64(u64),
    F64(f64),
    Bool(bool),
    Text(String),
}

#[derive(Debug)]
pub(super) struct Observation {
    pub(super) metadata: &'static Metadata<'static>,
    pub(super) fields: BTreeMap<&'static str, Datum>,
}

impl Observation {
    fn insert(&mut self, field: &Field, datum: Datum) {
        let previous = self.fields.insert(field.name(), datum);
        assert!(previous.is_none(), "duplicate delivery for {field}");
    }
}

impl Visit for Observation {
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.insert(field, Datum::I64(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.insert(field, Datum::U64(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.insert(field, Datum::F64(value));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.insert(field, Datum::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.insert(field, Datum::Text(value.to_owned()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        // Only LogTracer passes a completed record as fmt::Arguments.
        // Native messages and fields must arrive through typed methods.
        assert_eq!((self.metadata.target(), field.name()), ("log", "message"));
        self.record_str(field, &format!("{value:?}"));
    }
}

#[derive(Clone, Default)]
pub(super) struct Capture(Arc<Mutex<Vec<Observation>>>);

impl Capture {
    pub(super) fn push(&self, observation: Observation) {
        self.0.lock().unwrap().push(observation);
    }

    pub(super) fn take<const N: usize>(&self) -> [Observation; N] {
        let events = std::mem::take(&mut *self.0.lock().unwrap());
        events.try_into().expect("unexpected observation count")
    }
}

impl<S: Subscriber> Layer<S> for Capture {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut observation = Observation {
            metadata: event.metadata(),
            fields: BTreeMap::new(),
        };
        event.record(&mut observation);
        assert_eq!(
            observation.metadata.fields().len(),
            observation.fields.len()
        );
        self.push(observation);
    }
}
