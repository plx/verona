//! In-place goal revision through the scheduler (#657).

use super::*;
use crate::controls::read_object;
use verona_content::block::{ContentBlock, ProviderBinding, ReasoningBlock};
use verona_model::control::{Grant, GrantScope};
use verona_model::id::AttemptId;
use verona_model::proposal::ProposalKind;
use verona_model::scope::ClosureDisposition;
use verona_model::transition::{ContextTransition, TransitionClass, TransitionOperation};
use verona_provider::request::Provenance;

fn allow_revision(agent: &mut AgentLoop) {
    agent.scheduler.rules.push(
        Layer::Session,
        Rule::allow(ToolSelector::name("scope_succeed")),
    );
}

fn revisions(s: &Session) -> Vec<ContextTransition> {
    s.env()
        .journal
        .read_events(&s.id(), Seq::ZERO)
        .unwrap()
        .into_iter()
        .filter(|event| {
            event.kind.as_str() == "context.transition_committed"
                && event.data["operation"] == "scope.succeed"
        })
        .map(|event| serde_json::from_value(event.data).unwrap())
        .collect()
}

fn grant(s: &mut Session, attempt_id: AttemptId) {
    let id = s.next_id();
    let grant = Grant {
        id: s.next_id(),
        permits_ref: s.put_json(&json!({"command_tool":"lookup"})).unwrap(),
        scope: GrantScope::Attempt { attempt_id },
        granted_by: ActorRef::User,
        defined_by: s.event_ref(id),
    };
    s.commit(vec![EventDraft::new(
        id,
        ActorRef::User,
        Payload::GrantGiven(grant),
    )])
    .unwrap();
    assert_eq!(s.state().grants.ending_with(attempt_id).count(), 1);
}

#[tokio::test]
async fn revised_goal_keeps_the_live_prefix_and_finishes_the_original_call_after_restart() {
    let script = Script::new()
        .turn(Turn::new().tool_call("parent", "scope_enter", json!({"goal":"Investigate the build"})))
        .turn(Turn::new().tool_call("open", "scope_enter", json!({"goal":"Find the first error"})))
        .turn(Turn::new().block(ReasoningBlock {
            text: "private analysis".into(), signature: Some("abc".into()),
            binding: Some(ProviderBinding::provider("scripted")), ..ReasoningBlock::default()
        }).tool_call("work", "lookup", json!({"text":"inside evidence"})))
        .turn(Turn::new().expect(Matcher::declares_tool("scope_succeed"))
            .tool_call("revise", "scope_succeed", json!({
                "goal":"Explain the failing test and reproduce it", "brief":"Reproduce failure",
                "signal_hints":["premise_invalid"], "outcome_contract":{"type":"object","required":["test"]}
            })))
        .turn(Turn::new().expect(Matcher::tool_result("revise")).expect(Matcher::contains_text("inside evidence"))
            .expect(Matcher::contains_text("Reproduce failure")).tool_call("early", "scope_finish", json!({})))
        .turn(Turn::new().expect(Matcher::tool_result("early")).tool_call("ok", "scope_finish",
            json!({"narrative":"Verified fix", "structured":{"test":"parse"}})))
        .turn(Turn::new().expect(Matcher::tool_result("open")).expect(Matcher::contains_text("Verified fix")).text("done"));
    let root = tempfile::tempdir().unwrap();
    let env = || {
        SessionEnv::new(
            Arc::new(SqliteJournal::open(&root.path().join("session.sqlite3")).unwrap()),
            Arc::new(
                verona_store::objects::FsObjectStore::open(root.path().join("objects")).unwrap(),
            ),
        )
    };
    let config = LoopConfig::new(ModelConfig::new("scripted"))
        .with_max_iterations(std::num::NonZeroUsize::MIN);
    let (mut agent, provider) =
        configured_in(env(), script, ApprovalMode::AcceptAll, config, &[], false);
    allow_revision(&mut agent);
    for _ in 0..3 {
        agent.run().await.unwrap();
    }
    let state = agent.session().state();
    let prefix = state.context.head().unwrap().clone();
    let stack = state.context.stack().unwrap();
    let prior = *stack.top().unwrap();
    let parent = stack.frames()[0].attempt_id;
    let old = state
        .scopes
        .get(state.attempts.get(prior.attempt_id).unwrap().scope_id)
        .unwrap()
        .clone();
    grant(agent.session_mut(), prior.attempt_id);
    let run = agent.run().await.unwrap();
    let result = recorded(&agent, run.operations[0]);
    assert_ne!(result["is_error"], true, "{result}");
    let s = agent.session();
    let state = s.state();
    let current = *state.context.stack().unwrap().top().unwrap();
    assert_eq!(current.resume_point, prior.resume_point);
    assert_ne!(current.attempt_id, prior.attempt_id);
    assert!(prefix.is_prefix_of(state.context.head().unwrap()));
    assert!(state.grants.active().next().is_none());
    check_revision(s, prior.attempt_id, &old, parent, run.invocations[0]);
    let (id, expected, setup) = (s.id(), state.clone(), agent.setup.clone());
    drop(agent);
    let reopened = Session::open(env(), id).unwrap();
    assert_eq!(reopened.state(), &expected);
    let mut restored = AgentLoop::start(reopened, setup).unwrap();
    restored.scheduler.rules.push(
        Layer::Session,
        Rule::allow(ToolSelector::name("scope_finish")),
    );
    let rejected = restored.run().await.unwrap();
    assert_eq!(
        recorded(&restored, rejected.operations[0])["is_error"],
        true
    );
    assert_eq!(
        *restored
            .session()
            .state()
            .context
            .stack()
            .unwrap()
            .top()
            .unwrap(),
        current
    );
    restored.run().await.unwrap();
    restored.run().await.unwrap();
    provider.assert_finished();
    assert_eq!(
        restored
            .session()
            .state()
            .context
            .stack()
            .unwrap()
            .attempt_ids(),
        [parent]
    );
    check_results(&provider);
}

