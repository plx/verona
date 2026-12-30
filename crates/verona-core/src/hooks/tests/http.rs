//! HTTP decisions and per-handler failure policy in a real agent loop (#277).

use std::time::Duration;
use verona_hooks::{FailurePolicy, http::HttpHook};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

use super::*;

async fn fixture(
    response: ResponseTemplate,
    policy: FailurePolicy,
    feedback: &str,
) -> (AgentLoop, Arc<Trace>, MockServer) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(response)
        .expect(1)
        .mount(&server)
        .await;
    let hook = HttpHook::new(&server.uri(), Duration::from_secs(20), policy).unwrap();
    let trace = Arc::new(Trace::default());
    let mut hooks = Registry::default();
    hooks
        .register(Point::BeforeTool, "report", Arc::new(hook))
        .unwrap();
    hooks
        .register(Point::BeforeTool, "later", Arc::<Trace>::clone(&trace))
        .unwrap();
    let script = Script::new().turn(call()).turn(
        Turn::new()
            .expect(Matcher::tool_result("one"))
            .expect(Matcher::contains_text(feedback))
            .text("done"),
    );
    let agent = agent_with_hooks(&trace, script, hooks).await;
    (agent, trace, server)
}

#[tokio::test]
async fn a_real_endpoint_can_refuse_and_the_journal_matches_the_request() {
    let reason = "Please check the report first.";
    let decision = Outcome::Block {
        reason: reason.into(),
    };
    let (mut agent, trace, server) = fixture(
        ResponseTemplate::new(200).set_body_json(&decision),
        FailurePolicy::Continue,
        reason,
    )
    .await;
    assert_eq!(agent.run().await.unwrap().stop, LoopStop::EndTurn);
    assert!(trace.calls.lock().unwrap().is_empty());
    assert_eq!(trace.points(), Vec::<Point>::new());
    let sent: Request =
        serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
    let session = agent.session();
    let hook = session
        .state()
        .operations
        .records()
        .find(|op| op.origin_invocation_id.is_none())
        .unwrap();
    assert_eq!(hook.state, OperationState::Completed);
    assert_eq!(
        read_object::<Request>(session, hook.request_ref).unwrap(),
        sent
    );
    assert_eq!(
        read_object::<Outcome>(session, hook.result_ref.unwrap()).unwrap(),
        decision
    );
    assert!(matches!(sent.event, Event::BeforeTool { call, .. }
        if call.name.as_str() == "probe" && call.arguments["label"] == "original"));
    let cold = Session::open(session.env().clone(), session.id()).unwrap();
    assert_eq!(cold.state(), session.state());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn policy_controls_only_failure_and_keeps_the_failed_record() {
    for (policy, feedback) in [
        (FailurePolicy::Block, "failed before dispatch"),
        (FailurePolicy::Continue, "probe completed"),
    ] {
        let (mut agent, trace, _server) =
            fixture(ResponseTemplate::new(503), policy, feedback).await;
        assert_eq!(agent.run().await.unwrap().stop, LoopStop::EndTurn);
        let expected = usize::from(policy == FailurePolicy::Continue);
        assert_eq!(trace.calls.lock().unwrap().len(), expected);
        assert_eq!(trace.points().len(), expected);
        let session = agent.session();
        let hook = session
            .state()
            .operations
            .records()
            .find(|op| {
                read_object::<Request>(session, op.request_ref)
                    .is_ok_and(|r| r.handler.as_str() == "report")
            })
            .unwrap();
        assert_eq!(hook.state, OperationState::Failed);
        assert!(hook.result_ref.is_some());
    }
}

#[tokio::test]
async fn continue_on_error_never_overrides_an_interrupt() {
    let (mut agent, trace, server) = fixture(
        ResponseTemplate::new(200).set_delay(Duration::from_secs(20)),
        FailurePolicy::Continue,
        "unused",
    )
    .await;
    let steering = agent.steering();
    let (run, _) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(agent.run(), async {
            while server.received_requests().await.unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            steering.interrupt(None).await.unwrap()
        })
    })
    .await
    .unwrap();
    assert_eq!(run.unwrap().stop, LoopStop::Interrupted);
    assert_eq!(trace.points(), Vec::<Point>::new());
    assert!(trace.calls.lock().unwrap().is_empty());
    assert!(
        agent.session().state().operations.records().any(|op| {
            op.origin_invocation_id.is_none() && op.state == OperationState::Cancelled
        })
    );
}
