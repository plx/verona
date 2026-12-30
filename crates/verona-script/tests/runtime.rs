//! Interpreter-independent continuation, snapshot and resource contracts (#181).

#![cfg(test)]

use proptest::prelude::*;
use serde_json::{Value, json};
use std::time::Duration;
use verona_script::{
    HostReply, Limits, Resource, Runtime, RuntimeError, Snapshot, Step, Suspension,
    fixture::MemoryRuntime,
};

const LIMITS: Limits = Limits {
    memory_bytes: 32768,
    execution_time: Duration::from_secs(3),
    recursion_depth: 8,
    host_calls: 10,
};

fn suspended(step: Step) -> Box<dyn Suspension> {
    let Step::Suspended(pending) = step else {
        panic!("expected a host call")
    };
    pending
}

fn snapshot(pending: &dyn Suspension) -> Snapshot {
    pending
        .snapshot()
        .expect("serializable state")
        .expect("fixture supports snapshots")
}

#[test]
fn two_calls_and_a_serialized_snapshot_preserve_input_and_return_value() {
    let backend: &dyn Runtime = &MemoryRuntime;
    let first = suspended(backend.start(r#"["read","inspect"]"#, LIMITS).unwrap());
    assert_eq!(first.call().name.as_str(), "read");
    assert_eq!(first.call().arguments, &json!({"input":""}));
    let second = suspended(first.resume(HostReply::Value(json!("contents"))).unwrap());
    let encoded = serde_json::to_vec(&snapshot(&*second)).unwrap();
    drop(second);
    let restored = backend
        .restore(&serde_json::from_slice(&encoded).unwrap(), LIMITS)
        .unwrap();
    assert_eq!(restored.call().name.as_str(), "inspect");
    assert_eq!(restored.call().arguments, &json!({"input":"contents"}));
    assert!(
        matches!(restored.resume(HostReply::Value(json!("done"))).unwrap(),Step::Complete(v) if v=="done")
    );
}

#[test]
fn exhausted_resources_stop_before_the_next_call() {
    for (limits, resource) in [
        (
            Limits {
                memory_bytes: 1,
                ..LIMITS
            },
            Resource::Memory,
        ),
        (
            Limits {
                execution_time: Duration::ZERO,
                ..LIMITS
            },
            Resource::Time,
        ),
        (
            Limits {
                recursion_depth: 0,
                ..LIMITS
            },
            Resource::Recursion,
        ),
        (
            Limits {
                host_calls: 0,
                ..LIMITS
            },
            Resource::HostCalls,
        ),
    ] {
        assert!(
            matches!(MemoryRuntime.start(r#"["one"]"#,limits),Err(RuntimeError::Limit(r)) if r==resource)
        );
    }
    let first = suspended(
        MemoryRuntime
            .start(
                r#"["a","b"]"#,
                Limits {
                    host_calls: 1,
                    ..LIMITS
                },
            )
            .unwrap(),
    );
    let resumed = MemoryRuntime.restore(&snapshot(&*first), LIMITS).unwrap();
    assert!(matches!(
        resumed.resume(HostReply::Value(json!("x"))),
        Err(RuntimeError::Limit(Resource::HostCalls))
    ));
    let large = suspended(MemoryRuntime.start(r#"["a","b"]"#, LIMITS).unwrap());
    assert!(matches!(
        large.resume(HostReply::Value(json!("x".repeat(40_000)))),
        Err(RuntimeError::Limit(Resource::Memory))
    ));
}

#[test]
fn restored_execution_inherits_time_already_spent() {
    let first = suspended(MemoryRuntime.start(r#"["one"]"#, LIMITS).unwrap());
    let mut saved = snapshot(&*first);
    let mut state: Value = serde_json::from_slice(&saved.bytes).unwrap();
    state["elapsed"] = json!({"secs": 2, "nanos": 0});
    saved.bytes = serde_json::to_vec(&state).unwrap();
    let shorter = Limits {
        execution_time: Duration::from_secs(1),
        ..LIMITS
    };
    assert!(matches!(
        MemoryRuntime.restore(&saved, shorter),
        Err(RuntimeError::Limit(Resource::Time))
    ));
}

#[test]
fn invalid_tags_payloads_and_tighter_restore_ceilings_fail_closed() {
    let first = suspended(MemoryRuntime.start(r#"["a","b"]"#, LIMITS).unwrap());
    let second = suspended(first.resume(HostReply::Value(json!("value"))).unwrap());
    let valid = snapshot(&*second);
    assert!(matches!(
        MemoryRuntime.restore(
            &valid,
            Limits {
                host_calls: 1,
                ..LIMITS
            }
        ),
        Err(RuntimeError::Limit(Resource::HostCalls))
    ));
    for (runtime, version) in [
        ("other", valid.version.as_str()),
        (valid.runtime.as_str(), "99"),
    ] {
        let foreign = Snapshot {
            runtime: runtime.to_owned(),
            version: version.to_owned(),
            bytes: valid.bytes.clone(),
        };
        assert!(matches!(
            MemoryRuntime.restore(&foreign, LIMITS),
            Err(RuntimeError::IncompatibleSnapshot)
        ));
    }
    for (field, value) in [
        ("index", json!(2)),
        ("arguments", json!({"wrong":""})),
        ("arguments", json!(null)),
    ] {
        let mut state: Value = serde_json::from_slice(&valid.bytes).unwrap();
        state[field] = value;
        let bad = Snapshot {
            bytes: serde_json::to_vec(&state).unwrap(),
            ..valid.clone()
        };
        assert!(matches!(
            MemoryRuntime.restore(&bad, LIMITS),
            Err(RuntimeError::InvalidSnapshot)
        ));
    }
    assert!(
        matches!(second.resume(HostReply::Error("denied".into())), Err(RuntimeError::Script(e)) if e == "denied")
    );
}

proptest! {
    #[test]
    fn restoring_at_each_pause_preserves_call_order_and_outcomes(
        operations in prop::collection::vec(("[a-z]{1,8}", ".{0,30}"), 0..9),
        ceiling in 0usize..10
    ) {
        let names: Vec<_> = operations.iter().map(|(name, _)| name).collect();
        let limits = Limits { host_calls: ceiling, ..LIMITS };
        let mut step = MemoryRuntime.start(&serde_json::to_string(&names).unwrap(), limits);
        let mut input = String::new();
        for (index, (name, out)) in operations.iter().enumerate() {
            if index == ceiling {
                prop_assert!(matches!(step, Err(RuntimeError::Limit(Resource::HostCalls))));
                return Ok(());
            }
            let paused = suspended(step.unwrap());
            let restored = MemoryRuntime.restore(&snapshot(&*paused), LIMITS).unwrap();
            prop_assert_eq!(restored.call().name.as_str(), name);
            prop_assert_eq!(restored.call().arguments, &json!({"input": input}));
            input.clone_from(out);
            step = restored.resume(HostReply::Value(json!(out)));
        }
        prop_assert!(matches!(step, Ok(Step::Complete(v)) if v == input));
    }
}
