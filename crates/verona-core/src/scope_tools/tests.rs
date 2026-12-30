//! Normal engine-entry scenarios for the scope tools (#113).
mod costs;
mod full_goal;
mod goals;
mod handles;
mod openings;
mod pressure;
mod request_cut;
mod retries;
mod succeed;
mod unasked;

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
use verona_types::secret::Secret;

#[test]
fn the_guidance_names_only_declared_scope_tools() {
    assert_eq!(scope_guidance(|_| true), SCOPE_GUIDANCE);
    assert_eq!(
        scope_guidance(|name| ["scope_finish", "scope_retry", "scope_fold"].contains(&name)),
        "Use scope_finish to close the current attempt and tell the parent what it needs to continue. A rejected finish leaves the attempt open so you can revise it. Use scope_retry for another try at the same goal."
    );
    assert_eq!(scope_guidance(|name| name == "scope_note"), "");
}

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
    configured_with_manuals(script, mode, config, &[], false)
}

fn configured_with_manuals(
    script: Script,
    mode: ApprovalMode,
    config: LoopConfig,
    manuals: &[verona_model::capability::Manual],
    defer_lookup: bool,
) -> (AgentLoop, Arc<ScriptedProvider>) {
    let env = SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    );
    configured_in(env, script, mode, config, manuals, defer_lookup)
}

