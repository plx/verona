//! Offline invariants at the worker boundary (#210).

use super::*;
use monty_pool::ResumeValue;
use proptest::prelude::*;
use serde_json::json;
use std::time::Duration;

fn paused() -> Paused {
    let runtime = MontyRuntime {
        executable: "unreachable".into(),
        key: [5; 32],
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
        prop_assert_eq!(resumed.call().name, "lookup");
    }
}

#[test]
fn malformed_or_oversized_data_is_rejected_offline() {
    assert!(MontyRuntime::new("relative", [0; 32]).is_err());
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

/// A fake worker at an absolute path that runs `body` as a shell script.
#[cfg(unix)]
fn fake_worker(name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let dir =
        std::env::temp_dir().join(format!("verona-script-probe-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("monty-worker");
    // The probe clears the environment, so the script sets its own PATH.
    std::fs::write(&path, format!("#!/bin/sh\nPATH=/usr/bin:/bin\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(unix)]
#[test]
fn the_version_probe_accepts_only_the_pinned_version() {
    let pinned = fake_worker("pinned", &format!("echo 'monty-runtime {MONTY_VERSION}'"));
    MontyRuntime::new(&pinned, [0; 32]).unwrap();
    let other = fake_worker("other", "echo 'monty-runtime 0.0.0'");
    let Err(RuntimeError::Script(message)) = MontyRuntime::new(&other, [0; 32]) else {
        panic!("another version should be refused");
    };
    assert_eq!(message, format!("install monty-runtime {MONTY_VERSION}"));
    for path in [pinned, other] {
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}

#[cfg(unix)]
#[test]
fn the_version_probe_stops_a_worker_that_does_not_answer() {
    let worker = fake_worker("silent", r#"(sleep 1; touch "$0.survived") & sleep 30"#);
    let started = std::time::Instant::now();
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
    let _ = std::fs::remove_dir_all(worker.parent().unwrap());
}