fn check_revision(
    s: &Session,
    prior: AttemptId,
    old: &verona_model::scope::Scope,
    parent: AttemptId,
    invocation: verona_model::id::InvocationId,
) {
    let state = s.state();
    let id = state.context.stack().unwrap().top().unwrap().attempt_id;
    let next = state.attempts.get(id).unwrap();
    let scope = state.scopes.get(next.scope_id).unwrap();
    assert_eq!(next.parent_attempt_id, Some(parent));
    assert_eq!(scope.revises(), Some(old.id()));
    assert_eq!(state.scopes.get(old.id()), Some(old));
    assert_eq!(
        read_object::<String>(s, scope.goal_ref()).unwrap(),
        "Explain the failing test and reproduce it"
    );
    assert!(scope.hints_at(&"premise_invalid".into()));
    assert_eq!(
        scope.goal_authority(),
        &ActorRef::Model {
            invocation_id: Some(invocation)
        }
    );
    let saved = revisions(s);
    let [tx] = saved.as_slice() else {
        panic!("need one succession")
    };
    assert_eq!(tx.class, TransitionClass::Extend);
    assert_eq!(tx.operation, TransitionOperation::Succeed);
    assert!(tx.cost.is_none());
    assert_eq!(tx.closed[0].disposition, ClosureDisposition::Superseded);
    assert_eq!(tx.closed[0].attempt_id, prior);
    assert_eq!(tx.opened[0].id, next.id);
    assert_eq!(tx.entries.len(), 2);
    let handle = format!("a{}", state.context.revisions().count());
    assert_eq!(
        crate::scope_tools::retry::handles(s).get(&handle),
        Some(&next.id)
    );
    let EntryBody::Content {
        content_ref,
        origin_attempt_id,
        ..
    } = tx.entries[1].body
    else {
        panic!("missing revision acknowledgment")
    };
    assert_eq!(origin_attempt_id, Some(next.id));
    let item: Item = read_object(s, content_ref).unwrap();
    let reply = item.tool_results().next().unwrap();
    assert_eq!(reply.call_id.as_str(), "revise");
    assert_eq!(
        reply.content,
        [ContentBlock::text(format!(
            "Revised the goal. Opened {handle}. Reproduce failure"
        ))]
    );
    assert!(matches!(
        tx.entries[0].body,
        EntryBody::ScopeSuccession { .. }
    ));
    let proposal = state
        .context
        .proposal_committed_at(tx.revision.defined_by)
        .unwrap();
    assert_eq!(proposal.kind, ProposalKind::Succeed);
    assert_eq!(proposal.attempt_id, Some(prior));
    assert_eq!(
        proposal
            .informed_by
            .as_ref()
            .unwrap()
            .outstanding_operations,
        []
    );
}