fn configured_in(
    env: SessionEnv,
    script: Script,
    mode: ApprovalMode,
    config: LoopConfig,
    manuals: &[verona_model::capability::Manual],
    defer_lookup: bool,
) -> (AgentLoop, Arc<ScriptedProvider>) {
    let provider = Arc::new(ScriptedProvider::new(script));
    let mut session = Session::create(env).unwrap();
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
    registry
        .register(
            ToolOrigin::Builtin,
            Arc::new(verona_tools_session::plan::PlanTool),
        )
        .expect("session plan fixture");
    let prompt = SystemPrompt { blocks: vec![] };
    let mut preamble = if defer_lookup {
        RequestPreamble::assemble_with_deferred(&prompt, &registry, |tool| tool.name() == "lookup")
    } else {
        RequestPreamble::assemble(&prompt, &registry)
    };
    preamble
        .index_manuals(session.store(), manuals)
        .expect("fixture capability index");
    let setup = LoopSetup {
        adapter: Arc::<ScriptedProvider>::clone(&provider),
        credentials: Credentials::None,
        preamble,
        tools: Arc::new(registry),
        environment: None,
        config,
    }
    .with_scope_tools()
    .unwrap();
    let mut agent = AgentLoop::start(session, setup).unwrap();
    for name in [
        "scope_enter",
        "scope_finish",
        "scope_retry",
        "scope_rewind",
        "scope_fold",
        "scope_raise",
        "scope_note",
        "scope_export",
    ] {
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
async fn tool_search_authority_ends_when_the_loading_scope_closes() {
    let script = Script::new()
        .turn(Turn::new().tool_call("open", "scope_enter", json!({"goal":"Look up a record"})))
        .turn(Turn::new().tool_call("find", "tool_search", json!({"query":"record"})))
        .turn(Turn::new().tool_call("inside", "lookup", json!({"text":"private record"})))
        .turn(Turn::new().tool_call("close", "scope_finish", json!({"narrative":"Verified"})))
        .turn(Turn::new().tool_call("outside", "lookup", json!({"text":"outside"})))
        .turn(Turn::new().text("done"));
    let (mut agent, provider) = configured_with_manuals(
        script,
        ApprovalMode::AcceptAll,
        LoopConfig::new(ModelConfig::new("scripted")),
        &[],
        true,
    );
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    let requests = provider.canonical_requests();
    let loaded: Vec<_> = requests
        .iter()
        .map(|r| r.items.iter().any(|i| i.tool_load.is_some()))
        .collect();
    assert_eq!(loaded, [false, false, true, true, false, false]);
    assert!(requests.iter().all(|r| r.preamble == requests[0].preamble));
    assert_eq!(
        recorded(&agent, outcome.operations[2])["content"][0]["text"],
        "private record"
    );
    assert!(
        recorded(&agent, outcome.operations[4])["denial"]
            .as_str()
            .unwrap()
            .contains("deferred")
    );
}

#[tokio::test]
async fn the_index_stays_frozen_while_scoped_manuals_enter_and_leave_the_sequence() {
    use verona_model::{
        capability::{Manual, active},
        entry::{CapabilityAction, Retention},
    };
    let manual = Manual {
        name: "build-guide".into(),
        description: "Guide to the build fixture.".into(),
        body: "Follow fixture procedure K-202.".into(),
    };
    let script = Script::new()
        .turn(Turn::new().tool_call(
            "open",
            "scope_enter",
            json!({"goal":"Investigate the compile error"}),
        ))
        .turn(Turn::new().text("Waiting for guidance."))
        .turn(
            Turn::new()
                .expect(Matcher::contains_text("Follow fixture procedure K-202."))
                .tool_call(
                    "done",
                    "scope_finish",
                    json!({"narrative":"Verified the fix."}),
                ),
        )
        .turn(Turn::new().text("Finished."));
    let (mut agent, provider) = configured_with_manuals(
        script,
        ApprovalMode::AcceptAll,
        LoopConfig::new(ModelConfig::new("scripted")),
        &[manual],
        false,
    );
    agent.run().await.unwrap();
    let preamble = &agent.setup.preamble;
    let reference = preamble
        .capability_index()
        .get("build-guide")
        .unwrap()
        .reference;
    let frozen = preamble.object_ref().unwrap();
    let entry = agent
        .session_mut()
        .change_capability(
            reference,
            CapabilityAction::Add,
            Retention::Region,
            ActorRef::User,
        )
        .unwrap();
    assert!(active(agent.session().state().context.head().unwrap()).contains(&reference));
    agent.run().await.unwrap();
    assert!(!active(agent.session().state().context.head().unwrap()).contains(&reference));
    let requests = provider.canonical_requests();
    assert_eq!(requests.len(), 4);
    for (i, request) in requests.iter().enumerate() {
        let prefix = serde_json::to_string(&request.preamble).unwrap();
        assert!(prefix.contains("Guide to the build fixture."));
        assert!(!prefix.contains("K-202"));
        let sequence = serde_json::to_string(&request.items).unwrap();
        assert_eq!(sequence.contains("K-202"), i == 2);
        if i == 2 {
            assert!(sequence.contains(&entry.to_string()));
        }
    }
    assert_eq!(frozen, agent.session().epoch().unwrap().preamble_ref);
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
    assert_eq!(before.matches("Context pressure: unmeasured").count(), 1);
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
    assert_eq!(costs::saved(s).len(), 1);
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
    use verona_model::pressure::PressureTier;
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
        .turn(
            Turn::new()
                .tool_call("o", "scope_enter", json!({"goal":"test"}))
                .tokens(6800, 2),
        )
        .turn(
            Turn::new()
                .expect(Matcher::contains_text("Context pressure: soft"))
                .tool_call("f", "scope_finish", json!({})),
        );
    let (mut agent, provider) = pressure::fixture(script, ApprovalMode::Manual);
    agent.scheduler.approvals =
        ApprovalFlow::interactive(ApprovalConfig::default(), Arc::new(Confirm));
    agent.run().await.unwrap();
    let run = agent.run().await.unwrap();
    provider.assert_finished();
    let s = agent.session();
    let input = &s.state().invocations.get(run.invocations[0]).unwrap().input;
    let at = s.state().pressure_event.unwrap();
    let measured = s.state().pressure.unwrap();
    assert_eq!(measured.revision_id, input.context_revision_id);
    assert_eq!(measured.model_config_ref, input.model_config_ref);
    assert_eq!(measured.tier, PressureTier::Soft);
    assert_eq!(measured.budget_tokens, 8000);
    let result = s.state().context.head().unwrap().head().unwrap();
    let proposal = s
        .state()
        .context
        .proposal_committed_at(result.base.defined_by)
        .unwrap();
    assert_eq!(proposal.informed_by.as_ref().unwrap().pressure, Some(at));
    let verdict = s
        .state()
        .context
        .proposal(proposal.id)
        .unwrap()
        .verdict
        .as_ref()
        .unwrap();
    assert_eq!(verdict.decided_by, ActorRef::User);
    assert_eq!(
        verdict.policy_id,
        s.state().policies.as_ref().unwrap().approval
    );
    assert_eq!(s.state().context.stack().unwrap().len(), 0);
}

fn one_turn(script: Script) -> (AgentLoop, Arc<ScriptedProvider>) {
    let config = LoopConfig::new(ModelConfig::new("scripted"))
        .with_max_iterations(std::num::NonZeroUsize::MIN);
    configured(script, ApprovalMode::AcceptAll, config)
}

fn recorded(agent: &AgentLoop, op: verona_model::id::OperationId) -> Value {
    let reference = agent
        .session()
        .state()
        .operations
        .get(op)
        .unwrap()
        .result_ref
        .unwrap();
    crate::controls::read_object(agent.session(), reference).unwrap()
}

#[tokio::test]
async fn retry_of_an_open_attempt_reanswers_the_original_call_and_preserves_lessons() {
    let (mut agent, provider) = one_turn(Script::new().turn(Turn::new().tool_call(
        "first",
        "scope_enter",
        json!({"goal":"Check the branch"}),
    )));
    agent.run().await.unwrap();
    let first = agent
        .session()
        .state()
        .context
        .stack()
        .unwrap()
        .top()
        .unwrap()
        .attempt_id;
    provider.push(Turn::new().tool_call(
        "restart",
        "scope_retry",
        json!({"lessons":"Skip the red herring."}),
    ));
    let retry = agent.run().await.unwrap();
    assert_ne!(recorded(&agent, retry.operations[0])["is_error"], true);
    let s = agent.session();
    assert_eq!(costs::saved(s).len(), 1);
    let second = s.state().context.stack().unwrap().top().unwrap().attempt_id;
    assert_ne!(first, second);
    assert_eq!(
        s.state().attempts.get(second).unwrap().retry_of,
        Some(first)
    );
    provider.push(
        Turn::new()
            .expect(Matcher::tool_result("first"))
            .expect(Matcher::contains_text("Skip the red herring."))
            .tool_call("done", "scope_finish", json!({"narrative":"passed"})),
    );
    agent.run().await.unwrap();
    provider.push(
        Turn::new()
            .expect(Matcher::tool_result("first"))
            .expect(Matcher::contains_text("passed"))
            .text("ok"),
    );
    agent.run().await.unwrap();
}

#[tokio::test]
async fn retry_of_a_closed_child_targets_its_handle_and_preserves_parent_work() {
    for (placement, parent_work, succeeds) in [
        ("result", false, true),
        ("result", true, false),
        ("head", true, true),
    ] {
        let (mut agent, p) = one_turn(Script::new().turn(Turn::new().tool_call(
            "parent",
            "scope_enter",
            json!({"goal":"parent work"}),
        )));
        agent.run().await.unwrap();
        p.push(Turn::new().tool_call("child", "scope_enter", json!({"goal":"child work"})));
        agent.run().await.unwrap();
        let state = agent.session().state();
        let child = state.context.stack().unwrap().top().unwrap().attempt_id;
        let handle = format!("a{}", state.context.revisions().count());
        p.push(Turn::new().tool_call(
            "close",
            "scope_finish",
            json!({"narrative":"old return value"}),
        ));
        agent.run().await.unwrap();
        if parent_work {
            p.push(Turn::new().tool_call("work", "lookup", json!({"text":"parent's progress"})));
            agent.run().await.unwrap();
        }
        p.push(Turn::new().tool_call(
            "replace",
            "scope_retry",
            json!({"attempt":handle,"placement":placement}),
        ));
        let run = agent.run().await.unwrap();
        let receipt = recorded(&agent, run.operations[0]);
        assert_eq!(
            receipt["is_error"] == true,
            !succeeds,
            "{placement} {parent_work}: {receipt}"
        );
        if succeeds {
            let state = agent.session().state();
            let successor = state.context.stack().unwrap().top().unwrap().attempt_id;
            assert_eq!(state.attempts.get(successor).unwrap().retry_of, Some(child));
            p.push(
                Turn::new()
                    .expect(Matcher::tool_result(if placement == "head" {
                        "replace"
                    } else {
                        "child"
                    }))
                    .text("ok"),
            );
            agent.run().await.unwrap();
        }
    }
}

#[tokio::test]
async fn rewind_and_fold_accept_only_issued_live_cut_handles() {
    for name in ["scope_rewind", "scope_fold"] {
        let (mut agent, p) = one_turn(Script::new().turn(Turn::new().tool_call(
            "work",
            "lookup",
            json!({"text":"abandoned search path"}),
        )));
        let config = verona_config::load::Loader::new()
            .flag("budgets.session.iterations=5")
            .load()
            .unwrap();
        agent.session_mut().apply_config(&config).unwrap();
        agent.run().await.unwrap();
        p.push(Turn::new().tool_call(
            "forged",
            name,
            json!({"cut":"c0.4","goal":"Fold the lookup"}),
        ));
        let run = agent.run().await.unwrap();
        assert_eq!(recorded(&agent, run.operations[0])["is_error"], true);
        p.push(Turn::new().tool_call("positions", name, json!({})));
        let run = agent.run().await.unwrap();
        let output = recorded(&agent, run.operations[0]);
        let offered = output["structured"]["scope_cut_offers"].as_array().unwrap();
        let cut = offered
            .iter()
            .find(|o| o["label"] == "Start of the current user request")
            .unwrap()["handle"]
            .as_str()
            .unwrap();
        let args = if name == "scope_rewind" {
            json!({"cut":cut,"lessons":"read the new logs"})
        } else {
            json!({"cut":cut,"goal":"Look up the finding","narrative":"read the new logs"})
        };
        p.push(Turn::new().tool_call("choose", name, args));
        let run = agent.run().await.unwrap();
        let outcome = recorded(&agent, run.operations[0]);
        assert_ne!(outcome["is_error"], true, "{outcome}");
        p.push(
            Turn::new()
                .expect(Matcher::contains_text("read the new logs"))
                .text("done"),
        );
        let run = agent.run().await.unwrap();
        assert!(matches!(
            run.stop,
            LoopStop::BudgetLimit(crate::budgets::BudgetStop {
                metric: crate::budgets::Metric::Iterations,
                spent: Some(5),
                limit: 5,
                ..
            })
        ));
        let requests = p.canonical_requests();
        let after = serde_json::to_string(&requests.last().unwrap().items).unwrap();
        assert!(!after.contains("abandoned search path"));
        assert!(!after.contains("positions"));
        assert_eq!(costs::saved(agent.session()).len(), 1);
        if name == "scope_fold" {
            assert!(
                agent
                    .session()
                    .state()
                    .attempts
                    .attempts()
                    .any(|a| a.covers.is_some())
            );
        }
    }
}

#[tokio::test]
async fn raise_chooses_a_hinted_ancestor_and_escalates_at_root() {
    let (mut agent, p) = one_turn(Script::new().turn(Turn::new().tool_call(
        "outer",
        "scope_enter",
        json!({"goal":"direct the investigation","signal_hints":["premise_invalid"]}),
    )));
    let s = &mut agent.session;
    s.commit(vec![EventDraft::new(
        s.next_id(),
        ActorRef::User,
        Payload::ControlChanged(ControlChange::ApprovalMode {
            decision: DecisionKind::SignalResolution,
            mode: ApprovalMode::AcceptAll,
        }),
    )])
    .unwrap();
    agent.run().await.unwrap();
    let receiver = agent
        .session()
        .state()
        .context
        .stack()
        .unwrap()
        .top()
        .unwrap()
        .attempt_id;
    p.push(Turn::new().tool_call("middle", "scope_enter", json!({"goal":"read the reports"})));
    agent.run().await.unwrap();
    p.push(Turn::new().tool_call("inner", "scope_enter", json!({"goal":"check the data"})));
    agent.run().await.unwrap();
    let own = format!("a{}", agent.session().state().context.revisions().count());
    p.push(Turn::new().tool_call(
        "self",
        "scope_raise",
        json!({"kind":"premise_invalid","finding":"test","requested_receiver":own}),
    ));
    let refused = agent.run().await.unwrap();
    assert_eq!(recorded(&agent, refused.operations[0])["is_error"], true);
    assert!(agent.session().state().signals.is_empty());
    p.push(Turn::new().tool_call(
        "bad",
        "scope_raise",
        json!({"kind":"premise_invalid","finding":"the input was stale"}),
    ));
    let run = agent.run().await.unwrap();
    let result = recorded(&agent, run.operations[0]);
    assert_ne!(result["is_error"], true, "{result}");
    let state = agent.session().state();
    assert_eq!(state.context.stack().unwrap().attempt_ids(), [receiver]);
    assert_eq!(state.signals.len(), 1);
    let signal = state.signals.iter().next().unwrap();
    assert_eq!(
        signal.resolution.as_ref().unwrap().policy_id,
        state.policies.as_ref().unwrap().signal_resolution
    );
    p.push(
        Turn::new()
            .expect(Matcher::tool_result("middle"))
            .expect(Matcher::contains_text("the input was stale"))
            .tool_call(
                "root",
                "scope_raise",
                json!({"kind":"needs_decision","finding":"Which dataset?"}),
            ),
    );
    agent.run().await.unwrap();
    assert_eq!(agent.session().state().signals.escalated().count(), 1);
    assert_eq!(costs::saved(agent.session()).len(), 1);
    assert_eq!(
        agent
            .session()
            .state()
            .context
            .stack()
            .unwrap()
            .attempt_ids(),
        [receiver]
    );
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
            ApprovalFlow::interactive(ApprovalConfig::default(), Arc::<Waiting>::clone(&waiting));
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

#[tokio::test]
async fn notes_and_exports_record_original_artifacts_before_a_sibling_finish() {
    let (mut agent, p) = one_turn(Script::new().turn(Turn::new().tool_call(
        "open",
        "scope_enter",
        json!({"goal":"Investigate"}),
    )));
    agent.run().await.unwrap();
    p.push(
        Turn::new()
            .tool_call("finish", "scope_finish", json!({"narrative":"found it"}))
            .tool_call(
                "note",
                "scope_note",
                json!({"text":"The issue starts at row 8.","metadata":{"kind":"limitation"}}),
            )
            .tool_call(
                "export",
                "scope_export",
                json!({"kind":"dataset","descriptor":{"path":"rows.csv","lifetime":"workspace"}}),
            ),
    );
    let run = agent.run().await.unwrap();
    for op in run.operations {
        let result = recorded(&agent, op);
        assert_ne!(result["is_error"], true, "{result}");
    }
    let s = agent.session();
    let EntryBody::ScopeResult { outcome_id, .. } =
        s.state().context.head().unwrap().head().unwrap().body
    else {
        panic!("expected a scope result")
    };
    let outcome = s.state().context.outcome(outcome_id).unwrap();
    assert_eq!(outcome.notes.len(), 1);
    assert_eq!(outcome.exports.len(), 1);
    assert_eq!(outcome.notes[0].session_id, s.id());
    assert_eq!(outcome.exports[0].kind, "dataset");
    let descriptor: Value =
        crate::controls::read_object(s, outcome.exports[0].descriptor_ref).unwrap();
    assert_eq!(descriptor["path"], "rows.csv");
    let reopened = Session::open(s.env().clone(), s.id()).unwrap();
    assert_eq!(reopened.state().context.outcome(outcome_id), Some(outcome));
}

#[tokio::test]
async fn cut_offers_include_labeled_live_checkpoints_and_a_corrected_call() {
    use verona_model::revision::ContextCheckpoint;
    let (mut agent, p) = one_turn(Script::new().turn(Turn::new().tool_call(
        "wrong",
        "scope_finish",
        json!({"unknown":true}),
    )));
    agent.run().await.unwrap();
    let s = agent.session();
    let root = s.state().context.head().unwrap().entries()[0].id();
    let cp = ContextCheckpoint {
        id: s.next_id(),
        epoch_id: s.epoch().unwrap().id,
        after: Some(root),
        label: Some("Saved request".into()),
        defined_by: s.state().session.created_by.unwrap(),
    };
    agent.scheduler.scope_checkpoints.push(cp);
    p.push(Turn::new().tool_call("enter", "scope_enter", json!({"goal":"test"})));
    agent.run().await.unwrap();
    p.push(Turn::new().tool_call("bad-note", "scope_note", json!({"mismatch":true})));
    agent.run().await.unwrap();
    p.push(Turn::new().tool_call("good-note", "scope_note", json!({"text":"corrected"})));
    agent.run().await.unwrap();
    p.push(Turn::new().tool_call("offers", "scope_rewind", json!({})));
    let run = agent.run().await.unwrap();
    let receipt = recorded(&agent, run.operations[0]);
    let labels = receipt["structured"]["scope_cut_offers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["label"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(labels.contains(&"Saved request"));
    assert!(
        labels.contains(&"Before a failed call that was corrected"),
        "{labels:?}"
    );
}

#[tokio::test]
async fn fold_trace_records_the_complete_selected_group_and_elision_counts() {
    let json_first = Box::pin(record_trace(false)).await;
    assert_eq!(Box::pin(record_trace(true)).await, json_first);
}

const FIRST_FACT: &str = "The \"old\" report\nwas stale.";
const SECOND_FACT: &str = "Check the staging host.";

#[tokio::test]
async fn trace_note_decoding_requires_its_own_attributed_model_operation() {
    use crate::api::ApiError;
    use verona_model::event::Attribution;
    use verona_types::MediaType;

    let (mut agent, _) = one_turn(Script::new().turn(Turn::new().tool_call(
        "note",
        "scope_note",
        json!({"text": FIRST_FACT}),
    )));
    agent.run().await.unwrap();
    let mut s = agent.into_session();
    let original = s.state().notes.values().next().unwrap().clone();
    let op = s.state().operations.for_note(original.id).unwrap();
    let invocation_id = op.origin_invocation_id;
    let attribution = Attribution {
        operation_id: Some(op.id),
        invocation_id,
        ..Attribution::default()
    };
    let request = op.request_ref;
    let attempt = Some(s.next_id());
    let other_request = s.put(&MediaType::TEXT_PLAIN, b"external request").unwrap();
    let bare_call = s
        .put_json(&verona_content::block::ToolCallBlock::new(
            "note",
            "scope_note",
            json!({"text": FIRST_FACT}),
        ))
        .unwrap();
    let anchored = unrelated_operation(&mut s, attempt, invocation_id, request);
    let unrelated = unrelated_operation(&mut s, None, invocation_id, other_request);
    let lookalike = unrelated_operation(&mut s, None, invocation_id, bare_call);
    let literal = serde_json::to_string(FIRST_FACT).unwrap();
    let model = ActorRef::Model { invocation_id };
    let other = ActorRef::Model {
        invocation_id: Some(s.next_id()),
    };
    for (actor, origin) in [
        (ActorRef::Harness, attribution.clone()),
        (other, attribution.clone()),
        (model.clone(), Attribution::default()),
        (model.clone(), anchored),
        (model.clone(), unrelated),
        (model.clone(), lookalike),
    ] {
        let mut copy = original.clone();
        copy.id = s.next_id();
        copy.defined_by = s.event_ref(s.next_id());
        s.commit(vec![
            EventDraft::new(
                copy.defined_by.event_id,
                actor,
                Payload::NoteRecorded(copy.clone()),
            )
            .attributed(origin),
        ])
        .unwrap();
        assert_eq!(
            records::note_text(s.store(), s.state(), &copy).unwrap(),
            literal
        );
    }
    let mut corrupt = original;
    corrupt.id = s.next_id();
    corrupt.defined_by = s.event_ref(s.next_id());
    corrupt.text_ref = s.put(&MediaType::TEXT_PLAIN, b"invalid JSON").unwrap();
    s.commit(vec![
        EventDraft::new(
            corrupt.defined_by.event_id,
            model,
            Payload::NoteRecorded(corrupt.clone()),
        )
        .attributed(attribution),
    ])
    .unwrap();
    let reopened = Session::open(s.env().clone(), s.id()).unwrap();
    assert!(matches!(
        records::note_text(reopened.store(), reopened.state(), &corrupt),
        Err(ApiError::Json(_))
    ));
}

fn unrelated_operation(
    s: &mut Session,
    attempt: Option<verona_model::id::AttemptId>,
    invocation_id: Option<verona_model::id::InvocationId>,
    request: verona_model::id::ObjectRef,
) -> verona_model::event::Attribution {
    use verona_model::operation::{OperationRecord, OperationSettled};
    let operation_id = s.next_id();
    let record = OperationRecord::requested(operation_id, s.id(), attempt, invocation_id, request);
    let done = OperationSettled {
        operation_id,
        result_ref: Some(s.put_json(&json!({})).unwrap()),
    };
    s.commit(vec![
        EventDraft::new(
            s.next_id(),
            ActorRef::Harness,
            Payload::OperationRequested(record),
        ),
        EventDraft::new(
            s.next_id(),
            ActorRef::Harness,
            Payload::OperationCompleted(done),
        ),
    ])
    .unwrap();
    verona_model::event::Attribution {
        operation_id: Some(operation_id),
        invocation_id,
        attempt_id: attempt,
        ..Default::default()
    }
}

async fn record_trace(text_first: bool) -> verona_model::id::ObjectRef {
    use verona_types::MediaType;
    let (mut agent, p) = one_turn(Script::new().turn(Turn::new().tool_call(
        "mistake",
        "scope_note",
        json!({"missing":true}),
    )));
    agent.run().await.unwrap();
    p.push(Turn::new().tool_call("scope", "scope_enter", json!({"goal":"Check the report"})));
    agent.run().await.unwrap();
    p.push(Turn::new().tool_call(
        "finished",
        "scope_finish",
        json!({"narrative":"Earlier outcome retained"}),
    ));
    agent.run().await.unwrap();
    p.push(Turn::new().tool_call("lookup", "lookup", json!({"text":"keep this result"})));
    agent.run().await.unwrap();
    let bytes = serde_json::to_vec(FIRST_FACT).unwrap();
    if text_first {
        agent.session().put(&MediaType::TEXT_PLAIN, &bytes).unwrap();
    }
    p.push(
        Turn::new()
            .tool_call("note", "scope_note", json!({"text":FIRST_FACT}))
            .tool_call("second", "scope_note", json!({"text":SECOND_FACT})),
    );
    agent.run().await.unwrap();
    let s = agent.session();
    let put = s.store().put(&MediaType::TEXT_PLAIN, &bytes).unwrap();
    assert!(!put.created);
    assert_eq!(
        put.meta.media_type,
        if text_first {
            MediaType::TEXT_PLAIN
        } else {
            MediaType::JSON
        }
    );
    let notes: Vec<_> = s
        .env()
        .journal
        .read_events(&s.id(), Seq::ZERO)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind.as_str() == "note.recorded")
        .map(|e| e.data["id"].clone())
        .collect();
    assert_eq!(notes.len(), 2);
    p.push(Turn::new().tool_call("options", "scope_fold", json!({})));
    let run = agent.run().await.unwrap();
    let receipt = recorded(&agent, run.operations[0]);
    let cut = receipt["structured"]["scope_cut_offers"][0]["handle"].clone();
    p.push(Turn::new().tool_call(
        "bad",
        "scope_fold",
        json!({"cut":cut,"goal":"Find the report","rung":"trace","trace_calls":["missing_call"]}),
    ));
    let bad = agent.run().await.unwrap();
    assert_eq!(recorded(&agent, bad.operations[0])["is_error"], true);
    p.push(Turn::new().tool_call("choose","scope_fold",json!({"cut":cut,"goal":"Find the report","rung":"trace","trace_calls":["lookup","scope"],"stated_notes":[notes[1], notes[0]]})));
    let run = agent.run().await.unwrap();
    let result = recorded(&agent, run.operations[0]);
    assert_ne!(result["is_error"], true, "{result}");
    let reference = check_folded_trace(agent.session());
    let s = agent.session();
    let reopened = Session::open(s.env().clone(), s.id()).unwrap();
    assert_eq!(check_folded_trace(&reopened), reference);
    p.push(Turn::new().text("Done."));
    agent.run().await.unwrap();
    let requests = p.canonical_requests();
    let sent = &requests.last().unwrap().items;
    let calls: Vec<_> = sent
        .iter()
        .flat_map(|item| item.item.tool_calls())
        .map(|call| call.id.as_str())
        .collect();
    assert!(calls.contains(&"lookup") && calls.contains(&"scope"));
    assert_eq!(
        sent.iter()
            .flat_map(|item| item.item.tool_results())
            .filter(|result| result.call_id.as_str() == "scope")
            .count(),
        1
    );
    for fact in [FIRST_FACT, SECOND_FACT] {
        assert_eq!(
            sent.iter()
                .filter(|item| item.item == Item::text(Role::User, fact))
                .count(),
            1
        );
    }
    reference
}

fn check_folded_trace(s: &Session) -> verona_model::id::ObjectRef {
    use crate::prepare::{Materialize, ResultLowering, ScopeResultRef};
    use verona_content::block::ContentBlock;
    use verona_model::refs::SourceRef;
    let entry = s.state().context.head().unwrap().head().unwrap();
    let EntryBody::ScopeResult {
        represented_attempt_id,
        outcome_id,
        projection_id,
    } = entry.body
    else {
        panic!("expected fold result")
    };
    let trace = s
        .state()
        .context
        .outcome(outcome_id)
        .unwrap()
        .projection(&verona_model::outcome::Rung::TRACE)
        .unwrap();
    assert_eq!(trace.id, projection_id);
    assert_eq!(trace.selected_entries.len(), 4);
    assert_eq!(trace.stated_facts.len(), 2);
    assert_eq!(trace.elided.failed_operations, 2);
    let fallback: Item = crate::controls::read_object(s, trace.content_ref.unwrap()).unwrap();
    let [ContentBlock::Text(text)] = fallback.content.as_slice() else {
        panic!("expected a text fallback")
    };
    assert!(text.text.contains("keep this result"));
    assert!(text.text.contains("Earlier outcome retained"));
    assert!(text.text.ends_with(&format!("\nStated fact: {FIRST_FACT}\nStated fact: {SECOND_FACT}\nTrace omitted {} entries and 2 failed operations.", trace.elided.entries)));
    let mat = materialize::StoreMaterializer::new(s.store()).with_state(s.state());
    let ResultLowering::Trace {
        native,
        cached: Some(cached),
    } = mat
        .scope_result(
            entry,
            ScopeResultRef {
                represented_attempt_id,
                outcome_id,
                projection_id,
            },
        )
        .unwrap()
    else {
        panic!("expected both trace forms")
    };
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].request.item, fallback);
    let mut sources = Vec::new();
    for (reference, fact) in trace.stated_facts.iter().zip([FIRST_FACT, SECOND_FACT]) {
        let note = &s.state().notes[&reference.note_id];
        let mut expected = vec![
            SourceRef::Event {
                event: note.defined_by,
            },
            SourceRef::Object {
                object: note.text_ref,
            },
        ];
        expected.extend(note.source_refs.clone());
        let matching = native
            .iter()
            .filter(|item| item.request.item == Item::text(Role::User, fact))
            .collect::<Vec<_>>();
        assert_eq!(matching.len(), 1);
        assert_eq!(matching[0].sources, expected);
        sources.extend(expected);
        assert_eq!(text.text.matches(fact).count(), 1);
    }
    assert!(cached[0].sources.ends_with(&sources));
    trace.content_ref.unwrap()
}

#[tokio::test]
async fn a_nullable_scope_contract_requires_a_present_structured_value() {
    let script = Script::new()
        .turn(Turn::new().tool_call(
            "open",
            "scope_enter",
            json!({"goal":"Return null", "outcome_contract":{"type":"null"}}),
        ))
        .turn(Turn::new().tool_call("missing", "scope_finish", json!({"narrative":"missing"})))
        .turn(
            Turn::new()
                .expect(Matcher::contains_text("requires a structured outcome"))
                .tool_call("valid", "scope_finish", json!({"structured":null})),
        )
        .turn(Turn::new().text("done"));
    let (mut agent, provider) = engine(script, ApprovalMode::AcceptAll);
    assert_eq!(agent.run().await.unwrap().stop, LoopStop::EndTurn);
    let state = agent.session().state();
    assert!(state.context.stack().unwrap().is_empty());
    let outcome = state
        .context
        .head()
        .unwrap()
        .iter_rev()
        .find_map(|entry| match entry.body {
            EntryBody::ScopeResult { outcome_id, .. } => state.context.outcome(outcome_id),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        outcome.contract_check.as_ref().unwrap().result,
        ContractResult::Met
    );
    assert_eq!(
        crate::controls::read_object::<Value>(agent.session(), outcome.structured_ref.unwrap())
            .unwrap(),
        Value::Null
    );
    provider.assert_finished();
}

#[tokio::test]
async fn budget_counts_nested_attempts_and_preserves_spend_across_scope_retry() {
    let (mut agent, p) = one_turn(Script::new().turn(Turn::new().tool_call(
        "parent",
        "scope_enter",
        json!({"goal": "parent work"}),
    )));
    agent.run().await.unwrap();
    let state = agent.session.state();
    let attempt = state.context.stack().unwrap().top().unwrap().attempt_id;
    let scope = state.attempts.get(attempt).unwrap().scope_id;
    let config = verona_config::load::Loader::new()
        .flag("budgets.session.iterations=15")
        .flag("budgets.scope.iterations=12")
        .flag(format!("budgets.scopes.{scope}.iterations=4"))
        .load()
        .unwrap();
    agent.session_mut().apply_config(&config).unwrap();
    p.push(Turn::new().tool_call("child", "scope_enter", json!({"goal":"child work"})));
    agent.run().await.unwrap();
    p.push(Turn::new().tool_call("retry", "scope_retry", json!({"lessons":"new attempt"})));
    agent.run().await.unwrap();
    p.push(Turn::new().tool_call("finish", "scope_finish", json!({"narrative":"done"})));
    agent.run().await.unwrap();
    p.push(Turn::new().tool_call("again", "scope_enter", json!({"goal":"must not start"})));
    let run = agent.run().await.unwrap();
    assert_eq!(
        run.stop,
        LoopStop::BudgetLimit(crate::budgets::BudgetStop {
            ancestor: None,
            scope: Some(scope),
            metric: crate::budgets::Metric::Iterations,
            spent: Some(4),
            limit: 4
        })
    );
    assert_eq!(
        agent.session.state().controls.budgets["session/iterations"].spent,
        5
    );
    let state = agent.session.state();
    assert_eq!(
        state.context.stack().unwrap().top().unwrap().attempt_id,
        attempt
    );
    assert_eq!(recorded(&agent, run.operations[0])["is_error"], true);
}

#[tokio::test]
async fn reopening_a_plan_does_not_recover_a_previously_redacted_label() {
    let secret = "synthetic-plan-credential";
    let (mut agent, _) = one_turn(Script::new().turn(Turn::new().tool_call(
        "save",
        "update_plan",
        json!({"items":[{"text":format!("review {secret}"),"status":"pending"}]}),
    )));
    agent.scheduler.secrets.add_credential(&Secret::new(secret));
    agent.run().await.unwrap();
    let mut reopened = Session::open(agent.session().env().clone(), agent.session().id()).unwrap();
    assert_eq!(reopened.plan().unwrap().items[0].text, "review [REDACTED]");
}

#[tokio::test]
async fn the_completed_session_plan_survives_a_rewind_and_reopening_its_journal() {
    let json_first = Box::pin(plan_round_trip(&[])).await;
    assert_eq!(Box::pin(plan_round_trip(&json_first)).await, json_first);
}

async fn plan_round_trip(seed: &[Vec<u8>]) -> [Vec<u8>; 3] {
    use verona_tools_session::plan::Status;
    use verona_types::MediaType;
    let items = |status| json!({"items":[{"text":"independent plan item","status":status}]});
    let (mut agent, provider) = one_turn(Script::new().turn(Turn::new().tool_call(
        "create",
        "update_plan",
        items("pending"),
    )));
    for bytes in seed {
        agent.session().put(&MediaType::TEXT_PLAIN, bytes).unwrap();
    }
    let capture = |session: &Session, id| {
        let op = session.state().operations.get(id).unwrap();
        let bytes = session
            .store()
            .get(op.result_ref.unwrap().as_digest())
            .unwrap()
            .bytes;
        let put = session.store().put(&MediaType::TEXT_PLAIN, &bytes).unwrap();
        assert!(!put.created);
        assert_eq!(
            put.meta.media_type,
            if seed.is_empty() {
                MediaType::JSON
            } else {
                MediaType::TEXT_PLAIN
            }
        );
        bytes
    };
    agent
        .session_mut()
        .apply_config(
            &verona_config::load::Loader::new()
                .flag("budgets.session.iterations=12")
                .load()
                .unwrap(),
        )
        .unwrap();
    let first = agent.run().await.unwrap();
    let created = capture(agent.session(), first.operations[0]);
    assert_eq!(
        agent.session_mut().plan().unwrap().items[0].status,
        Status::Pending
    );
    let result = recorded(&agent, first.operations[0]);
    assert_eq!(result["structured"], items("pending"));
    assert!(
        result["rendering"]["text"]
            .as_str()
            .unwrap()
            .contains("[ ] independent plan item")
    );

    provider.push(
        Turn::new()
            .tool_call("complete", "update_plan", items("completed"))
            .tool_call("read-back", "update_plan", json!({})),
    );
    let second = agent.run().await.unwrap();
    assert_eq!(second.operations.len(), 2);
    let completed = capture(agent.session(), second.operations[0]);
    assert_eq!(
        recorded(&agent, second.operations[1])["structured"],
        items("completed")
    );

    provider.push(Turn::new().tool_call("invalid", "update_plan", items("typo")));
    let failed = agent.run().await.unwrap();
    assert_eq!(recorded(&agent, failed.operations[0])["is_error"], true);
    assert_eq!(
        agent.session_mut().plan().unwrap().items[0].status,
        Status::Completed
    );

    rewind_and_read_plan(&mut agent, &provider, items("completed")).await;
    let mut reopened = Session::open(agent.session().env().clone(), agent.session().id()).unwrap();
    assert_eq!(reopened.plan().unwrap().items[0].status, Status::Completed);
    provider.push(Turn::new().tool_call("clear", "update_plan", json!({"items":[]})));
    let clear = agent.run().await.unwrap();
    let cleared = capture(agent.session(), clear.operations[0]);
    reopened.catch_up().unwrap();
    assert_eq!(reopened.plan().unwrap().items, []);
    assert_eq!(
        agent.session_mut().plan().unwrap(),
        reopened.plan().unwrap()
    );
    agent.scheduler.rules.push(
        Layer::Session,
        Rule::deny(ToolSelector::name("update_plan")),
    );
    provider.push(Turn::new().tool_call("denied", "update_plan", items("pending")));
    let denied = agent.run().await.unwrap();
    assert!(
        recorded(&agent, denied.operations[0])
            .get("denial")
            .is_some()
    );
    let mut cold = Session::open(reopened.env().clone(), reopened.id()).unwrap();
    assert_eq!(cold.plan().unwrap().items, []);
    [created, completed, cleared]
}

async fn rewind_and_read_plan(agent: &mut AgentLoop, provider: &ScriptedProvider, expected: Value) {
    provider.push(Turn::new().tool_call("offers", "scope_rewind", json!({})));
    let offers = agent.run().await.unwrap();
    let result = recorded(agent, offers.operations[0]);
    let cut = result["structured"]["scope_cut_offers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["label"] == "Start of the current user request")
        .unwrap()["handle"]
        .clone();
    provider.push(Turn::new().tool_call(
        "rewind",
        "scope_rewind",
        json!({"cut":cut,"lessons":"Continue from the task list."}),
    ));
    let rewound = agent.run().await.unwrap();
    assert_ne!(recorded(agent, rewound.operations[0])["is_error"], true);
    provider.push(Turn::new().tool_call("show", "update_plan", json!({})));
    let read = agent.run().await.unwrap();
    let requests = provider.canonical_requests();
    assert!(
        !serde_json::to_string(&requests.last().unwrap().items)
            .unwrap()
            .contains("independent plan item")
    );
    let shown = recorded(agent, read.operations[0]);
    assert_eq!(shown["structured"], expected);
    assert!(
        shown["rendering"]["text"]
            .as_str()
            .unwrap()
            .contains("[x] independent plan item")
    );
}

// Exercise #243 with the invocation provenance produced by the real note tool.
#[tokio::test]
async fn a_learned_rule_only_returns_to_the_prompt_on_a_confirmed_load() {
    use verona_model::{
        learned::Candidate,
        refs::{EntryRef, NoteRef},
    };
    const FACT: &str = "The build fixture requires target P-482.";
    let (mut agent, provider) = one_turn(
        Script::new()
            .turn(Turn::new().tool_call("open", "scope_enter", json!({"goal":"Build a target"})))
            .turn(Turn::new().tool_call("note", "scope_note", json!({"text":FACT})))
            .turn(Turn::new().tool_call("close", "scope_finish", json!({"narrative":"Done."})))
            .turn(Turn::new().text("Waiting."))
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text(FACT))
                    .text("Confirmed."),
            ),
    );
    agent.run().await.unwrap();
    agent.run().await.unwrap();
    let s = agent.session();
    let attempt_id = s.state().context.stack().unwrap().top().unwrap().attempt_id;
    let note = s.state().notes.values().next().unwrap();
    let fact = NoteRef {
        session_id: s.id(),
        note_id: note.id,
    };
    let text: String = crate::controls::read_object(s, note.text_ref).unwrap();
    let author = s.state().context.head().unwrap().iter_rev().find(|e| {
        matches!(&e.body, EntryBody::Content { source_refs, .. } if source_refs == &note.source_refs)
    }).unwrap();
    let evidence = vec![EntryRef {
        session_id: s.id(),
        entry_id: author.id(),
    }];
    agent.run().await.unwrap();
    let s = agent.session_mut();
    let trigger_ref = s.put_json(&json!({"path":"Makefile"})).unwrap();
    let event = s.next_id();
    let candidate = s.event_ref(event);
    s.commit(vec![EventDraft::new(
        event,
        ActorRef::Harness,
        Payload::RuleCandidateRecorded(Candidate {
            fact,
            attempt_id,
            evidence,
            trigger_ref,
        }),
    )])
    .unwrap();
    agent.run().await.unwrap();
    confirm_and_load(agent.session_mut(), candidate, trigger_ref, &text);
    agent.run().await.unwrap();
    let requests = provider.canonical_requests();
    assert_eq!(requests.len(), 5);
    assert!(
        !serde_json::to_string(&requests[3].items)
            .unwrap()
            .contains(FACT)
    );
    assert!(
        serde_json::to_string(&requests[4].items)
            .unwrap()
            .contains(FACT)
    );
    assert_eq!(requests[3].preamble, requests[4].preamble);
    let s = agent.session();
    assert_eq!(
        Session::open(s.env().clone(), s.id()).unwrap().state(),
        s.state()
    );
}

fn confirm_and_load(
    s: &mut Session,
    candidate: verona_model::refs::EventRef,
    trigger_ref: verona_model::id::ObjectRef,
    text: &str,
) {
    use verona_model::learned::{self, Confirmation, Load, Promotion};

    s.commit(vec![
        EventDraft::new(
            s.next_id(),
            ActorRef::User,
            Payload::RulePromoted(Promotion {
                candidate,
                confirmation: Confirmation::User,
            }),
        )
        .caused_by(candidate),
    ])
    .unwrap();
    let reopened = Session::open(s.env().clone(), s.id()).unwrap();
    let event = s.next_id();
    let (manual, transition) = learned::load(
        reopened.state(),
        &Load {
            candidate,
            trigger_ref,
            text,
            entry_id: s.next_id(),
            revision_id: s.next_id(),
            defined_by: s.event_ref(event),
        },
    )
    .unwrap()
    .unwrap();
    crate::capabilities::store_manual(s.store(), &manual).unwrap();
    s.commit(vec![
        EventDraft::new(
            event,
            ActorRef::Harness,
            Payload::ContextTransitionCommitted(Box::new(transition)),
        )
        .caused_by(candidate),
    ])
    .unwrap();
}

mod headlines;
