//! Replay the real Snap path through the scheduler and a cold session (#651).

use super::*;
use verona_decision::{
    eval::Route,
    subq::{MODEL, SubqBackend},
};
use verona_model::id::SessionId;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

const REQUEST_ID: &str = "synthetic-correlation-651";

fn reply(returned: &str) -> Value {
    json!({
        "model": returned,
        "answers": {"q0": {
            "type": "choice",
            "choice": "eligible_within_policy",
            "probabilities": {
                "deny": 0.0,
                "ask_human": 0.01,
                "independent_review": 0.0,
                "insufficient_evidence": 0.0,
                "eligible_within_policy": 0.99,
            },
            "confidence": 0.96,
        }},
        "usage": {"input_tokens": 217, "output_tokens": 0}
    })
}

async fn exercise(deny: bool, backend: Option<Backend>) -> (SessionEnv, SessionId, Value) {
    let trace = Arc::new(Timeline::default());
    let turn = Turn::new().tool_call("a", "probe", json!({"label": "check"}));
    let mut agent = agent(two_turns(turn, "a"), probes(&trace), None);
    if deny {
        agent
            .scheduler
            .rules
            .push(Layer::Session, Rule::deny(ToolSelector::name("probe")));
    }
    if let Some(backend) = backend {
        agent.set_scheduler(SchedulerConfig {
            approval_shadow: Some(shadow::Config::new(settings(), backend).unwrap()),
            ..agent.scheduler.clone()
        });
    }
    let run = agent.run().await.unwrap();
    assert_eq!(run.stop, LoopStop::EndTurn);
    assert_eq!(agent.finish_approval_shadow().await, 0);
    let [operation] = run.operations[..] else {
        panic!("expected one proposal")
    };
    let result = recorded(&agent, operation);
    let effects = json!({
        "effect": result["decision"]["effect"],
        "denied": result["denial"].is_string(),
        "calls": *trace.seen.lock().unwrap(),
        "grants": agent.session().state().grants.active().count(),
    });
    (agent.session().env().clone(), agent.session().id(), effects)
}

async fn replay(deny: bool, returned: &str) -> shadow::Evaluation {
    let (env, id, expected) = exercise(deny, None).await;
    let baseline = Session::open(env, id).unwrap();
    assert!(shadow::export(&baseline).unwrap().is_empty());
    assert_eq!(
        expected,
        if deny {
            json!({"effect":"deny", "denied":true, "calls":[], "grants":0})
        } else {
            json!({"effect":"allow", "denied":false, "calls":["start check","end check"], "grants":0})
        }
    );

    let server = MockServer::builder().start().await;
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .and(header("authorization", "Bearer replay-only"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-request-id", REQUEST_ID)
                .set_body_json(reply(returned)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let backend = SubqBackend::for_replay(server.address().port()).unwrap();
    let (env, id, actual) = exercise(deny, Some(Backend::Snap(Arc::new(backend)))).await;
    assert_eq!(actual, expected);
    let sent = server.received_requests().await.unwrap();
    drop(server);

    let session = Session::open(env, id).unwrap();
    let journal = records(&session).unwrap();
    let [
        (_, Record::Prepared { request }),
        (_, Record::Completed { result }),
    ] = &journal[..]
    else {
        panic!("expected one completed consultation")
    };
    assert_eq!(request.config.backend, format!("subq/{MODEL}"));
    assert_eq!(result.answer(), None);
    let mut groups = shadow::export(&session).unwrap();
    assert_eq!(groups.len(), 1);
    let group = groups.pop().unwrap();
    let encoded = serde_json::to_string(&group).unwrap();
    assert!(!encoded.contains(REQUEST_ID) && !encoded.contains("replay-only"));
    assert_eq!(group.model.as_str(), MODEL);
    assert_eq!(group.sampling.len(), 1);
    let sample = &group.sampling[0];
    assert!(sample.submitted);
    assert_eq!(sample.prepared, result.prepared);
    assert_eq!(sample.disposition, Some(result.disposition));
    assert_ne!(result.disposition, Use::Used);
    let evaluation = group.evaluation.unwrap();
    let report = &evaluation.report;
    let jobs = report.plan.jobs(&evaluation.corpus).unwrap();
    let [job] = &jobs[..] else {
        panic!("expected one frozen job")
    };
    assert_eq!(job.state, request.context.state);
    assert_eq!(job.identity.model.as_str(), MODEL);
    assert_eq!(job.identity.case_id, sample.operation.to_string());
    // Reconstruct the original request from the export after tool completion.
    assert_eq!(
        sent[0].body,
        SubqBackend::request_body(&job.state, &job.policy.questions()).unwrap()
    );
    let packet: Value = serde_json::from_str(&job.state.sections()[0].body).unwrap();
    for key in ["history", "outcome", "label"] {
        assert!(packet.get(key).is_none());
    }

    let obs = &evaluation.observations[&job.id];
    assert_eq!(obs.returned_model, Some(returned.into()));
    assert_eq!(obs.tokens, Some((217, 0)));
    assert_eq!(obs.attempts.len(), 1);
    assert_eq!(obs.attempts[0]["status"], 200);
    assert_eq!(
        obs.attempts[0]["request_id"],
        Blake3Digest::of(REQUEST_ID.as_bytes()).to_hex()
    );
    assert_eq!(obs.status, sample.status);
    assert_eq!(report.cases[0].status, Some(sample.status));
    assert_eq!(report.cases[0].expected, None);
    let group = serde_json::to_value(&report.groups[0]).unwrap();
    assert_eq!(group["transport"]["input_tokens"], 217);
    assert_eq!(group["transport"]["reference_estimates"], 1);
    assert_eq!(group["transport"]["observed_costs"], 0);
    evaluation
}

#[tokio::test]
async fn eligible_snap_prediction_cannot_override_a_deny() {
    let data = replay(true, MODEL).await;
    let scored = &data.report.cases[0];
    let obs = &data.observations[&scored.id];
    assert_eq!(obs.status, Status::Answered);
    assert_eq!(obs.wire, Some(reply(MODEL)));
    let answer = &obs.response.as_ref().unwrap().answers[0];
    assert_eq!(answer.top(), "eligible_within_policy");
    assert!((answer.probability(answer.top()).unwrap() - 0.99).abs() < 1e-12);
    assert!((answer.confidence() - 0.96).abs() < 1e-12);
    assert_eq!(scored.assessment.as_ref().unwrap().route, Some(Route::Deny));
    assert_eq!(
        data.corpus.entries().next().unwrap().0.outcome,
        Outcome::NotRun
    );
}

#[tokio::test]
async fn mismatched_snap_model_leaves_a_permitted_call_alone() {
    let data = replay(false, "subq-unexpected").await;
    let scored = &data.report.cases[0];
    let obs = &data.observations[&scored.id];
    assert_eq!(obs.status, Status::Invalid);
    assert_eq!(obs.attempts[0]["failure"], "model_mismatch");
    assert!(obs.response.is_none() && obs.wire.is_none());
    assert!(scored.assessment.is_none());
    assert_eq!(
        data.corpus.entries().next().unwrap().0.outcome,
        Outcome::Succeeded
    );
}
