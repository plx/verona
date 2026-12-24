//! Committed local spans for concurrent writers, nesting and failures (#631).

use proptest::prelude::*;
use serde_json::Value;
use verona_model::id::{IdGen, SequentialIdGen};

use super::*;
use crate::init::{LogConfig, LogFormat, tests::capture};

fn record(body: impl FnOnce()) -> Vec<Value> {
    let config = LogConfig {
        filter: Some("verona_telemetry::span=info".into()),
        stderr: Some(LogFormat::Json),
        ..LogConfig::default()
    };
    let log = capture(&config, None, body);
    assert!(!log.contains("private-"));
    log.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn disabled_logs_need_no_projection_or_tool_catalog() {
    let config = LogConfig {
        filter: Some("warn".into()),
        ..LogConfig::default()
    };
    let log = capture(&config, None, || {
        let tools = std::iter::from_fn(|| panic!("disabled sink enumerated tools"));
        assert!(Writer::for_session(None, SequentialIdGen::new().next_id(), tools).is_none());
    });
    assert_eq!(log, "");
}

#[test]
#[expect(clippy::disallowed_methods, reason = "the test joins the thread")]
fn a_writer_keeps_its_original_subscriber_across_thread_changes() {
    let ids = SequentialIdGen::new();
    let session = ids.next_id();
    let call = ids.next_id();
    let log = record(|| {
        let mut writer = Writer::for_session(None, session, std::iter::empty()).unwrap();
        std::thread::spawn(move || {
            writer.commit(
                Batch(vec![
                    Change::Infer {
                        id: call,
                        config: ObjectRef::of(b"missing"),
                        attempt: None,
                        operation: None,
                    },
                    Change::Received(call, None),
                ]),
                |_| None,
            );
        })
        .join()
        .unwrap();
    });
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["spans"][0]["session_id"], session.to_string());
    assert_eq!(log[0]["span"]["invocation_id"], call.to_string());
    assert_eq!(log[0]["span"]["outcome"], "error");
    assert_eq!(log[0]["span"]["model"], "unknown");
}

