//! Each gate combination owns a fresh subscriber, logger and policy (#1064, #1065, #1074).

use std::ffi::OsStr;
use std::{env, io, process::Command, sync::Arc, thread};

use tracing::dispatcher::{self, with_default};
use verona_log::{current, info, install_strict, render};
use verona_types::secret::{REDACTED, Secret};

use super::{
    InitError, LOG_PRIVATE_ENV_VAR, LogConfig, LogFormat, SecretList, WARNING, install,
    stderr_config,
};
use crate::init::{
    FileSink, init_strict,
    tests::{capture, stray_content},
};

const PRIVATE: &str = "synthetic-private";
const SENSITIVE: &str = "synthetic-sensitive";
const REGISTERED: &str = "synthetic-scrubber-probe";

fn observe(case: &str) {
    let early = current();
    let secrets = Arc::new(SecretList::new());
    assert!(secrets.add_credential(&Secret::new(REGISTERED)));
    let filter = format!(
        "trace,{}=trace,[transfer]=trace",
        verona_types::CONTENT_TARGET
    );
    let mut config = stderr_config(Some(filter), LogFormat::Json, secrets);
    // A cold event cannot claim the process policy. A previously used
    // scoped observer must independently rule out development disclosure.
    info!("early"; sample = PRIVATE);
    if case == "prior" {
        let before = capture(&config, None, || info!("scoped"; sample = PRIVATE));
        assert!(before.contains(REDACTED) && !before.contains(PRIVATE));
    }
    match case {
        "occupied" => dispatcher::set_global_default(tracing::Dispatch::none()).unwrap(),
        // try_init installs the global subscriber before it tries the bridge.
        "logger" => log::set_logger(log::logger()).unwrap(),
        "invalid" => config.filter = Some("invalid=not-a-level".into()),
        "strict" => install_strict().unwrap(),
        _ => {}
    }

    let mut warned = false;
    let directory = tempfile::tempdir().unwrap();
    let log_path = directory.path().join("both.log");
    let mut warn = |message: &'static str| {
        assert_eq!(message, WARNING);
        assert_eq!(render(current(), PRIVATE), REDACTED);
        warned = true;
        if case == "write" {
            return Err(io::Error::other("simulated failure"));
        }
        Ok(())
    };
    let result = match case {
        "scope" | "nested" | "worker" => {
            let scope = config.build_with_writer(io::sink, None).unwrap();
            with_default(&scope, || match case {
                "nested" => dispatcher::get_default(|_| install(&config, true, &mut warn)),
                "worker" => {
                    thread::scope(|s| s.spawn(|| install(&config, true, warn)).join().unwrap())
                }
                _ => install(&config, true, warn),
            })
        }
        "both" => {
            config.file = Some(FileSink::json(&log_path));
            install(&config, true, warn)
        }
        "file" => {
            config.file = Some(FileSink::json(directory.path()));
            config.stderr = None;
            init_strict(&config)
        }
        _ => install(&config, case != "pipe", warn),
    };
    match case {
        "occupied" | "logger" => assert!(matches!(result, Err(InitError::AlreadyInitialized(_)))),
        "invalid" => assert!(matches!(result, Err(InitError::InvalidFilter { .. }))),
        "file" => assert!(matches!(result, Err(InitError::OpenFile { .. }))),
        "write" => assert!(matches!(result, Err(InitError::Warning(_)))),
        "strict" => assert!(matches!(result, Err(InitError::Privacy(_)))),
        _ => result.unwrap(),
    }
    assert_eq!(warned, matches!(case, "reveal" | "write"));
    assert_eq!(render(early, PRIVATE), REDACTED);
    let expected = if case == "reveal" { PRIVATE } else { REDACTED };
    assert_eq!(render(current(), PRIVATE), expected);
    if matches!(case, "reveal" | "pipe") {
        crate::export::tests::only_reviewed_metadata_reaches_the_exporter();
    }
    let retry = install(&LogConfig::default(), true, |_| panic!("second warning"));
    assert!(matches!(retry, Err(InitError::Privacy(_))));
    assert_eq!(render(current(), PRIVATE), expected);
    let (work, fields) = verona_log::span!(INFO, "transfer";
        attempt = private!(7_u32), label: str, detail: sensitive!(str), collision: str,
    );
    fields.label.record(PRIVATE);
    fields.detail.record(SENSITIVE);
    fields.collision.record(REGISTERED);
    work.in_scope(|| {
        let summary = crate::init::ContentSummary::new("synthetic-raw-content");
        info!("after"; sample = PRIVATE, value = sensitive!(SENSITIVE),
            scrubbed = REGISTERED, count = 42_u32, summary);
    });
    stray_content();
    if case == "both" {
        let text = std::fs::read_to_string(log_path).unwrap();
        let event: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(event["fields"]["sample"], REDACTED);
        assert_eq!(event["fields"]["count"], 42);
        assert_eq!(event["fields"]["summary"], "<21 bytes, 1 line>");
        for sentinel in [PRIVATE, SENSITIVE, REGISTERED, "synthetic-raw-content"] {
            assert!(!text.contains(sentinel));
        }
    }
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "rerun this test with isolated process state and synthetic environment values"
)]
fn only_an_exact_opt_in_can_reveal_after_successful_standalone_setup() {
    const CASE: &str = "VERONA_TEST_INSTALL_CASE";
    if let Ok(case) = env::var(CASE) {
        observe(&case);
        return;
    }
    let run = |case: &str, opt_in: Option<&OsStr>| {
        let mut child = Command::new(env::current_exe().unwrap());
        child
            .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
            .env_clear()
            .env(CASE, case);
        if let Some(value) = opt_in {
            child.env(LOG_PRIVATE_ENV_VAR, value);
        }
        let output = child.output().unwrap();
        assert!(output.status.success(), "{case} {output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        let text = String::from_utf8(output.stderr).unwrap();
        assert!(!text.contains(SENSITIVE) && !text.contains("synthetic-raw-content"));
        assert_eq!(text.contains(PRIVATE), case == "reveal", "{case} {text}");
        if matches!(case, "occupied" | "strict" | "invalid" | "file") {
            assert!(text.is_empty(), "{case} {text}");
        } else {
            let event: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!(event["fields"]["message"], "after");
            assert_eq!(event["fields"]["count"], 42);
            assert_eq!(event["fields"]["summary"], "<21 bytes, 1 line>");
            assert_eq!(event["fields"]["value"], REDACTED);
            assert_eq!(event["fields"]["scrubbed"], REDACTED);
            let sample = if case == "reveal" { PRIVATE } else { REDACTED };
            assert_eq!(event["fields"]["sample"], sample);
            let span = &event["span"];
            assert_eq!(span["name"], "transfer");
            assert_eq!(span["label"], sample);
            assert_eq!(span["detail"], REDACTED);
            assert_eq!(span["collision"], REDACTED);
            if case == "reveal" {
                assert_eq!(span["attempt"], 7);
            } else {
                assert_eq!(span["attempt"], REDACTED);
            }
            assert_eq!(&event["spans"][0], span);
        }
    };
    for case in [
        "reveal", "pipe", "scope", "nested", "worker", "prior", "occupied", "logger", "write",
        "strict", "invalid", "file", "both",
    ] {
        run(case, Some(OsStr::new("1")));
    }
    for value in [
        None,
        Some(""),
        Some(" 1"),
        Some("1\n"),
        Some("true"),
        Some("0"),
    ] {
        run("off", value.map(OsStr::new));
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        run("off", Some(OsStr::from_bytes(b"1\xff")));
    }
}
