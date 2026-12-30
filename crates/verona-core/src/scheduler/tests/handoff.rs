//! Prove that only a current, interactive plan answer can enable edits (#205).

use super::*;
use verona_permissions::approval::{
    ApprovalDecision, Approver, ApproverUnavailable, RememberScope,
};
use verona_protocol::command::{Control, PermissionMode};
use verona_tools_fs::{state::FileStateTracker, write::WriteTool};
use verona_tools_session::plan::{self, PlanTool, handoff::SubmitPlan};
use verona_types::MediaType;

fn save() -> Turn {
    Turn::new().tool_call(
        "save",
        "update_plan",
        json!({"items":[
            {"text":"Read the example","status":"completed"},
            {"text":"a".repeat(499),"status":"in_progress"},
            {"text":"Check synthetic-secret and write the result","status":"pending"}
        ]}),
    )
}

fn submit() -> Turn {
    Turn::new().tool_call("present", "submit_plan", json!({}))
}

fn planning(script: Script) -> (AgentLoop, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("workspace");
    let env: SharedEnvironment = Arc::new(LocalEnvironment::new(dir.path()).expect("local"));
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(PlanTool),
        Arc::new(SubmitPlan),
        Arc::new(WriteTool::new(Arc::new(FileStateTracker::new()))),
    ];
    let mut agent = agent(script, tools, Some(EnvironmentHandle::new(env)));
    agent
        .scheduler
        .secrets
        .add_credential(&Secret::new("synthetic-secret"));
    agent
        .session_mut()
        .set_control(Control::PermissionMode {
            mode: PermissionMode::Plan,
        })
        .expect("read-only");
    (agent, dir)
}

#[derive(Debug, Default)]
struct Review {
    accept: bool,
    requests: Mutex<Vec<ApprovalRequest>>,
}

#[async_trait]
impl Approver for Review {
    async fn approve(
        &self,
        request: &ApprovalRequest,
    ) -> Result<ApprovalDecision, ApproverUnavailable> {
        self.requests
            .lock()
            .expect("requests")
            .push(request.clone());
        Ok(if self.accept {
            ApprovalDecision::AllowAndRemember {
                scope: RememberScope::Session,
            }
        } else {
            ApprovalDecision::deny("revise the last task")
        })
    }
}

fn answer(agent: &mut AgentLoop, accept: bool) -> Arc<Review> {
    let review = Arc::new(Review {
        accept,
        ..Review::default()
    });
    agent.scheduler.approvals =
        ApprovalFlow::interactive(ApprovalConfig::default(), Arc::<Review>::clone(&review));
    review
}

#[tokio::test]
async fn approval_sees_the_same_reopened_plan_when_text_was_stored_first() {
    let script = || {
        Script::new()
            .turn(save())
            .turn(Turn::new().text("saved"))
            .turn(submit())
            .turn(Turn::new().text("done"))
    };
    let mut captured: Option<Vec<u8>> = None;
    for first in [MediaType::JSON, MediaType::TEXT_PLAIN] {
        let (mut agent, _dir) = planning(script());
        // This also scrubs a status in the model-facing structured output.
        agent
            .scheduler
            .secrets
            .add_credential(&Secret::new("pending"));
        if let Some(bytes) = &captured {
            agent.session().put(&first, bytes).unwrap();
        }
        let saved = agent.run().await.unwrap();
        let session = agent.session();
        let op = session.state().operations.get(saved.operations[0]).unwrap();
        let result = session
            .store()
            .get(op.result_ref.unwrap().as_digest())
            .unwrap();
        assert_eq!(result.meta.media_type, first);
        if let Some(bytes) = &captured {
            assert_eq!(&result.bytes, bytes);
        } else {
            captured = Some(result.bytes);
        }
        assert_eq!(
            recorded(&agent, op.id)["structured"]["items"][2]["status"],
            "[REDACTED]"
        );
        let mut cold = Session::open(session.env().clone(), session.id()).unwrap();
        let restored = cold.plan().unwrap();
        assert_eq!(restored.items.len(), 3);
        assert_eq!(
            restored.items[2].text,
            "Check [REDACTED] and write the result"
        );
        assert_eq!(restored.items[2].status, plan::Status::Pending);
        assert_eq!(agent.session_mut().plan().unwrap(), restored);

        let reopened = Session::open(cold.env().clone(), cold.id()).unwrap();
        let mut resumed = AgentLoop::start(reopened, agent.setup).unwrap();
        let review = answer(&mut resumed, true);
        resumed
            .submit(&Item::text(Role::User, "Present the plan."))
            .unwrap();
        resumed.run().await.unwrap();
        let requests = review.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].summary.contains(&restored.items[2].text));
        assert!(!requests[0].summary.contains("synthetic-secret"));
    }
}

