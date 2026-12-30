//! Exercise the isolated official Monty worker through the runtime trait (#210).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "VERONA_TEST_MONTY names the pinned worker, and the restore test reruns this binary as a child"
)]

use serde_json::json;
use std::{
    env,
    io::{self, Write},
    process::{Command, Stdio},
    time::Duration,
};
use verona_script::{
    HostReply, Limits, Runtime, Snapshot, Step, Suspension,
    monty::{MontyRuntime, SnapshotKey},
};

const LIMITS: Limits = Limits {
    memory_bytes: 32 * 1024 * 1024,
    execution_time: Duration::from_secs(5),
    recursion_depth: 100,
    host_calls: 4,
};
const KEY: [u8; 32] = [42; 32];
const WORKER: &str = "VERONA_TEST_MONTY";

fn runtime() -> MontyRuntime {
    let worker =
        env::var_os(WORKER).expect("run python3 crates/verona-script/tests/worker/check.py");
    MontyRuntime::new(worker, SnapshotKey::new(Box::new(KEY))).expect("pinned official worker")
}

fn pending(step: Step) -> Box<dyn Suspension> {
    let Step::Suspended(call) = step else {
        panic!("expected a suspension, got {step:?}")
    };
    call
}

#[test]
#[ignore = "requires the pinned Monty worker"]
fn concurrent_calls_survive_partial_reply_and_cold_restore() {
    if env::var_os("VERONA_RESTORE_CHILD").is_some() {
        let snapshot: Snapshot = serde_json::from_reader(io::stdin().lock()).unwrap();
        let ceiling = Limits {
            execution_time: Duration::from_secs(4),
            ..LIMITS
        };
        let paused = runtime().restore(&snapshot, ceiling).unwrap();
        assert_eq!(paused.calls().len(), 1);
        assert_eq!(paused.call().name.as_str(), "second");
        assert_eq!(paused.call().arguments, &json!({"key":"b"}));
        let step = paused.resume(HostReply::Value(json!(5))).unwrap();
        assert!(matches!(step,Step::Complete(value) if value==json!(42)));
        return;
    }
    let source = "import asyncio\nleft, right = await asyncio.gather(first(key='a'), second(key='b'))\nleft+right";
    let batch = pending(runtime().start(source, LIMITS).unwrap());
    let calls = batch.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].name.as_str(), "first");
    assert_eq!(calls[0].arguments, &json!({"key":"a"}));
    assert_eq!(calls[1].name.as_str(), "second");
    let paused = pending(batch.resume(HostReply::Value(json!(37))).unwrap());
    let snapshot = paused.snapshot().unwrap().unwrap();
    assert_eq!(snapshot.runtime, "monty");
    assert_eq!(snapshot.version, "1.7.0+verona.1");
    drop(paused);
    let mut child = Command::new(env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "concurrent_calls_survive_partial_reply_and_cold_restore",
        ])
        .env_clear()
        .env(WORKER, env::var_os(WORKER).unwrap())
        .env("VERONA_RESTORE_CHILD", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&snapshot).unwrap())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
}

#[test]
#[ignore = "requires the pinned Monty worker"]
fn limits_and_replies_survive_each_suspension() {
    use verona_script::{Resource, RuntimeError};
    let rt = runtime();
    let source =
        "x = await missing_tool(a={'x': [1, True, None, 2.5]})\ny = await again({'key': x})\ny";
    let first = pending(rt.start(source, LIMITS).unwrap());
    assert_eq!(first.call().name.as_str(), "missing_tool");
    assert_eq!(
        first.call().arguments,
        &json!({"a":{"x":[1,true,null,2.5]}})
    );
    let snapshot = first.snapshot().unwrap().unwrap();
    let tighter = Limits {
        host_calls: 1,
        ..LIMITS
    };
    let restored = rt.restore(&snapshot, tighter).unwrap();
    let result = restored.resume(HostReply::Value(json!(7)));
    assert!(
        matches!(result, Err(RuntimeError::Limit(Resource::HostCalls))),
        "{result:?}"
    );
    let second = pending(first.resume(HostReply::Value(json!("answer"))).unwrap());
    assert_eq!(second.call().arguments, &json!({"key":"answer"}));
    assert!(matches!(
        rt.restore(&second.snapshot().unwrap().unwrap(), tighter),
        Err(RuntimeError::Limit(Resource::HostCalls))
    ));
    let error = second
        .resume(HostReply::Error("denied by the host".into()))
        .unwrap_err();
    assert!(error.to_string().contains("denied by the host"), "{error}");
}

#[test]
#[ignore = "requires the pinned Monty worker"]
fn actual_interpreter_resource_limits_are_enforced() {
    use verona_script::{Resource, RuntimeError};
    let rt = runtime();
    let cases = [
        (
            "while True: pass",
            Limits {
                execution_time: Duration::from_millis(20),
                ..LIMITS
            },
            Resource::Time,
        ),
        (
            "def f():\n    return f()\nf()",
            Limits {
                recursion_depth: 8,
                ..LIMITS
            },
            Resource::Recursion,
        ),
        (
            "'x' * 10000000",
            Limits {
                memory_bytes: 2 * 1024 * 1024,
                ..LIMITS
            },
            Resource::Memory,
        ),
        (
            "import asyncio\nawait asyncio.gather(a(), b())",
            Limits {
                host_calls: 1,
                ..LIMITS
            },
            Resource::HostCalls,
        ),
    ];
    for (src, limits, resource) in cases {
        let result = rt.start(src, limits);
        assert!(
            matches!(result, Err(RuntimeError::Limit(actual)) if actual==resource),
            "{resource:?}: {result:?}"
        );
    }
    assert!(matches!(rt.start("6 * 7",LIMITS).unwrap(), Step::Complete(value) if value==json!(42)));
}

