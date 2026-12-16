//! Prove that only a current, interactive plan answer can enable edits (#205).

use super::*;
use verona_permissions::approval::{
    ApprovalDecision, Approver, ApproverUnavailable, Fallback, RememberScope,
};
use verona_protocol::command::{Control, PermissionMode};
use verona_tools_fs::{state::FileStateTracker, write::WriteTool};
use verona_tools_session::plan::{self, PlanTool, handoff::SubmitPlan};

fn save() -> Turn {
    Turn::new().tool_call(
        "save",
        plan::NAME,
        json!({"items":[
            {"text":"Read the example","status":"completed"},
            {"text":"a".repeat(499),"status":"in_progress"},
            {"text":"Check synthetic-secret and write the result","status":"pending"}
        ]}),
    )
}

fn submit() -> Turn {
    Turn::new().tool_call("present", SUBMIT_PLAN, json!({}))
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
    agent.scheduler.secrets.add_credential("synthetic-secret");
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
        ApprovalFlow::interactive(ApprovalConfig::default(), review.clone());
    review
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
    agent
        .scheduler
        .rules
        .push(Layer::Session, Rule::allow(ToolSelector::name(SUBMIT_PLAN)));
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
    assert_eq!(prompt.tool, SUBMIT_PLAN);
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
        PermissionMode::AcceptEdits
    );
    assert_eq!(cold.plan().unwrap().items.len(), 3);
    assert!(!related.iter().any(|row| row.kind.as_str() == "grant.given"));
}

#[tokio::test]
async fn headless_timeout_and_explicit_denial_cannot_promote_a_plan() {
    let permissive = ApprovalConfig::default().with_fallback(Fallback::Allow);
    for flow in [
        ApprovalFlow::headless(permissive),
        ApprovalFlow::interactive(
            permissive.with_timeout(Duration::from_millis(5)),
            Arc::new(DelayedApproval::default()),
        ),
        ApprovalFlow::interactive(permissive, Arc::new(Review::default())),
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
        .turn(Turn::new().tool_call("replace", SUBMIT_PLAN, json!({"mode":"bypass"})))
        .turn(
            Turn::new()
                .tool_call("early", SUBMIT_PLAN, json!({}))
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
            agent
                .scheduler
                .rules
                .push(Layer::Session, Rule::deny(ToolSelector::name(SUBMIT_PLAN)));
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
        agent.scheduler.approvals =
            ApprovalFlow::interactive(ApprovalConfig::default(), review.clone());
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
                .retain(|entry| entry.spec.name() != SUBMIT_PLAN);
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
