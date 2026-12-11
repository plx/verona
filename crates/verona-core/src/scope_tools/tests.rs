//! Normal engine-entry scenarios for the scope tools (#113).
use super::*;
use crate::r#loop::{AgentLoop, LoopConfig, LoopStop};
use crate::prepare::{ModelConfig, RequestPreamble};
use crate::session::{EventDraft, Session, SessionEnv};
use verona_content::item::{Item, Role};
use verona_model::apply::Payload;
use verona_model::control::{ApprovalMode, ControlChange, DecisionKind};
use verona_model::entry::EntryBody;
use verona_model::id::Seq;
use verona_model::outcome::ContractResult;
use verona_model::refs::ActorRef;
use verona_permissions::rule::{Layer, Rule, ToolSelector};
use verona_prompt::system::SystemPrompt;
use verona_provider::adapter::Credentials;
use verona_store::journal::SqliteJournal;
use verona_store::objects::MemoryObjectStore;
use verona_testkit::scripted::{Matcher, Script, ScriptedProvider, Turn};
use verona_tools::registry::ToolRegistry;

struct Read;
#[async_trait]
impl Tool for Read {
    fn name(&self) -> &'static str {
        "lookup"
    }
    fn description(&self) -> &'static str {
        "Read a record."
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object"})
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }
    async fn call(&self, _: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::text(args["text"].as_str().unwrap()))
    }
}

fn engine(script: Script, mode: ApprovalMode) -> (AgentLoop, Arc<ScriptedProvider>) {
    configured(script, mode, LoopConfig::new(ModelConfig::new("scripted")))
}

fn configured(
    script: Script,
    mode: ApprovalMode,
    config: LoopConfig,
) -> (AgentLoop, Arc<ScriptedProvider>) {
    let provider = Arc::new(ScriptedProvider::new(script));
    let mut session = Session::create(SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    ))
    .unwrap();
    session
        .commit(vec![EventDraft::new(
            session.next_id(),
            ActorRef::User,
            Payload::ControlChanged(ControlChange::ApprovalMode {
                decision: DecisionKind::LifecycleProposal,
                mode,
            }),
        )])
        .unwrap();
    let mut registry = ToolRegistry::new();
    registry
        .register(ToolOrigin::Builtin, Arc::new(Read))
        .unwrap();
    let setup = LoopSetup {
        adapter: provider.clone(),
        credentials: Credentials::None,
        preamble: RequestPreamble::assemble(&SystemPrompt { blocks: vec![] }, &registry),
        tools: Arc::new(registry),
        environment: None,
        config,
    }
    .with_scope_tools()
    .unwrap();
    let mut agent = AgentLoop::start(session, setup).unwrap();
    for name in ["scope_enter", "scope_finish"] {
        agent
            .scheduler
            .rules
            .push(Layer::Session, Rule::allow(ToolSelector::name(name)));
    }
    agent
        .submit(&Item::text(Role::User, "Investigate the build."))
        .unwrap();
    (agent, provider)
}