#[test]
#[ignore = "requires the pinned Monty worker"]
fn rejected_programs_explain_the_language_boundary() {
    use verona_script::RuntimeError;
    let rt = runtime();
    for source in [
        "await f(1, 2)",
        "f(a=1)",
        "if",
        "from pathlib import Path\nPath('file').read_text()",
        "{1: 'not a JSON object'}",
    ] {
        let error = rt.start(source, LIMITS).unwrap_err();
        assert!(matches!(error, RuntimeError::Script(_)), "{error}");
        assert!(
            error.to_string().contains("await") || error.to_string().contains("JSON"),
            "{error}"
        );
    }
}

#[test]
#[ignore = "requires the pinned Monty worker"]
fn suspended_bytes_have_provenance_and_a_compatibility_fence() {
    use verona_script::RuntimeError;
    let rt = runtime();
    let original = pending(rt.start("await run(value='ok')", LIMITS).unwrap())
        .snapshot()
        .unwrap()
        .unwrap();
    let different_key = MontyRuntime::new(
        env::var_os(WORKER).unwrap(),
        SnapshotKey::new(Box::new([11; 32])),
    )
    .unwrap();
    assert!(matches!(
        different_key.restore(&original, LIMITS),
        Err(RuntimeError::InvalidSnapshot)
    ));
    let mut altered = original.clone();
    altered.version = "1.7.1+verona.1".into();
    assert!(matches!(
        rt.restore(&altered, LIMITS),
        Err(RuntimeError::IncompatibleSnapshot)
    ));
    for pos in [0, original.bytes.len() / 2, original.bytes.len() - 1] {
        let mut altered = original.clone();
        altered.bytes[pos] ^= 1;
        assert!(matches!(
            rt.restore(&altered, LIMITS),
            Err(RuntimeError::InvalidSnapshot)
        ));
    }
}

#[tokio::test]
#[ignore = "requires the pinned Monty worker"]
async fn host_can_run_the_batch_in_parallel_then_deliver_replies_in_order() {
    use std::{sync::Barrier, thread};

    let source = "import asyncio\nawait asyncio.gather(read(path='left'), read(path='right'))";
    let pending = pending(runtime().start(source, LIMITS).unwrap());
    let calls = pending.calls();
    assert_eq!(calls.len(), 2);
    let barrier = Barrier::new(calls.len());
    let replies = thread::scope(|scope| {
        let jobs = calls
            .into_iter()
            .map(|call| {
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    call.arguments["path"].clone()
                })
            })
            .collect::<Vec<_>>();
        jobs.into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Vec<_>>()
    });
    let mut step = Step::Suspended(pending);
    for reply in replies {
        let Step::Suspended(next) = step else {
            panic!("batch ended early")
        };
        step = next.resume(HostReply::Value(reply)).unwrap();
    }
    assert!(matches!(step,Step::Complete(value) if value==json!(["left","right"])));
}

#[test]
#[ignore = "requires the pinned Monty worker"]
fn suspended_time_is_free_and_partial_replies_are_bounded() {
    use verona_script::{Resource, RuntimeError};

    let rt = runtime();
    let limits = Limits {
        execution_time: Duration::from_millis(150),
        memory_bytes: 4 * 1024 * 1024,
        ..LIMITS
    };
    let first = pending(rt.start("await lookup()", limits).unwrap());
    std::thread::sleep(Duration::from_millis(165));
    let done = first.resume(HostReply::Value(json!("ok"))).unwrap();
    assert!(matches!(done,Step::Complete(value) if value==json!("ok")));

    let batch = pending(
        rt.start(
            "import asyncio\nawait asyncio.gather(first(), second())",
            limits,
        )
        .unwrap(),
    );
    let large = HostReply::Value(json!("a".repeat(limits.memory_bytes)));
    assert!(matches!(
        batch.resume(large),
        Err(RuntimeError::Limit(Resource::Memory))
    ));
}

#[test]
#[ignore = "requires the pinned Monty worker"]
fn restore_checks_consumed_time_before_exposing_pending_calls() {
    use verona_script::{Resource, RuntimeError};
    let rt = runtime();
    let source = "x = 0\nfor n in range(20000):\n    x += n\nawait write(value=x)";
    let saved = pending(rt.start(source, LIMITS).unwrap())
        .snapshot()
        .unwrap()
        .unwrap();
    let tight = Limits {
        execution_time: Duration::from_micros(1),
        ..LIMITS
    };
    assert!(matches!(
        rt.restore(&saved, tight),
        Err(RuntimeError::Limit(Resource::Time))
    ));

    // A tighter limit with time remaining can still be restored. Only the
    // host may answer the suspended call, even after the budget check.
    let enough = Limits {
        execution_time: Duration::from_secs(4),
        ..LIMITS
    };
    let pending = rt.restore(&saved, enough).unwrap();
    assert_eq!(pending.call().name.as_str(), "write");
    assert_eq!(pending.call().arguments, &json!({"value":199_990_000}));
    let result = pending.resume(HostReply::Value(json!(42))).unwrap();
    assert!(matches!(result, Step::Complete(v) if v == json!(42)));
}
