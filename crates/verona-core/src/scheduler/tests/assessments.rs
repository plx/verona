//! Compare a normal scripted run with and without prior assessments (#270).

use super::*;
use crate::decisions::{APPROVAL_ASSESSMENT, Backend, Disposition, Registry, Subject};
use tokio_util::sync::CancellationToken;
use verona_decision::{
    answer::DecisionAnswer,
    backend::{DecisionError, ScriptedBackend},
    eval::run::Status,
    mode::DecisionPointKey,
    question::DecisionQuestion,
};
use verona_provider::request::CanonicalRequest;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Case {
    Off,
    Yes,
    No,
    Uncertain,
    Malformed,
    Conflicting,
    Failed,
    Timeout,
    Cancelled,
    Incomplete,
}

// A library host may consult before submitting the same proposed action.
// Dispatch always allocates its own operation and evaluates its own rules.
async fn observe(session: &mut Session, case: Case, call: ToolCallBlock) {
    let yes = DecisionAnswer::yes_no(1.0).unwrap();
    let no = DecisionAnswer::yes_no(0.0).unwrap();
    let backend = ScriptedBackend::new("local");
    let backend = match case {
        Case::No => backend.then_answer(vec![no]),
        Case::Uncertain => backend.then_answer(vec![DecisionAnswer::yes_no(0.51).unwrap()]),
        Case::Malformed => backend.then_answer(vec![]),
        Case::Conflicting => backend.then_answer(vec![yes, no]),
        Case::Failed => backend.then_fail(DecisionError::Unavailable {
            message: "offline".into(),
        }),
        _ => backend.then_answer(vec![yes]),
    };
    let key = DecisionPointKey::new(APPROVAL_ASSESSMENT).unwrap();
    let config = serde_json::from_value(json!({
        "policy_id":"pol_drawing.assessment@1",
        "policy":{"mode":"assist","threshold":0.95},
        "backend":"local", "shadow":true, "timeout_ms":500,
        "prompt_version":"review-v1",
        "max_chars":if case == Case::Incomplete { 12 } else { 12_000 },
    }))
    .unwrap();
    let registry = Registry::new(
        std::collections::BTreeMap::from([(key, config)]),
        [Backend::Portable(Arc::new(backend))],
    )
    .unwrap();
    let action = Subject::Tool {
        invocation_id: None,
        operation_id: session.next_id(),
        call,
        cwd: "/fixture".into(),
    };
    let before = session.state().clone();
    let task = registry
        .prepare(
            session,
            APPROVAL_ASSESSMENT,
            &action,
            DecisionQuestion::yes_no("Proceed with this call?").unwrap(),
        )
        .unwrap();
    let cancel = CancellationToken::new();
    if case == Case::Timeout {
        tokio::time::advance(Duration::from_secs(1)).await;
    } else if case == Case::Cancelled {
        cancel.cancel();
    }
    let result = task
        .run(&cancel)
        .await
        .unwrap()
        .commit(session, &action)
        .unwrap();
    let expected = match case {
        Case::Timeout => (Status::Timeout, Disposition::Unavailable),
        Case::Cancelled => (Status::Cancelled, Disposition::Unavailable),
        Case::Malformed | Case::Conflicting => (Status::Invalid, Disposition::Unavailable),
        Case::Failed => (Status::Unavailable, Disposition::Unavailable),
        Case::Incomplete => (Status::Answered, Disposition::Incomplete),
        _ => (Status::Answered, Disposition::Shadow),
    };
    assert_eq!(
        (result.observation.status, result.disposition),
        expected,
        "{case:?}"
    );
    assert_eq!(result.answer(), None);
    assert_eq!(session.state().controls, before.controls);
    assert_eq!(session.state().grants, before.grants);
    assert_eq!(session.state().operations, before.operations);
    assert_eq!(session.state().context, before.context);
}

fn prompts(session: &Session, invocations: &[InvocationId]) -> Vec<Value> {
    invocations
        .iter()
        .map(|&id| {
            let input = &session.state().invocations.get(id).unwrap().input;
            let request: CanonicalRequest =
                crate::controls::read_object(session, input.request_ref).unwrap();
            let items: Vec<_> = request.items.into_iter().map(|row| row.item).collect();
            json!([request.preamble, items])
        })
        .collect()
}

#[tokio::test(start_paused = true)]
async fn predictions_leave_prompts_permissions_and_effects_unchanged() {
    for effect in ["ask", "deny"] {
        let mut baseline = None;
        for case in [
            Case::Off,
            Case::Yes,
            Case::No,
            Case::Uncertain,
            Case::Malformed,
            Case::Conflicting,
            Case::Failed,
            Case::Timeout,
            Case::Cancelled,
            Case::Incomplete,
        ] {
            let trace = Arc::new(Timeline::default());
            let turn =
                Turn::new()
                    .tool_call("a", "probe", json!({}))
                    .tool_call("b", "change", json!({}));
            let mut agent = agent(two_turns(turn, "b"), probes(&trace), None);
            if effect == "deny" {
                agent
                    .scheduler
                    .rules
                    .push(Layer::User, Rule::deny(ToolSelector::name("change")));
            }
            if case != Case::Off {
                for (id, name) in [("a", "probe"), ("b", "change")] {
                    observe(
                        &mut agent.session,
                        case,
                        ToolCallBlock::new(id, name, json!({})),
                    )
                    .await;
                }
            }
            let run = agent.run().await.unwrap();
            assert_eq!(run.stop, LoopStop::EndTurn);
            assert_eq!(run.operations.len(), 2);
            assert_eq!(
                recorded(&agent, run.operations[0])["decision"]["effect"],
                "allow"
            );
            let denied = recorded(&agent, run.operations[1]);
            assert_eq!(denied["decision"]["effect"], effect);
            assert_eq!(denied["is_error"], true);
            assert_eq!(agent.session.state().grants.active().count(), 0);
            assert_eq!(*trace.seen.lock().unwrap(), ["start probe", "end probe"]);
            let actual = prompts(&agent.session, &run.invocations);
            assert_eq!(
                baseline.get_or_insert_with(|| actual.clone()),
                &actual,
                "{case:?}"
            );
        }
    }
}