// Vary one piece of the evidence from a real saved plan at a time.
fn complete(
    session: &mut Session,
    invocation: Option<InvocationId>,
    request: verona_model::id::ObjectRef,
    result: &Value,
) -> OperationId {
    let id = session.next_id();
    let record = OperationRecord::requested(id, session.id(), None, invocation, request);
    let settled = OperationSettled {
        operation_id: id,
        result_ref: Some(session.put_json(result).unwrap()),
    };
    session
        .commit(vec![
            EventDraft::new(
                session.next_id(),
                ActorRef::Harness,
                Payload::OperationRequested(record),
            ),
            EventDraft::new(
                session.next_id(),
                ActorRef::Harness,
                Payload::OperationCompleted(settled),
            ),
        ])
        .unwrap();
    id
}

#[tokio::test]
async fn plan_reads_denials_legacy_results_and_lookalikes_cannot_replace_a_saved_plan() {
    let (mut agent, _dir) = planning(two_turns(save(), "save"));
    agent
        .scheduler
        .rules
        .push(Layer::Session, Rule::ask(ToolSelector::name("update_plan")));
    answer(&mut agent, true);
    let run = agent.run().await.unwrap();
    let mut result = recorded(&agent, run.operations[0]);
    assert_eq!(result["decision"]["effect"], "ask");
    let session = agent.session_mut();
    let op = session.state().operations.get(run.operations[0]).unwrap();
    let request_ref = op.request_ref;
    let invocation = op.origin_invocation_id;
    let saved = session.plan().unwrap();
    assert_eq!(saved.items.len(), 3);
    result["plan_update"] = json!({"items":[]});

    let request: Value = crate::controls::read_object(session, request_ref).unwrap();
    complete(session, None, request_ref, &result);
    let plain = session
        .put(&MediaType::TEXT_PLAIN, b"unrelated request")
        .unwrap();
    complete(session, invocation, plain, &result);
    let mut read = request.clone();
    read["arguments"] = json!({});
    let read = session.put_json(&read).unwrap();
    complete(session, invocation, read, &result);
    let mut other = request.clone();
    other["name"] = json!("other");
    let other = session.put_json(&other).unwrap();
    complete(session, invocation, other, &result);
    let mut denied = request.clone();
    denied["authorization"]["denial"] = json!("refused");
    let denied = session.put_json(&denied).unwrap();
    complete(session, invocation, denied, &result);
    let mut mismatched = result.clone();
    mismatched["decision"]["tool"] = json!("other");
    complete(session, invocation, request_ref, &mismatched);
    complete(
        session,
        invocation,
        request_ref,
        &json!({"plan_update":{"items":[]}}),
    );
    for (key, value) in [("denial", json!("refused")), ("is_error", json!(true))] {
        let mut failed = result.clone();
        failed[key] = value;
        complete(session, invocation, request_ref, &failed);
    }
    result.as_object_mut().unwrap().remove("plan_update");
    complete(session, invocation, request_ref, &result);
    assert_eq!(session.plan().unwrap(), saved);
    let mut cold = Session::open(session.env().clone(), session.id()).unwrap();
    assert_eq!(cold.plan().unwrap(), saved);
}

#[tokio::test]
async fn a_plan_survives_an_authorizing_rule_with_an_unknown_field() {
    let (mut agent, _dir) = planning(two_turns(save(), "save"));
    let run = agent.run().await.unwrap();
    let mut result = recorded(&agent, run.operations[0]);
    let session = agent.session_mut();
    let op = session.state().operations.get(run.operations[0]).unwrap();
    let invocation = op.origin_invocation_id;
    let mut request: Value = crate::controls::read_object(session, op.request_ref).unwrap();
    // A newer version recorded a rule with a field this one does not know.
    // The rule authorizes nothing here, so the saved plan still counts.
    let rule = json!({"effect":"allow","tool":{"name":"update_plan"},"until":"2027-01-01"});
    let matched = |effect: &str| {
        json!({
            "effect":effect, "tool":"update_plan", "mode":"default", "requested_mode":"default",
            "reason":{"rule":{"layer":"session","index":0,"rule":rule}},
        })
    };
    let approval = json!({
        "id":"save", "source":{"kind":"approver"},
        "decision":{"kind":"allow-and-remember","scope":"session"},
        "remembered":{"scope":"session","rule":rule},
    });
    for (text, decision, approval) in [
        ("allowed by a rule", matched("allow"), Value::Null),
        ("allowed by a person", matched("ask"), approval),
    ] {
        request["authorization"]["decision"] = decision.clone();
        request["authorization"]["approval"] = approval.clone();
        result["decision"] = decision;
        result["approval"] = approval;
        result["plan_update"] = json!({"items":[{"text":text,"status":"pending"}]});
        let request = session.put_json(&request).unwrap();
        complete(session, invocation, request, &result);
        let mut cold = Session::open(session.env().clone(), session.id()).unwrap();
        for reader in [&mut *session, &mut cold] {
            assert_eq!(reader.plan().unwrap().items[0].text, text);
        }
    }
}