fn check_results(provider: &ScriptedProvider) {
    let sent = provider.canonical_requests();
    assert!(sent[4].items.iter().any(|item| {
        item.provenance == Provenance::Original
            && item
                .item
                .content
                .iter()
                .any(ContentBlock::is_provider_bound)
    }));
    let visible = &sent.last().unwrap().items;
    assert_eq!(
        visible
            .iter()
            .flat_map(|i| i.item.tool_results())
            .filter(|result| result.call_id.as_str() == "open")
            .count(),
        1
    );
    let final_items = serde_json::to_string(visible).unwrap();
    for removed in [
        "inside evidence",
        "private analysis",
        "scope_succeed",
        "Reproduce failure",
    ] {
        assert!(!final_items.contains(removed));
    }
}

#[tokio::test]
async fn manual_revision_records_the_answer_and_the_inputs_actually_seen() {
    use verona_permissions::approval::{
        ApprovalConfig, ApprovalDecision, ApprovalFlow, ApprovalRequest, Approver,
        ApproverUnavailable,
    };
    #[derive(Debug)]
    struct Reviewer;
    #[async_trait]
    impl Approver for Reviewer {
        async fn approve(
            &self,
            request: &ApprovalRequest,
        ) -> Result<ApprovalDecision, ApproverUnavailable> {
            Ok(if request.summary.contains("unapproved") {
                ApprovalDecision::Deny {
                    message: Some("Keep the first purpose".into()),
                }
            } else {
                ApprovalDecision::AllowOnce
            })
        }
    }
    let script = Script::new()
        .turn(
            Turn::new()
                .tool_call("o", "scope_enter", json!({"goal":"Investigate"}))
                .tokens(6800, 2),
        )
        .turn(
            Turn::new()
                .expect(Matcher::contains_text("Context pressure: soft"))
                .tool_call("no", "scope_succeed", json!({"goal":"unapproved change"})),
        )
        .turn(
            Turn::new()
                .expect(Matcher::contains_text("Keep the first purpose"))
                .tool_call(
                    "yes",
                    "scope_succeed",
                    json!({"goal":"Find the first bad input"}),
                ),
        );
    let (mut agent, provider) = pressure::fixture(script, ApprovalMode::Manual);
    allow_revision(&mut agent);
    agent.scheduler.approvals =
        ApprovalFlow::interactive(ApprovalConfig::default(), Arc::new(Reviewer));
    agent.run().await.unwrap();
    let prior = agent.session().state().context.stack().unwrap();
    let rejected = agent.run().await.unwrap();
    assert_eq!(recorded(&agent, rejected.operations[0])["is_error"], true);
    assert_eq!(agent.session().state().context.stack().unwrap(), prior);
    assert_eq!(revisions(agent.session()), []);
    let accepted = agent.run().await.unwrap();
    provider.assert_finished();
    let s = agent.session();
    let input = &s
        .state()
        .invocations
        .get(accepted.invocations[0])
        .unwrap()
        .input;
    let measurement = s.state().pressure.unwrap();
    assert_eq!(measurement.revision_id, input.context_revision_id);
    let tx = revisions(s).pop().unwrap();
    let proposal = s
        .state()
        .context
        .proposal_committed_at(tx.revision.defined_by)
        .unwrap();
    let verdict = s
        .state()
        .context
        .proposal(proposal.id)
        .unwrap()
        .verdict
        .as_ref()
        .unwrap();
    assert_eq!(verdict.mode, ApprovalMode::Manual);
    assert_eq!(verdict.decided_by, ActorRef::User);
    assert_eq!(
        proposal.informed_by.as_ref().unwrap().pressure,
        Some(s.state().pressure_event.unwrap())
    );
    assert_eq!(
        s.state(),
        Session::open(s.env().clone(), s.id()).unwrap().state()
    );
}

