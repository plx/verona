//! Global subscriber and checked log bridge (#1064, #1065, #1074). This test
//! needs a fresh process because neither installation can be replaced.

use verona_log as vl;
use verona_telemetry::init::{FileSink, InitError, LogConfig};
use verona_types::secret::REDACTED;

#[derive(vl::Loggable)]
#[loggable(sensitive, correlate, reason = "Join delivery attempts in one process")]
struct Receipt(String);

impl vl::CorrelationInput for Receipt {
    const DOMAIN: &'static str = "test/receipt/v1";

    fn encode(&self, input: &mut vl::CorrelationWriter<'_>) -> vl::RenderResult {
        input.component(self.0.as_bytes())
    }
}

impl vl::Placeholder for Receipt {
    // A broken placeholder must not introduce a second log line.
    const PLACEHOLDER: &'static str = "invalid\nplaceholder";
}

#[test]
fn init_installs_once() {
    let early = vl::current();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.jsonl");
    let config = LogConfig {
        filter: Some(
            "info,notify=trace,notify::inotify=trace,notify_client=trace,[delivery]=trace".into(),
        ),
        stderr: None,
        file: Some(FileSink::json(&path)),
        ..LogConfig::default()
    };
    verona_telemetry::init(&config).expect("first install succeeds");
    assert!(tracing::dispatcher::has_been_set());
    assert!(log::log_enabled!(log::Level::Info));
    let err = verona_telemetry::init(&config).expect_err("second install fails");
    assert!(matches!(err, InitError::AlreadyInitialized(_)), "{err}");
    // An embedded subscriber never claims process privacy, even on retry.
    assert!(std::ptr::eq(early, vl::current()));
    let sample = "synthetic-private";
    let receipt = Receipt("synthetic-receipt".into());
    vl::log!(INFO, "before {sample} {receipt}", sample, receipt);
    vl::install_strict().unwrap();
    let (span, late) = vl::span!(INFO, "delivery"; receipt, oversized: Receipt);
    late.oversized
        .record(&Receipt("oversized-sentinel".repeat(100)));
    span.in_scope(|| {
        let attempt = 7_u32;
        vl::log!(INFO, "bridged {receipt} {attempt:03}", receipt, attempt);
        vl::info!("after"; sample, receipt, attempt,
            kind = fallback!(receipt, placeholder, "Show only the receipt kind"));
        // Watchers can log raw filenames before our callback sees the event.
        vl::trace!(target: "notify::inotify", "watcher open");
        vl::warn!(target: "notify::poll", "watcher scan");
        vl::warn!(target: "notify", "watcher root");
        vl::trace!(target: "notify_client", "neighbor");
    });
    let text = std::fs::read_to_string(path).unwrap();
    for sentinel in [sample, "synthetic-receipt", "oversized-sentinel", "invalid"] {
        assert!(!text.contains(sentinel), "{text}");
    }
    let events: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    // One line per permitted call, including the bridged records.
    assert_eq!(events.len(), 4, "{text}");
    assert_eq!(events[3]["fields"]["message"], "neighbor");
    assert_eq!(
        events[0]["fields"]["message"],
        format!("before {REDACTED} {REDACTED}")
    );
    let fields = &events[2]["fields"];
    let tag = fields["receipt"].as_str().unwrap();
    assert!(tag.starts_with("tag:"));
    assert_eq!(tag.len(), 36);
    assert_eq!(events[1]["fields"]["message"], format!("bridged {tag} 007"));
    assert!(events[1]["fields"].get("attempt").is_none());
    assert_eq!(fields["message"], "after");
    assert_eq!(fields["attempt"], 7);
    assert_eq!(fields["sample"], REDACTED);
    assert_eq!(fields["kind"], REDACTED);
    for event in &events[1..] {
        assert_eq!(event["span"]["receipt"], tag);
        assert_eq!(event["span"]["oversized"], REDACTED);
    }
}