#[tokio::test]
async fn scoped_work_rejects_an_invalid_finish_and_replaces_the_opening_call() {
    let script = Script::new()
        .turn(Turn::new().expect(Matcher::declares_tool("scope_finish"))
            .tool_call("open","scope_enter",json!({"goal":"Investigate the build and prove which test fails","brief":"Investigate build","outcome_contract":{"type":"object","required":["test"],"properties":{"test":{"type":"string"}}}}))
            .tool_call("sibling","lookup",json!({"text":"retained-sibling"}))
            .tool_call("extra","scope_enter",json!({"goal":"extra"})))
        .turn(Turn::new().expect(Matcher::tool_result("open")).expect(Matcher::tool_result("extra"))
            .expect(Matcher::tool_result("sibling")).expect(Matcher::contains_text("Outstanding operations: none"))
            .tool_call("work","lookup",json!({"text":"attempt-only-evidence"})))
        .turn(Turn::new().expect(Matcher::tool_result("work")).tool_call("bad","scope_finish",json!({"narrative":"draft"})))
        .turn(Turn::new().expect(Matcher::tool_result("bad")).tool_call("good","scope_finish",json!({"narrative":"run the parser test","structured":{"test":"parse"}})))
        .turn(Turn::new().expect(Matcher::tool_result("open")).expect(Matcher::tool_result("sibling")).text("done"));
    let (mut agent, provider) = engine(script, ApprovalMode::AcceptAll);
    let run = agent.run().await.unwrap();
    assert_eq!(run.stop, LoopStop::EndTurn);
    let requests = provider.canonical_requests();
    let before = serde_json::to_string(&requests[3]).unwrap();
    assert!(before.contains("scope's contract"));
    let after = serde_json::to_string(&requests[4]).unwrap();
    assert!(after.contains("run the parser test"));
    assert!(after.contains("retained-sibling"));
    assert!(!after.contains("attempt-only-evidence"));
    assert!(!after.contains("Scope finished."));
    let s = agent.session();
    assert!(s.state().context.stack().unwrap().is_empty());
    assert_eq!(s.state().attempts.attempts().count(), 1);
    assert_eq!(s.state().operations.outstanding().count(), 0);
    let (entry, outcome) = s
        .state()
        .context
        .head()
        .unwrap()
        .iter_rev()
        .find_map(|e| match e.body {
            EntryBody::ScopeResult { outcome_id, .. } => {
                Some((e, s.state().context.outcome(outcome_id).unwrap()))
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(
        outcome.contract_check.as_ref().unwrap().result,
        ContractResult::Met
    );
    let proposal = s
        .state()
        .context
        .proposal_committed_at(entry.base.defined_by)
        .unwrap();
    assert_eq!(
        proposal
            .informed_by
            .as_ref()
            .unwrap()
            .outstanding_operations,
        []
    );
    let reject = s
        .env()
        .journal
        .read_events(&s.id(), Seq::ZERO)
        .unwrap()
        .into_iter()
        .filter(|e| {
            e.kind.as_str() == "proposal.verdict_recorded" && e.data["decision"] == "reject"
        })
        .count();
    assert_eq!(reject, 2);
    let reopened = Session::open(s.env().clone(), s.id()).unwrap();
    assert_eq!(s.state(), reopened.state());
}

#[tokio::test]
async fn manual_mode_requires_a_lifecycle_verdict_even_with_tool_permission() {
    let script = Script::new()
        .turn(Turn::new().tool_call("open", "scope_enter", json!({"goal":"Build"})))
        .turn(
            Turn::new()
                .expect(Matcher::tool_result("open"))
                .text("done"),
        );
    let (mut agent, _) = engine(script, ApprovalMode::Manual);
    agent.run().await.unwrap();
    assert_eq!(agent.session().state().attempts.attempts().count(), 0);
    assert_eq!(agent.session().state().operations.outstanding().count(), 0);
}

#[tokio::test]
async fn manual_acceptance_records_the_user_and_exact_pressure_measurement() {
    use std::num::NonZeroUsize;
    use verona_model::pressure::{PressureMeasured, PressureTier};
    use verona_permissions::approval::{
        ApprovalConfig, ApprovalDecision, ApprovalFlow, ApprovalRequest, Approver,
        ApproverUnavailable,
    };
    #[derive(Debug)]
    struct Confirm;
    #[async_trait]
    impl Approver for Confirm {
        async fn approve(
            &self,
            _: &ApprovalRequest,
        ) -> Result<ApprovalDecision, ApproverUnavailable> {
            Ok(ApprovalDecision::AllowOnce)
        }
    }
    let script = Script::new()
        .turn(Turn::new().tool_call("o", "scope_enter", json!({"goal":"test"})))
        .turn(
            Turn::new()
                .expect(Matcher::contains_text("Context pressure: soft"))
                .tool_call("f", "scope_finish", json!({})),
        );
    let config =
        LoopConfig::new(ModelConfig::new("scripted")).with_max_iterations(NonZeroUsize::MIN);
    let (mut agent, _) = configured(script, ApprovalMode::Manual, config);
    agent.scheduler.approvals =
        ApprovalFlow::interactive(ApprovalConfig::default(), Arc::new(Confirm));
    agent.run().await.unwrap();
    let s = &mut agent.session;
    let at = s.event_ref(s.next_id());
    let measure = PressureMeasured {
        revision_id: s.state().head_revision_id.unwrap(),
        model_config_ref: s.put_json(&"scripted").unwrap(),
        estimated_tokens: 800,
        budget_tokens: 1000,
        tier: PressureTier::Soft,
    };
    s.commit(vec![EventDraft::new(
        at.event_id,
        ActorRef::Harness,
        Payload::PressureMeasured(measure),
    )])
    .unwrap();
    agent.run().await.unwrap();
    let s = agent.session();
    let result = s.state().context.head().unwrap().head().unwrap();
    let proposal = s
        .state()
        .context
        .proposal_committed_at(result.base.defined_by)
        .unwrap();
    assert_eq!(proposal.informed_by.as_ref().unwrap().pressure, Some(at));
    assert_eq!(
        s.state()
            .context
            .proposal(proposal.id)
            .unwrap()
            .verdict
            .as_ref()
            .unwrap()
            .decided_by,
        ActorRef::User
    );
    assert_eq!(s.state().context.stack().unwrap().len(), 0);
}

#[tokio::test]
async fn interrupt_before_scope_dispatch_or_during_lifecycle_approval_cannot_open_an_attempt() {
    use verona_model::operation::OperationState;
    use verona_permissions::approval::{
        ApprovalConfig, ApprovalDecision, ApprovalFlow, ApprovalRequest, Approver,
        ApproverUnavailable,
    };
    #[derive(Default, Debug)]
    struct Waiting(tokio::sync::Notify);
    #[async_trait]
    impl Approver for Waiting {
        async fn approve(
            &self,
            _: &ApprovalRequest,
        ) -> Result<ApprovalDecision, ApproverUnavailable> {
            self.0.notify_one();
            std::future::pending().await
        }
    }
    for during_lifecycle in [true, false] {
        let mut turn =
            Turn::new().tool_call("opening", "scope_enter", json!({"goal":"Check the build"}));
        let mode = if during_lifecycle {
            ApprovalMode::Manual
        } else {
            turn = turn.tool_call("other", "lookup", json!({"text":"sibling"}));
            ApprovalMode::AcceptAll
        };
        let (mut agent, _) = engine(Script::new().turn(turn), mode);
        if !during_lifecycle {
            agent
                .scheduler
                .rules
                .push(Layer::Session, Rule::ask(ToolSelector::name("lookup")));
        }
        let waiting = Arc::new(Waiting::default());
        agent.scheduler.approvals =
            ApprovalFlow::interactive(ApprovalConfig::default(), waiting.clone());
        let steer = agent.steering();
        let (run, ()) = tokio::join!(agent.run(), async {
            waiting.0.notified().await;
            steer.interrupt(None).await.unwrap();
        });
        let result = run.unwrap();
        assert_eq!(result.stop, LoopStop::Interrupted);
        let s = agent.session();
        assert_eq!(s.state().attempts.attempts().count(), 0);
        assert_eq!(
            s.state()
                .operations
                .get(result.operations[0])
                .unwrap()
                .state,
            OperationState::Cancelled
        );
        let starts = s
            .env()
            .journal
            .read_events(&s.id(), Seq::ZERO)
            .unwrap()
            .into_iter()
            .filter(|e| {
                e.kind.as_str() == "operation.started"
                    && e.data["operation_id"] == result.operations[0].to_string()
            })
            .count();
        assert_eq!(starts, usize::from(during_lifecycle));
    }
}