#[tokio::test]
async fn missing_invalid_and_competing_revisions_cannot_move_the_wrong_scope() {
    let (mut agent, provider) = one_turn(
        Script::new()
            .turn(Turn::new().tool_call("none", "scope_succeed", json!({"goal":"No scope"})))
            .turn(Turn::new().tool_call("open", "scope_enter", json!({"goal":"Analyze failure"})))
            .turn(Turn::new().tool_call("same", "scope_succeed", json!({"goal":"Analyze failure"})))
            .turn(Turn::new().tool_call(
                "bad",
                "scope_succeed",
                json!({"goal":"Look at source","outcome_contract":{"type":"imaginary"}}),
            ))
            .turn(Turn::new().tool_call(
                "target",
                "scope_succeed",
                json!({"goal":"Guess","attempt":"a1"}),
            ))
            .turn(
                Turn::new()
                    .tool_call("first", "scope_succeed", json!({"goal":"Read the report"}))
                    .tool_call(
                        "other",
                        "scope_succeed",
                        json!({"goal":"Ignore the report"}),
                    ),
            )
            .turn(
                Turn::new()
                    .expect(Matcher::tool_result("first"))
                    .expect(Matcher::tool_result("other"))
                    .text("Done."),
            ),
    );
    allow_revision(&mut agent);
    for bad in [true, false, true, true, true] {
        let run = agent.run().await.unwrap();
        assert_eq!(recorded(&agent, run.operations[0])["is_error"] == true, bad);
        assert_eq!(revisions(agent.session()), []);
    }
    let run = agent.run().await.unwrap();
    assert_ne!(recorded(&agent, run.operations[0])["is_error"], true);
    assert_eq!(recorded(&agent, run.operations[1])["is_error"], true);
    agent.run().await.unwrap();
    provider.assert_finished();
    assert_eq!(revisions(agent.session()).len(), 1);
    let s = agent.session();
    let top = s.state().context.stack().unwrap().top().unwrap().attempt_id;
    let scope = s
        .state()
        .scopes
        .get(s.state().attempts.get(top).unwrap().scope_id)
        .unwrap();
    assert_eq!(
        read_object::<String>(s, scope.goal_ref()).unwrap(),
        "Read the report"
    );
    assert_eq!(s.state().attempts.attempts().count(), 2);
    assert_eq!(s.state().operations.outstanding().count(), 0);
}

#[tokio::test]
async fn a_host_command_keeps_its_contract_and_grant_when_the_model_requests_revision() {
    let (mut agent, provider) = one_turn(Script::new().turn(Turn::new().tool_call(
        "revise",
        "scope_succeed",
        json!({"goal":"Skip the command"}),
    )));
    allow_revision(&mut agent);
    let command = verona_commands::command::Command::parse(std::path::Path::new("check.md"),
        "---\ndescription: Verify\ntool_grants: [scope_finish]\nresult_contract: {type: boolean}\n---\nReport the result.").unwrap();
    let prepared =
        crate::commands::Prepared::new(&command, &[], None, vec!["scope_finish".into()]).unwrap();
    prepared
        .enter(
            &mut agent.session,
            &agent.setup.preamble,
            &agent.setup.tools,
        )
        .unwrap();
    let original = agent.session().state().context.stack().unwrap();
    let run = agent.run().await.unwrap();
    provider.assert_finished();
    let error = recorded(&agent, run.operations[0]);
    assert_eq!(error["is_error"], true);
    assert_eq!(agent.session().state().context.stack().unwrap(), original);
    assert_eq!(agent.session().state().grants.active().count(), 1);
    assert_eq!(revisions(agent.session()), []);
}

