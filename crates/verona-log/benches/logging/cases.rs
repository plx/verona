//! The same single-threaded event workload for both measurements (#1065).

use std::{
    cell::Cell,
    fmt,
    hint::black_box,
    io,
    sync::atomic::{AtomicU32, Ordering},
};

use tracing::{
    Event, Level,
    field::{Field, Visit},
};
use tracing_subscriber::{
    Layer, Registry,
    filter::LevelFilter,
    layer::{Context, SubscriberExt},
};
use verona_log::{self as vl, CorrelationInput, CorrelationWriter, Loggable, RenderResult};
use verona_types::secret::REDACTED;

#[derive(Loggable)]
#[loggable(
    transparent,
    sensitive,
    correlate,
    reason = "Link repeats of the synthetic benchmark ID"
)]
struct BenchmarkId(&'static str);

impl CorrelationInput for BenchmarkId {
    const DOMAIN: &'static str = "verona/benchmark/v1";

    fn encode(&self, input: &mut CorrelationWriter<'_>) -> RenderResult {
        input.component(self.0.as_bytes())
    }
}

// Visit the literal message and one structured field without formatting,
// storing or allocating anything in the subscriber.
struct Fields(u8);

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        black_box((field.name(), value));
        self.0 += 1;
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        black_box((field.name(), value));
        self.0 += 1;
    }

    #[expect(
        clippy::panic,
        reason = "a field of another kind makes the measurement wrong, so it stops the benchmark"
    )]
    fn record_debug(&mut self, field: &Field, _: &dyn fmt::Debug) {
        panic!("unexpected debug representation for {field}");
    }
}

struct Observe;
static DELIVERED: AtomicU32 = AtomicU32::new(0);

impl Layer<Registry> for Observe {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, Registry>) {
        let mut fields = Fields(0);
        event.record(&mut fields);
        assert_eq!(fields.0, 2);
        DELIVERED.fetch_add(1, Ordering::Relaxed);
    }
}

// Keep dynamic calls outside the hot loop, including for disabled sites.
fn batch(emit: impl Fn()) -> impl Fn(u32) {
    move |iterations| {
        for _ in 0..iterations {
            emit();
        }
    }
}

pub(super) fn run(
    iterations: u32,
    mut measure: impl FnMut(&str, &str, &dyn Fn()) -> io::Result<()>,
) -> io::Result<()> {
    assert!(vl::install_strict().is_ok());
    let id = BenchmarkId("b8fb4f7a-b9db-4c85-b3eb-f95b2424c670");
    let tag = vl::render(vl::current(), &id);
    assert!(
        tag.starts_with("tag:") && tag.len() == 36,
        "tag unavailable"
    );
    let private = "fixture@example.invalid";
    assert_eq!(vl::render(vl::current(), private), REDACTED);
    let aggregate = (private, std::array::from_fn::<_, 32, _>(|i| i));
    let summary = vl::render(vl::current(), &aggregate);
    assert_eq!(
        summary,
        format!("({REDACTED}, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, …])")
    );

    let subscriber = tracing_subscriber::registry()
        .with(Observe)
        .with(LevelFilter::INFO);
    let _guard = tracing::subscriber::set_default(subscriber);
    let mut sample = |case: &str, emitter: &str, level, repeat: &dyn Fn(u32)| {
        repeat(1_024);
        DELIVERED.store(0, Ordering::Relaxed);
        measure(case, emitter, &|| repeat(iterations))?;
        let expected = if level == Level::DEBUG { 0 } else { iterations };
        assert_eq!(
            DELIVERED.load(Ordering::Relaxed),
            expected,
            "{case}/{emitter}"
        );
        Ok::<_, io::Error>(())
    };

    // Native tracing receives the same approved output, prepared before
    // measurement. The facade pays for projection on each enabled call.
    let reverse = std::env::args_os().skip(1).any(|arg| arg == "--reverse");
    macro_rules! compare {
        ($case:literal, $level:ident, $native:expr, $input:expr) => {{
            let native = batch(|| {
                tracing::event!(Level::$level, message = "sample", value = black_box($native));
            });
            let facade = batch(|| {
                vl::event!($level, "sample"; value = black_box($input));
            });
            let mut pair: [(&str, &dyn Fn(u32)); 2] = [("native", &native), ("facade", &facade)];
            if reverse {
                pair.reverse();
            }
            for (name, repeat) in pair {
                sample($case, name, Level::$level, repeat)?;
            }
        }};
    }

    let evaluations = Cell::new(0);
    let disabled_argument = || {
        evaluations.set(evaluations.get() + 1);
        42_u64
    };
    compare!("disabled", DEBUG, disabled_argument(), disabled_argument());
    assert_eq!(evaluations.get(), 0, "disabled event evaluated its field");
    compare!("scalar", INFO, 42_u64, 42_u64);
    compare!("masked", INFO, REDACTED, private);
    compare!("tagged", INFO, tag.as_str(), &id);
    compare!("aggregate", INFO, summary.as_str(), &aggregate);
    Ok(())
}
