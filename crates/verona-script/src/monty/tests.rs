//! Offline invariants at the worker boundary (#210).

use super::*;
use monty_pool::ResumeValue;
use proptest::prelude::*;
use serde_json::json;

fn paused() -> Paused {
    let runtime = MontyRuntime {
        executable: "unreachable".into(),
        key: SnapshotKey::new(Box::new([5; 32])),
        stubs: None,
    };
    let limits = Limits {
        memory_bytes: 4096,
        execution_time: Duration::from_secs(1),
        host_calls: 3,
        recursion_depth: 8,
    };
    let state = State {
        limits,
        issued: 2,
        retained: 100,
        pending: VecDeque::from([Call {
            id: 42,
            name: "lookup".into(),
            arguments: json!({"key":"a"}),
        }]),
        answers: vec![(41, HostReply::Value(json!(12)))],
    };
    Paused {
        runtime,
        state,
        dump: b"opaque interpreter state".to_vec(),
    }
}

#[test]
fn snapshot_uses_the_original_authenticated_bytes() {
    let paused = paused();
    let snapshot = snapshot::seal(&paused).unwrap();
    let (_, tag) = snapshot.bytes.split_last_chunk::<32>().unwrap();
    // The same offline fixture, sealed by the pre-#755 writer.
    assert_eq!(
        blake3::Hash::from_bytes(*tag).to_hex().as_str(),
        "3a48e6887418c96aff5c87853bcbbf768f64f4f3682b00312d14a07f14cfd5ba"
    );
    let clone = paused.runtime.clone();
    assert_eq!(format!("{:?}", clone.key), verona_types::secret::REDACTED);
    assert_eq!(format!("{:#?}", clone.key), verona_types::secret::REDACTED);
    drop(paused);
    snapshot::open(&clone, &snapshot).unwrap();
}

proptest! {
    #[test]
    fn json_replies_retain_types_and_order(
        entries in prop::collection::vec((any::<i64>(), any::<bool>(), ".{0,24}"), 0..32)
    ) {
        let value = json!({"items": entries, "status": null, "fraction": 1.25});
        let mut budget = values::Budget(1_000_000);
        let reply = HostReply::Value(value.clone());
        let ResumeValue::Return(native) = budget.reply(&reply).unwrap() else {
            panic!("expected a returned value")
        };
        let decoded = budget.decode(native.as_ref(), 0).unwrap();
        prop_assert_eq!(decoded, value);
    }

    #[test]
    fn any_single_bit_change_invalidates_the_snapshot(index in any::<usize>(), bit in 0u8..8) {
        let paused = paused();
        let mut data = snapshot::seal(&paused).unwrap();
        let position = index % data.bytes.len();
        data.bytes[position] ^= 1u8 << bit;
        let opened = snapshot::open(&paused.runtime, &data);
        prop_assert!(matches!(opened, Err(RuntimeError::InvalidSnapshot)));
    }

    #[test]
    fn restore_never_widens_saved_limits(
        host_calls in 2usize..10, memory_bytes in 128usize..64000,
        depth in 1usize..40, millis in 1u64..10000
    ) {
        let paused = paused();
        let runtime = &paused.runtime;
        let ceiling = Limits {
            memory_bytes,
            execution_time: Duration::from_millis(millis),
            host_calls,
            recursion_depth: depth,
        };
        let first = snapshot::seal(&paused).unwrap();
        let mut resumed = snapshot::open(runtime, &first).unwrap();
        prop_assert_eq!(resumed.tighten(ceiling).unwrap(), millis < 1000);
        let second = resumed.snapshot().unwrap().unwrap();
        let state = snapshot::open(runtime, &second).unwrap().state;
        prop_assert_eq!(state.limits, paused.state.limits.limited_by(ceiling));
        prop_assert_eq!(state.answers, paused.state.answers);
        prop_assert_eq!(resumed.call().name.as_str(), "lookup");
    }
}

#[test]
fn malformed_or_oversized_data_is_rejected_offline() {
    assert!(MontyRuntime::new("relative", SnapshotKey::new(Box::new([0; 32]))).is_err());
    let paused = paused();
    let mut data = snapshot::seal(&paused).unwrap();
    for size in [0, 1, 31, 32, 33] {
        data.bytes.resize(size, 0);
        assert!(matches!(
            snapshot::open(&paused.runtime, &data),
            Err(RuntimeError::InvalidSnapshot)
        ));
    }
    let mut budget = values::Budget(256);
    assert!(matches!(
        budget.reply(&HostReply::Value(json!("a".repeat(257)))),
        Err(RuntimeError::Limit(Resource::Memory))
    ));
    let deeply_nested = (0..50).fold(Value::Null, |value, _| Value::Array(vec![value]));
    assert!(
        values::Budget(65536)
            .reply(&HostReply::Value(deeply_nested))
            .is_err()
    );
    assert!(
        values::Budget(65536)
            .reply(&HostReply::Value(json!(u64::MAX)))
            .is_err()
    );
}

/// A fake worker at an absolute path that runs `body` as a shell script, in
/// a temporary directory that is removed when the returned guard drops.
#[cfg(unix)]
fn fake_worker(body: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("monty-worker");
    // The probe clears the environment, so the script sets its own PATH.
    let source = format!("#!/bin/sh\nPATH=/usr/bin:/bin\n{body}\n");
    verona_testkit::executable::write_executable(&path, &source).unwrap();
    (dir, path)
}

#[cfg(unix)]
#[test]
fn the_version_probe_accepts_only_the_pinned_version() {
    let (_pinned_dir, pinned) = fake_worker(&format!("echo 'monty-runtime {MONTY_VERSION}'"));
    MontyRuntime::new(&pinned, SnapshotKey::new(Box::new([0; 32]))).unwrap();
    let (_other_dir, other) = fake_worker("echo 'monty-runtime 0.0.0'");
    let Err(RuntimeError::Script(message)) =
        MontyRuntime::new(&other, SnapshotKey::new(Box::new([0; 32])))
    else {
        panic!("another version should be refused");
    };
    assert_eq!(message, format!("install monty-runtime {MONTY_VERSION}"));
}

#[test]
fn the_version_probe_says_that_a_missing_worker_did_not_start() {
    let dir = tempfile::tempdir().unwrap();
    let Err(RuntimeError::Script(message)) =
        check_version(&dir.path().join("missing"), VERSION_PROBE_TIMEOUT)
    else {
        panic!("a missing worker should fail the probe");
    };
    assert!(
        message.starts_with("cannot start Monty worker: "),
        "{message}"
    );
}

#[test]
fn the_version_probe_says_that_a_worker_failed_after_its_start() {
    // A real process gives this error only if a system call fails, so the
    // test builds the error itself.
    let error = probe_error(RunError::Io(std::io::Error::other("cannot kill it")));
    let RuntimeError::Script(message) = error else {
        panic!("unexpected error: {error:?}");
    };
    assert_eq!(
        message,
        "Monty worker started, but its version check failed: cannot kill it"
    );
}

#[cfg(unix)]
#[test]
fn the_version_probe_stops_a_worker_that_does_not_answer() {
    let (_dir, worker) = fake_worker(r#"(sleep 1; touch "$0.survived") & sleep 30"#);
    let started = tokio::time::Instant::now();
    let Err(RuntimeError::Script(message)) = check_version(&worker, Duration::from_millis(300))
    else {
        panic!("a silent worker should fail the probe");
    };
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(
        message,
        "Monty worker did not report its version within 300ms"
    );
    // The worker's background job was killed with it.
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!worker.with_extension("survived").exists());
}