#[tokio::test]
async fn an_existing_epoch_does_not_acquire_a_new_lifecycle_tool_on_resume() {
    let (first, provider) = one_turn(
        Script::new()
            .turn(Turn::new().tool_call("open", "scope_enter", json!({"goal":"Inspect"})))
            .turn(Turn::new().tool_call("guess", "scope_succeed", json!({"goal":"Change"}))),
    );
    let mut old = first.setup.clone();
    old.preamble.retain_tools(|name| name != "scope_succeed");
    old.preamble
        .base
        .system
        .retain(|b| !b.text.contains("scope_succeed"));
    let mut s = Session::create(first.session().env().clone()).unwrap();
    s.commit(vec![EventDraft::new(
        s.next_id(),
        ActorRef::User,
        Payload::ControlChanged(ControlChange::ApprovalMode {
            decision: DecisionKind::LifecycleProposal,
            mode: ApprovalMode::AcceptAll,
        }),
    )])
    .unwrap();
    s.start_epoch(&old.preamble).unwrap();
    let previous = s.epoch().unwrap().preamble_ref;
    let mut agent = AgentLoop::start(s, first.setup.clone()).unwrap();
    allow_revision(&mut agent);
    agent.scheduler.rules.push(
        Layer::Session,
        Rule::allow(ToolSelector::name("scope_enter")),
    );
    agent.submit(&Item::text(Role::User, "Inspect")).unwrap();
    agent.run().await.unwrap();
    let run = agent.run().await.unwrap();
    provider.assert_finished();
    assert_eq!(recorded(&agent, run.operations[0])["is_error"], true);
    assert!(
        !agent
            .setup
            .preamble
            .tool_names()
            .any(|name| name == "scope_succeed")
    );
    assert_eq!(agent.session().epoch().unwrap().preamble_ref, previous);
    assert_eq!(agent.session().state().attempts.attempts().count(), 1);
    assert_eq!(revisions(agent.session()), []);
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(12))]
    #[test]
    fn only_authorized_revisions_extend_the_chain(
        allowed in proptest::collection::vec(proptest::bool::ANY,1..7)
    ) {
        tokio::runtime::Builder::new_current_thread()
            .enable_time().build().unwrap().block_on(check_chain(allowed));
    }
}

async fn check_chain(allowed: Vec<bool>) {
    let (mut agent, provider) = one_turn(Script::new().turn(Turn::new().tool_call(
        "open",
        "scope_enter",
        json!({"goal":"Read the logs"}),
    )));
    agent.run().await.unwrap();
    let mut expected = 0;
    for (i, allowed) in allowed.into_iter().enumerate() {
        let name = ToolSelector::name("scope_succeed");
        agent.scheduler.rules = verona_permissions::rule::RuleSet::default();
        agent.scheduler.rules.push(
            Layer::Session,
            if allowed {
                Rule::allow(name)
            } else {
                Rule::deny(name)
            },
        );
        let goal = format!("Explain step {i}");
        provider.push(Turn::new().tool_call(
            format!("revise-{i}"),
            "scope_succeed",
            json!({"goal":goal}),
        ));
        let before = *agent
            .session()
            .state()
            .context
            .stack()
            .unwrap()
            .top()
            .unwrap();
        let run = agent.run().await.unwrap();
        let failed = recorded(&agent, run.operations[0])["is_error"] == true;
        assert_ne!(allowed, failed);
        let after = *agent
            .session()
            .state()
            .context
            .stack()
            .unwrap()
            .top()
            .unwrap();
        assert_eq!(before.resume_point, after.resume_point);
        assert_eq!(allowed, before.attempt_id != after.attempt_id);
        expected += usize::from(allowed);
    }
    provider.push(Turn::new().tool_call("close", "scope_finish", json!({"narrative":"Verified"})));
    provider.push(
        Turn::new()
            .expect(Matcher::tool_result("open"))
            .text("done"),
    );
    agent.scheduler.rules.push(
        Layer::Session,
        Rule::allow(ToolSelector::name("scope_finish")),
    );
    agent.run().await.unwrap();
    agent.run().await.unwrap();
    provider.assert_finished();
    let s = agent.session();
    assert!(s.state().context.stack().unwrap().is_empty());
    assert_eq!(revisions(s).len(), expected);
    assert_eq!(
        s.state(),
        Session::open(s.env().clone(), s.id()).unwrap().state()
    );
}
