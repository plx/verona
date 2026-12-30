//! A competing filter can register while the first callsite is being cached (#1147).

use std::{
    env,
    process::Command,
    sync::{Mutex, mpsc},
    thread,
    time::Duration,
};

use tracing::{
    Event, Level, Metadata, callsite::Callsite, dispatcher::with_default, metadata::Kind,
    subscriber::Interest,
};
use verona_model::id::{IdGen, SequentialIdGen};

use super::{
    Base, CONTENT_TARGET, Layer, LogConfig,
    tests::{capture, stray_content},
};
use crate::export::Writer;

const LIMIT: Duration = Duration::from_secs(10);
const CASE: &str = "VERONA_TEST_SCOPED_REGISTRATION";

// Only the first visit pauses. Registering the next dispatcher visits
// the same callsite again before the first visit can return.
struct Pause(Mutex<Option<mpsc::Sender<mpsc::Sender<()>>>>);

impl Layer<Base> for Pause {
    fn register_callsite(&self, _: &'static Metadata<'static>) -> Interest {
        let ready = self.0.lock().unwrap().take();
        if let Some(notify) = ready {
            let (release, resume) = mpsc::channel();
            notify.send(release).unwrap();
            resume.recv_timeout(LIMIT).expect("second dispatch ready");
        }
        Interest::always()
    }
}

fn config(on: bool) -> LogConfig {
    let root = if on { "trace" } else { "warn" };
    LogConfig {
        // Keep the process level high enough to reach the target filters.
        filter: Some(format!("trace,verona_telemetry::span={root}")),
        ..LogConfig::default()
    }
}

fn writer(expected: bool) {
    let mut read = false;
    let tools = std::iter::once_with(|| {
        read = true;
        "read"
    });
    let session = SequentialIdGen::new().next_id();
    let active = Writer::for_session(None, session, tools).is_some();
    assert_eq!((active, read), (expected, expected));
}

fn diagnostic() {
    verona_log::trace!(target: "verona_telemetry::span", "registration diagnostic");
}

fn race(event: bool, on: bool) {
    let initial = config(on);
    let filter = initial.env_filter(&initial.resolve_filter(None)).unwrap();
    let (notify, ready) = mpsc::channel();
    let first = LogConfig::dispatch(filter, vec![Box::new(Pause(Mutex::new(Some(notify))))]);
    thread::scope(|scope| {
        let worker = scope.spawn(|| {
            with_default(&first, || {
                if event {
                    diagnostic();
                } else {
                    writer(on);
                }
            });
        });
        let release = ready.recv_timeout(LIMIT).expect("cold registration");
        let out = capture(&config(!on), None, || {
            release.send(()).unwrap();
            worker.join().unwrap();
            if event {
                diagnostic();
            } else {
                writer(!on);
            }
        });
        if event {
            assert_eq!(out.contains("registration diagnostic"), !on);
        }
    });
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the registration race requires a fresh process and a private test case selector, and the test joins its thread"
)]
fn each_scope_uses_its_own_filter_on_concurrent_first_use() {
    let cases = [
        "writer-off",
        "writer-on",
        "event-off",
        "event-on",
        "unobserved",
    ];
    if let Ok(case) = env::var(CASE) {
        assert!(cases.contains(&case.as_str()));
        if case == "unobserved" {
            capture(&config(true), None, || {
                thread::spawn(|| writer(false)).join().unwrap();
                writer(true);
            });
        } else {
            race(case.starts_with("event"), case.ends_with("-on"));
        }
        return;
    }
    let test = thread::current();
    let name = test.name().expect("test name");
    for case in cases {
        let child = Command::new(env::current_exe().unwrap())
            .args(["--exact", name])
            .env_clear()
            .env(CASE, case)
            .output()
            .unwrap();
        assert!(child.status.success(), "{case}: {child:?}");
        assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
    }
}

#[test]
fn a_dynamic_trace_directive_cannot_turn_on_content() {
    let config = LogConfig {
        filter: Some(format!(
            "info,[verbose]=trace,{CONTENT_TARGET}::child=trace"
        )),
        ..LogConfig::default()
    };
    let out = capture(&config, None, || {
        tracing::info_span!("verbose").in_scope(|| {
            verona_log::trace!(target: "verona::context", "ordinary diagnostic");
            stray_content();
            tracing::trace!(target: "verona::content::child", "synthetic-child");
        });
    });
    assert!(out.contains("ordinary diagnostic"), "{out}");
    assert!(!out.contains(CONTENT_TARGET), "{out}");
    assert!(!out.contains("synthetic-raw-content"), "{out}");
    assert!(!out.contains("synthetic-child"), "{out}");
}

#[test]
fn direct_event_delivery_cannot_turn_on_content() {
    let out = capture(&config(true), None, || {
        diagnostic();
        // A callsite that cached unconditional interest skips enabled.
        let site = tracing::callsite! {
            name: "direct",
            kind: Kind::EVENT,
            target: CONTENT_TARGET,
            level: Level::TRACE,
            fields: content
        };
        let meta = site.metadata();
        Event::dispatch(meta, &meta.fields().value_set_all(&[Some(&"direct-input")]));
    });
    assert!(out.contains("registration diagnostic"), "{out}");
    assert!(!out.contains("direct-input"), "{out}");
    assert!(!out.contains(CONTENT_TARGET), "{out}");
}

#[test]
fn a_more_verbose_span_can_enable_its_children() {
    let config = LogConfig {
        filter: Some("error,other=trace,[session]=warn".into()),
        ..LogConfig::default()
    };
    let session = SequentialIdGen::new().next_id();
    let out = capture(&config, None, || {
        crate::span::session_span(session).in_scope(|| tracing::warn!("nested warning"));
        tracing::warn!("outside");
    });
    assert!(out.contains(&session.to_string()));
    assert!(out.contains("nested warning"));
    assert!(!out.contains("outside"));
    let config = LogConfig {
        filter: Some("error,[gate{active=true}]=info".into()),
        ..LogConfig::default()
    };
    let out = capture(&config, None, || {
        for active in [false, true] {
            tracing::debug_span!("gate", active).in_scope(|| tracing::info!("child"));
        }
        let delayed = tracing::debug_span!("gate", active = tracing::field::Empty);
        delayed.in_scope(|| tracing::info!("before record"));
        #[expect(
            clippy::disallowed_methods,
            reason = "test the subscriber's reaction to a native span update"
        )]
        delayed.record("active", true);
        delayed.in_scope(|| tracing::info!("after record"));
        tracing::info!("outside");
    });
    assert_eq!(out.matches("child").count(), 1);
    assert!(out.contains("active=true"));
    assert!(!out.contains("before record"));
    assert!(out.contains("after record"));
    assert!(!out.contains("outside"));
}

#[test]
fn a_dispatcher_without_sinks_does_no_local_work() {
    let no_sinks = LogConfig {
        stderr: None,
        ..config(true)
    };
    capture(&config(true), None, || {
        writer(true);
        capture(&no_sinks, None, || writer(false));
        writer(true);
    });
}
