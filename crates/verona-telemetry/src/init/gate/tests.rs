//! A log that ends while a line is in progress (#1538). Each test has a gate
//! of its own, because a gate never opens again.

use std::io::{self, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use tracing::dispatcher::with_default;

use super::Gate;
use crate::init::tests::Capture;
use crate::init::{FileSink, LogConfig, LogFormat};

fn json() -> LogConfig {
    LogConfig {
        stderr: Some(LogFormat::Json),
        ..LogConfig::default()
    }
}

/// Stops the first line in the middle: says so on `half`, and writes the rest
/// once `rest` allows it.
struct Held {
    sink: Capture,
    pause: Option<(Sender<()>, Receiver<()>)>,
}

impl Write for Held {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some((half, rest)) = self.pause.take() else {
            return self.sink.write(buf);
        };
        let (start, end) = buf.split_at(buf.len() / 2);
        self.sink.write_all(start)?;
        half.send(()).map_err(io::Error::other)?;
        rest.recv().map_err(io::Error::other)?;
        self.sink.write_all(end)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn closing_finishes_the_line_in_progress_and_starts_no_other() {
    static GATE: Gate = Gate::new();
    let sink = Capture::default();
    let (half, reached) = channel();
    let (release, rest) = channel();
    let pause = Mutex::new(Some((half, rest)));
    let writer = {
        let sink = sink.clone();
        move || Held {
            sink: sink.clone(),
            pause: pause.lock().unwrap_or_else(PoisonError::into_inner).take(),
        }
    };
    let log = json()
        .build_inner(writer, false, None, Some(&GATE))
        .unwrap();
    thread::scope(|scope| {
        // Dropped if an assertion fails, so that the writer ends too.
        let release = release;
        scope.spawn(|| with_default(&log, || verona_log::info!("in progress")));
        reached.recv().unwrap();
        // A line that never ends cannot hold up the end of the process.
        assert!(!GATE.close(Duration::ZERO), "a line is in progress");
        let cut = sink.text();
        assert!(!cut.is_empty() && !cut.contains('\n'), "{cut}");
        // The thread that closed the gate can log too. It does not wait.
        with_default(&log, || verona_log::info!("too late"));
        assert_eq!(sink.text(), cut);
        release.send(()).unwrap();
        assert!(GATE.close(Duration::MAX), "the line has ended");
        // What the log holds if the process exits now.
        let text = sink.text();
        assert!(text.ends_with('\n'), "{text}");
        let event: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(event["fields"]["message"], "in progress");
    });
}

#[test]
fn both_sinks_end_together() {
    static GATE: Gate = Gate::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let config = LogConfig {
        file: Some(FileSink::json(&path)),
        ..json()
    };
    let sink = Capture::default();
    let log = config
        .build_inner(sink.clone(), false, None, Some(&GATE))
        .unwrap();
    with_default(&log, || {
        verona_log::info!("before");
        assert!(GATE.close(Duration::ZERO));
        verona_log::info!("after");
    });
    for text in [sink.text(), std::fs::read_to_string(path).unwrap()] {
        assert!(text.contains("before") && !text.contains("after"), "{text}");
    }
}

/// Panics instead of writing.
struct Broken;

impl Write for Broken {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        panic!("synthetic sink failure");
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_panic_ends_its_line() {
    static GATE: Gate = Gate::new();
    let log = json()
        .build_inner(|| Broken, false, None, Some(&GATE))
        .unwrap();
    let logged = catch_unwind(AssertUnwindSafe(|| {
        with_default(&log, || verona_log::info!("lost"));
    }));
    assert!(logged.is_err(), "the sink panics");
    assert!(GATE.close(Duration::ZERO), "no line is in progress");
}

#[test]
fn a_waiting_close_ends_with_the_last_line() {
    let gate = Gate::new();
    let lines = [gate.enter().unwrap(), gate.enter().unwrap()];
    thread::scope(|scope| {
        let closing = scope.spawn(|| gate.close(Duration::MAX));
        // Nothing starts once `close` has the gate.
        while gate.enter().is_some() {
            thread::yield_now();
        }
        for line in lines {
            assert!(!closing.is_finished(), "a line is in progress");
            drop(line);
        }
        assert!(closing.join().unwrap(), "both lines have ended");
    });
}