#[test]
fn nested_inference_records_only_reported_counts_and_sanitized_operation_metadata() {
    let ids = SequentialIdGen::new();
    let session = ids.next_id();
    let attempt = ids.next_id();
    let scope = ids.next_id();
    let op = ids.next_id();
    let call = ids.next_id();
    let config = ObjectRef::of(b"model");
    let output = ObjectRef::of(b"result");
    let log = record(|| {
        let mut writer = Writer::for_session(None, session, ["read"].into_iter()).unwrap();
        writer.commit(
            Batch(vec![
                Change::Open(attempt, scope, None),
                Change::Requested {
                    id: op,
                    request: ObjectRef::of(b"tool"),
                    attempt: Some(attempt),
                    invocation: None,
                },
                Change::Infer {
                    id: call,
                    config,
                    attempt: None,
                    operation: Some(op),
                },
                Change::Received(call, Some(output)),
                Change::Close(attempt),
                Change::Settled(op, Outcome::Error),
            ]),
            |key| {
                Some(if key == config {
                    br#"{"model":"fixture","instructions":"private-prompt"}"#.to_vec()
                } else if key == output {
                    br#"{"usage":{"input_tokens":7,"cache_read_tokens":2},"text":"private-model"}"#
                        .to_vec()
                } else {
                    br#"{"name":"private-unknown","input":"private-path"}"#.to_vec()
                })
            },
        );
    });
    assert_eq!(log.len(), 2);
    let inference = &log[0];
    let stack = inference["spans"].as_array().unwrap();
    assert_eq!(stack.len(), 4);
    assert_eq!(stack[0]["session_id"], session.to_string());
    assert_eq!(stack[1]["attempt_id"], attempt.to_string());
    assert_eq!(stack[1]["scope_id"], scope.to_string());
    assert_eq!(stack[2]["operation_id"], op.to_string());
    assert_eq!(stack[3]["invocation_id"], call.to_string());
    assert_eq!(stack[3]["input_tokens"], 9);
    assert!(stack[3].get("output_tokens").is_none());
    assert_eq!(log[1]["spans"][1]["attempt_id"], attempt.to_string());
    assert_eq!(log[1]["span"]["outcome"], "error");
    assert_eq!(log[1]["span"]["operation_name"], "unknown");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn interleaved_outcomes_keep_their_writers_and_ignore_detached_work(
        cases in prop::collection::vec((0..2usize, 0..4u8), 1..10),
    ) {
        let ids = SequentialIdGen::new();
        let sessions = [ids.next_id(), ids.next_id()];
        let mut expected = Vec::new();
        let log = record(|| {
            let mut writers = sessions.map(|session| Writer::for_session(None, session, ["read"].into_iter()).unwrap());
            let mut pending = Vec::new();
            for (writer, result) in cases {
                let id = ids.next_id();
                writers[writer].commit(Batch(vec![Change::Requested {
                    id, request: ObjectRef::of(b"read"), attempt: None, invocation: None,
                }]), |_| Some(br#"{"name":"read"}"#.to_vec()));
                assert!(writers[writer].traceparent(id).is_none());
                pending.push((writer, id, result));
            }
            for (writer, id, result) in pending.into_iter().rev() {
                let outcome = match result {
                    0 => Outcome::Ok,
                    1 => Outcome::Cancelled,
                    2 => Outcome::Error,
                    _ => continue,
                };
                expected.push((sessions[writer], id, outcome));
                writers[writer].commit(Batch(vec![Change::Settled(id, outcome)]), |_| None);
            }
        });
        prop_assert_eq!(log.len(), expected.len());
        for (event, (session, id, outcome)) in log.iter().zip(expected) {
            prop_assert_eq!(&event["spans"][0]["session_id"], &session.to_string());
            prop_assert_eq!(&event["span"]["operation_id"], &id.to_string());
            prop_assert_eq!(&event["span"]["outcome"], outcome.as_str());
        }
    }
}

#[test]
fn both_local_formats_use_reviewed_pairs_and_registered_operation_names() {
    use serde_json::json;

    let ids = SequentialIdGen::new();
    let resolution = ObjectRef::of(b"registration");
    let config = ObjectRef::of(b"config");
    let request = ObjectRef::of(b"request");
    for (provider, model, tool, expected) in [
        (
            "anthropic",
            "claude-opus-5-5",
            "read",
            ["anthropic", "claude-opus-5-5", "read", "tool"],
        ),
        (
            "anthropic",
            "private-model",
            "private-tool",
            ["anthropic", "unknown", "unknown", "tool"],
        ),
        (
            "private-provider",
            "claude-opus-5-5",
            "shell",
            ["unknown", "unknown", "unknown", "other"],
        ),
    ] {
        let [public_provider, public_model, public_name, kind] = expected;
        let submit = || {
            let mut writer =
                Writer::for_session(None, ids.next_id(), ["read", "private-tool"].into_iter())
                    .unwrap();
            let op = ids.next_id();
            let call = ids.next_id();
            writer.commit(
                Batch(vec![
                    Change::Requested {
                        id: op,
                        request,
                        attempt: None,
                        invocation: None,
                    },
                    Change::Infer {
                        id: call,
                        config,
                        attempt: None,
                        operation: Some(op),
                    },
                    Change::Received(call, None),
                    Change::Settled(op, Outcome::Cancelled),
                ]),
                |key| {
                    let value = if key == config {
                        json!({"model": model, "role_resolution_ref": resolution})
                    } else if key == resolution {
                        json!({"provider": provider})
                    } else {
                        assert_eq!(key, request);
                        json!({"name": tool, "input": "private-argument"})
                    };
                    Some(serde_json::to_vec(&value).unwrap())
                },
            );
        };
        let events = record(submit);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["span"]["provider"], public_provider);
        assert_eq!(events[0]["span"]["model"], public_model);
        assert_eq!(events[1]["span"]["operation_name"], public_name);
        assert_eq!(events[1]["span"]["kind"], kind);
        let human = capture(&LogConfig::default(), None, submit);
        assert_eq!(human.lines().count(), 2);
        assert!(!human.contains("private-"));
        for (field, text) in [
            ("provider", public_provider),
            ("model", public_model),
            ("operation_name", public_name),
            ("kind", kind),
        ] {
            assert!(human.contains(&format!(r#"{field}="{text}""#)), "{human}");
        }
    }
}
