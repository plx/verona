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
        config: LoopConfig::new(ModelConfig::new("scripted")),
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
    assert!(
        proposal
            .informed_by
            .as_ref()
            .unwrap()
            .outstanding_operations
            .is_empty()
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