#[tokio::test]
async fn a_malformed_plan_update_fails_again_until_superseded() {
    let (mut agent, _dir) = planning(two_turns(save(), "save"));
    let run = agent.run().await.unwrap();
    let mut result = recorded(&agent, run.operations[0]);
    let session = agent.session_mut();
    let op = session.state().operations.get(run.operations[0]).unwrap();
    let request_ref = op.request_ref;
    let invocation = op.origin_invocation_id;
    assert_eq!(session.plan().unwrap().items.len(), 3);
    result["plan_update"]["items"][0]["status"] = json!("bogus");
    let id = complete(session, invocation, request_ref, &result);
    let mut cold = Session::open(session.env().clone(), session.id()).unwrap();
    for reader in [session, &mut cold] {
        for _ in 0..2 {
            let error = reader.plan().unwrap_err();
            assert!(matches!(error, SessionError::PlanRecord { operation, .. } if operation == id));
            assert!(std::error::Error::source(&error).is_some());
        }
    }
    result["plan_update"] = json!({"items":[]});
    complete(&mut cold, invocation, request_ref, &result);
    assert_eq!(cold.plan().unwrap(), plan::Plan::default());
}

#[tokio::test]
async fn a_user_action_changes_the_mode_only_after_the_saved_plan_is_approved() {
    let write = |id: &str| Turn::new().tool_call(id, "write", json!({"path":id,"content":"ok"}));
    let script = Script::new()
        .turn(save())
        .turn(write("before"))
        .turn(submit())
        .turn(write("after"))
        .turn(Turn::new().text("done"));
    let (mut agent, dir) = planning(script);
    agent.scheduler.rules.push(
        Layer::Session,
        Rule::allow(ToolSelector::name("submit_plan")),
    );
    let review = answer(&mut agent, true);
    let run = agent.run().await.unwrap();
    assert_eq!(run.stop, LoopStop::EndTurn);
    assert_eq!(run.operations.len(), 4);
    assert_eq!(recorded(&agent, run.operations[1])["is_error"], true);
    assert!(!dir.path().join("before").exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("after")).unwrap(),
        "ok"
    );
    let questions = review.requests.lock().unwrap();
    assert_eq!(questions.len(), 1);
    let prompt = &questions[0];
    assert_eq!(prompt.tool, "submit_plan");
    assert!(prompt.summary.contains("accept-edits"));
    assert!(prompt.summary.contains(&"a".repeat(499)));
    assert!(
        prompt
            .summary
            .ends_with("Check [REDACTED] and write the result\"")
    );
    assert!(!prompt.summary.contains("synthetic-secret"));
    assert_eq!(prompt.suggested_rule, None);
    let receipt = recorded(&agent, run.operations[2]);
    assert_eq!(receipt["structured"]["permission_mode"], "accept-edits");
    assert_eq!(receipt["approval"]["source"]["kind"], "approver");
    let session = agent.session();
    let rows = session
        .env()
        .journal
        .read_events(&session.id(), Seq::ZERO)
        .unwrap();
    let related = rows
        .iter()
        .filter(|event| {
            event.attribution.as_ref().and_then(|a| a.operation_id) == Some(run.operations[2])
        })
        .collect::<Vec<_>>();
    let action = related
        .iter()
        .position(|event| event.kind.as_str() == "config.applied")
        .unwrap();
    assert_eq!(related[action].actor, ActorRef::User);
    assert_eq!(related[action - 1].kind.as_str(), "operation.completed");
    assert_eq!(
        related[action + 1].kind.as_str(),
        "context.transition_committed"
    );
    let mut cold = Session::open(session.env().clone(), session.id()).unwrap();
    assert_eq!(
        cold.settings().unwrap().permission_mode,
        verona_types::PermissionMode::AcceptEdits
    );
    assert_eq!(cold.plan().unwrap().items.len(), 3);
    assert!(!related.iter().any(|row| row.kind.as_str() == "grant.given"));
}

