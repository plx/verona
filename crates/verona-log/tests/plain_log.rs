//! A plain logger in a fresh process with no tracing dispatcher (#1062).
#![cfg(test)]

use std::{cell::Cell, sync::Mutex};

use log::{Level, LevelFilter, Log, Metadata, Record};
use verona_log::{
    self as vl, Loggable, RenderResult, Visible,
    policy::{Public, Rules},
};
use verona_types::secret::REDACTED;

struct Logger(Mutex<Vec<(u32, String, String)>>);

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() == Level::Info && matches!(metadata.target(), "plain" | module_path!())
    }

    fn log(&self, record: &Record<'_>) {
        assert!(
            self.enabled(record.metadata()),
            "disabled record reached logger"
        );
        assert_eq!(record.file(), Some(file!()));
        assert_eq!(record.module_path(), Some(module_path!()));
        self.0.lock().unwrap().push((
            record.line().unwrap(),
            record.target().to_owned(),
            record.args().to_string(),
        ));
    }

    fn flush(&self) {}
}

struct Masked;

impl Loggable for Masked {
    type Policy = Rules<Public>;

    fn write_visible(&self, _: &mut Visible<'_>) -> RenderResult {
        panic!("a masked record must not consult its source")
    }
}

#[test]
fn only_an_explicit_plain_record_reaches_a_plain_logger() {
    static LOGGER: Logger = Logger(Mutex::new(Vec::new()));
    log::set_logger(&LOGGER).unwrap();
    // Leave the global maximum open. Only the logger can reject the next sites.
    log::set_max_level(LevelFilter::Trace);
    let calls = Cell::new(0);
    let code = || {
        calls.set(calls.get() + 1);
        42_u16
    };

    // This has to be first, before tracing has ever seen a dispatcher.
    vl::info!(target: "plain", "tracing {n}", n = code());
    assert!(
        calls.get() == 0 && LOGGER.0.lock().unwrap().is_empty(),
        "tracing/log or tracing/log-always can forward native events to a plain logger"
    );

    let first = line!() + 1;
    vl::log!(target: "plain", INFO, "{n} {n:04X} {hidden}", n = code(), hidden = sensitive!(Masked));
    assert_eq!(calls.get(), 1);
    assert_eq!(
        *LOGGER.0.lock().unwrap(),
        [(first, "plain".to_owned(), format!("42 002A {REDACTED}"))]
    );

    vl::log!(target: "elsewhere", INFO, "{n}", n = code());
    vl::log!(target: "plain", ERROR, "{n}", n = code());
    assert_eq!(calls.get(), 1);

    let last = line!() + 1;
    vl::log!(
        INFO,
        "default\n{n} {private} {label}/{label}",
        n = code(),
        private = String::from("private"),
        label = public!(
            String::from("tcp").as_str(),
            "Only a synthetic transport label"
        )
    );
    assert_eq!(calls.get(), 2);
    let records = LOGGER.0.lock().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(
        records[1],
        (
            last,
            module_path!().to_owned(),
            format!("default\\n42 {REDACTED} tcp/tcp")
        )
    );
}