#[tokio::test]
async fn headless_timeout_and_explicit_denial_cannot_promote_a_plan() {
    let config = ApprovalConfig::default();
    for flow in [
        ApprovalFlow::headless(config),
        ApprovalFlow::interactive(
            config.with_timeout(Duration::from_millis(5)),
            Arc::new(DelayedApproval::default()),
        ),
        ApprovalFlow::interactive(config, Arc::new(Review::default())),
    ] {
        let (mut agent, _dir) = planning(
            Script::new()
                .turn(save())
                .turn(submit())
                .turn(Turn::new().text("stop")),
        );
        agent.scheduler.approvals = flow;
        let outcome = agent.run().await.unwrap();
        let result = recorded(&agent, outcome.operations[1]);
        assert_eq!(result["is_error"], true);
        assert!(result.get("denial").is_some());
        assert_eq!(
            agent.permission_mode().unwrap(),
            verona_types::PermissionMode::Plan
        );
    }
}

#[tokio::test]
async fn no_review_for_absent_invalid_denied_or_premature_submissions() {
    let script = Script::new()
        .turn(submit())
        .turn(save())
        .turn(Turn::new().tool_call("replace", "submit_plan", json!({"mode":"bypass"})))
        .turn(
            Turn::new()
                .tool_call("early", "submit_plan", json!({}))
                .tool_call("sibling", "write", json!({"path":"sibling","content":"no"})),
        )
        .turn(Turn::new().text("stop"));
    let (mut agent, dir) = planning(script);
    let review = answer(&mut agent, true);
    let run = agent.run().await.unwrap();
    for index in [0, 2, 3, 4] {
        assert_eq!(recorded(&agent, run.operations[index])["is_error"], true);
    }
    assert!(!dir.path().join("sibling").exists());
    assert!(review.requests.lock().unwrap().is_empty());
    assert_eq!(
        agent.permission_mode().unwrap(),
        verona_types::PermissionMode::Plan
    );
    for denied in [true, false] {
        let (mut agent, _dir) = planning(
            Script::new()
                .turn(save())
                .turn(submit())
                .turn(Turn::new().text("stop")),
        );
        if denied {
            agent.scheduler.rules.push(
                Layer::Session,
                Rule::deny(ToolSelector::name("submit_plan")),
            );
        } else {
            agent
                .session_mut()
                .set_control(Control::PermissionMode {
                    mode: PermissionMode::Default,
                })
                .unwrap();
        }
        let review = answer(&mut agent, true);
        let run = agent.run().await.unwrap();
        assert_eq!(recorded(&agent, run.operations[1])["is_error"], true);
        assert!(review.requests.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn interruption_or_a_repeated_plan_control_supersedes_a_pending_answer() {
    for interrupt in [true, false] {
        let (mut agent, _dir) = planning(
            Script::new()
                .turn(save())
                .turn(submit())
                .turn(Turn::new().text("stop")),
        );
        let review = Arc::new(DelayedApproval::default());
        agent.scheduler.approvals = ApprovalFlow::interactive(
            ApprovalConfig::default(),
            Arc::<DelayedApproval>::clone(&review),
        );
        let steer = agent.steering();
        let (run, ()) = tokio::join!(agent.run(), async {
            review.waiting.notified().await;
            if interrupt {
                steer.interrupt(None).await.unwrap();
            } else {
                steer
                    .set_control(
                        Control::PermissionMode {
                            mode: PermissionMode::Plan,
                        },
                        None,
                    )
                    .await
                    .unwrap();
                review.release.notify_one();
            }
        });
        let run = run.unwrap();
        assert_eq!(
            agent.permission_mode().unwrap(),
            verona_types::PermissionMode::Plan
        );
        if interrupt {
            assert_eq!(run.stop, LoopStop::Interrupted);
        } else {
            assert!(
                recorded(&agent, run.operations[1])["denial"]
                    .as_str()
                    .unwrap()
                    .contains("changed")
            );
        }
    }
}

#[tokio::test]
async fn older_epochs_cannot_invoke_a_new_plan_handoff() {
    let script = Script::new()
        .turn(save())
        .turn(submit())
        .turn(Turn::new().text("done"));
    let mut agent = agent_with_preamble(
        script,
        vec![Arc::new(PlanTool), Arc::new(SubmitPlan)],
        None,
        |prompt, tools| {
            let mut preamble = RequestPreamble::assemble(prompt, tools);
            preamble
                .base
                .tools
                .retain(|entry| entry.spec.name() != "submit_plan");
            preamble
        },
    );
    agent
        .session_mut()
        .set_control(Control::PermissionMode {
            mode: PermissionMode::Plan,
        })
        .unwrap();
    let review = answer(&mut agent, true);
    let run = agent.run().await.unwrap();
    assert_eq!(recorded(&agent, run.operations[1])["is_error"], true);
    assert!(review.requests.lock().unwrap().is_empty());
    assert_eq!(
        agent.permission_mode().unwrap(),
        verona_types::PermissionMode::Plan
    );
}
