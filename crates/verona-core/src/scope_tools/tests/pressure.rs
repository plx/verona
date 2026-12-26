//! Scoped decisions through the normal catalog, retry and journal paths (#621).
use std::{num::NonZeroUsize, time::Duration};

use super::*;
use crate::roles::RoleProviders;
use verona_catalog::snapshot::from_models_dev_value;
use verona_config::load::Loader;
use verona_model::{
    operation::OperationRecord,
    pressure::PressureTier,
    proposal::{Proposal, ProposalKind},
    refs::SourceRef,
};
use verona_protocol::command::Control;
use verona_provider::error::{ErrorDetail, ProviderError};

pub(super) fn fixture(script: Script, mode: ApprovalMode) -> (AgentLoop, Arc<ScriptedProvider>) {
    let model =
        |input| json!({"tool_call":true,"limit":{"input":input,"context":32000,"output":4096}});
    let catalog = from_models_dev_value(
        json!({
            "scripted":{"models":{"normal":model(8000),"wide":model(16000)}}
        }),
        None,
    )
    .unwrap();
    let settings = Loader::new()
        .defaults(toml::toml! {
            [roles.main]
            [providers.priority]
            global = ["scripted"]
            [providers.scripted.roles.main]
            model = "normal"
        })
        .load()
        .unwrap();
    configured_agent(script, mode, catalog, &settings)
}

pub(super) fn configured_agent(
    script: Script,
    mode: ApprovalMode,
    catalog: verona_catalog::model::Catalog,
    settings: &verona_config::load::Config,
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
    let setup = LoopSetup {
        adapter: Arc::<ScriptedProvider>::clone(&provider),
        credentials: Credentials::None,
        preamble: RequestPreamble::default(),
        tools: Arc::new(ToolRegistry::new()),
        environment: None,
        config: LoopConfig::new(ModelConfig::new("normal")).with_max_iterations(NonZeroUsize::MIN),
    }
    .with_scope_tools()
    .unwrap();
    let mut providers = RoleProviders::new(catalog);
    providers.register(
        "scripted",
        Arc::<ScriptedProvider>::clone(&provider),
        Credentials::None,
    );
    let mut agent =
        AgentLoop::start_with_providers(session, setup, Some(settings), providers).unwrap();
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

fn enter() -> Turn {
    Turn::new().tool_call("open", "scope_enter", json!({"goal":"test"}))
}

#[tokio::test]
async fn staged_counts_follow_roles_and_replay_starts_cold() {
    use crate::prepare::RequestCosts;
    use verona_provider::adapter::{AdapterInfo, OmittedBlocks, WireDialect};
    use verona_tokens::estimator::EstimatorRegistry;

    // The transport stays scripted. Its identity selects real offline vocabularies.
    let script = Script::new()
        .adapter_info(AdapterInfo::new("openai", "test"))
        .dialect(WireDialect::Responses)
        .turn(enter())
        .turn(Turn::new().text("review").tokens(3000, 1))
        .turn(Turn::new().text("return").tokens(5000, 1))
        .turn(Turn::new().text("done"));
    let model =
        |input| json!({"tool_call":true,"limit":{"input":input,"context":32000,"output":4096}});
    let catalog = from_models_dev_value(
        json!({"scripted":{"models":{
            "gpt-4o":model(8000),"gpt-4":model(16000)
        }}}),
        None,
    )
    .unwrap();
    let settings = Loader::new()
        .defaults(toml::toml! {
            [roles.main]
            [roles.summary]
            [providers.priority]
            global = ["scripted"]
            [providers.scripted.roles.main]
            model = "gpt-4o"
            [providers.scripted.roles.summary]
            model = "gpt-4"
        })
        .load()
        .unwrap();
    let (mut agent, provider) =
        configured_agent(script, ApprovalMode::AcceptAll, catalog, &settings);
    let registry = EstimatorRegistry::default();
    let cold = |index| {
        let requests = provider.canonical_requests();
        let request: &verona_provider::request::CanonicalRequest = &requests[index];
        let estimator =
            registry.estimator_for(&verona_types::OPENAI_ADAPTER, request.model.as_str());
        RequestCosts::count(request, &OmittedBlocks::default(), estimator.as_ref())
            .total_tokens()
            .get()
    };

    agent.run().await.unwrap();
    let first = agent.request_counts.stats();
    assert!(first.misses > 0);
    agent.run().await.unwrap();
    let staged = agent.request_counts.stats();
    assert!(staged.hits > first.hits);
    assert_eq!(
        agent.session().state().pressure.unwrap().estimated_tokens,
        cold(1)
    );

    for (role, budget) in [("summary", 16000), ("main", 8000)] {
        agent
            .session_mut()
            .set_control(Control::Role { role: role.into() })
            .unwrap();
        agent
            .submit(&Item::text(Role::User, "お誕生日おめでとう"))
            .unwrap();
        agent.run().await.unwrap();
        let measured = agent.session().state().pressure.unwrap();
        assert_eq!(measured.budget_tokens, budget);
        if role == "summary" {
            assert_eq!(measured.estimated_tokens, cold(2));
            assert!(agent.request_counts.stats().misses >= staged.misses + first.misses);
        } else {
            assert_eq!(measured.estimated_tokens, cold(3) + 3000 - cold(1));
        }
    }
    provider.assert_finished();
    let replay = Session::open(agent.session().env().clone(), agent.session().id()).unwrap();
    assert_eq!(agent.session().state(), replay.state());
    let fresh =
        AgentLoop::start_with_providers(replay, agent.setup.clone(), None, agent.providers.clone())
            .unwrap();
    assert_eq!(
        fresh.request_counts.stats(),
        verona_tokens::cache::CacheStats::default()
    );
}

#[tokio::test]
async fn the_notice_itself_can_cross_the_soft_boundary_without_publishing_two_versions() {
    async fn projected(reported: u64) -> (u64, String) {
        let script = Script::new()
            .turn(enter().tokens(reported, 1))
            .turn(Turn::new().text("next"));
        let (mut agent, provider) = fixture(script, ApprovalMode::AcceptAll);
        agent.run().await.unwrap();
        agent.run().await.unwrap();
        let measured = agent.session().state().pressure.unwrap();
        let sent = serde_json::to_string(&provider.canonical_requests()[1]).unwrap();
        assert_eq!(sent.matches("Current scope status.").count(), 1);
        (measured.estimated_tokens, sent)
    }

    // Derive the opening turn's overhead from the fixture, so unrelated
    // changes to descriptions or the opening acknowledgement are harmless.
    let overhead = projected(2000).await.0 - 2000;
    for (tokens, tier) in [(6399, "fits"), (6400, "soft")] {
        let (estimated, sent) = projected(tokens - overhead).await;
        assert_eq!(estimated, tokens);
        assert!(sent.contains(&format!("Context pressure: {tier}.")));
    }
}

#[tokio::test]
async fn changed_tier_reaches_the_model_once_and_tracks_a_blocked_finish_across_replay() {
    blocked_closure("scope_finish", json!({}), ProposalKind::Finish).await;
}

#[tokio::test]
async fn a_revision_cannot_strand_an_outstanding_operation() {
    blocked_closure(
        "scope_succeed",
        json!({"goal":"Inspect the failure"}),
        ProposalKind::Succeed,
    )
    .await;
}

pub(super) fn start_operation(
    session: &mut Session,
    attempt: verona_model::id::AttemptId,
) -> verona_model::id::OperationId {
    let op = session.next_id();
    session
        .commit(vec![EventDraft::new(
            session.next_id(),
            ActorRef::Harness,
            Payload::OperationRequested(OperationRecord::requested(
                op,
                session.id(),
                Some(attempt),
                None,
                session.put_json(&"pending").unwrap(),
            )),
        )])
        .unwrap();
    op
}

async fn blocked_closure(name: &str, args: Value, kind: ProposalKind) {
    let script = Script::new()
        .turn(enter())
        .turn(
            Turn::new()
                .expect(Matcher::contains_text("Context pressure: fits"))
                .text("Checking.")
                .tokens(6800, 2),
        )
        .turn(Turn::error(ProviderError::Overloaded {
            detail: ErrorDetail::new("busy"),
            retry_after: Some(Duration::ZERO),
            should_retry: None,
        }))
        .turn(
            Turn::new()
                .expect(Matcher::contains_text("Context pressure: soft"))
                .tool_call("change", name, args),
        );
    let (mut agent, provider) = fixture(script, ApprovalMode::AcceptAll);
    agent
        .scheduler
        .rules
        .push(Layer::Session, Rule::allow(ToolSelector::name(name)));
    agent.run().await.unwrap();
    agent.run().await.unwrap();
    let session = agent.session_mut();
    assert_eq!(session.state().pressure.unwrap().tier, PressureTier::Fits);
    let first = session.state().pressure_event;
    let attempt = session
        .state()
        .context
        .stack()
        .unwrap()
        .top()
        .unwrap()
        .attempt_id;
    let op = start_operation(session, attempt);
    agent
        .submit(&Item::text(Role::User, "What remains?"))
        .unwrap();
    let run = agent.run().await.unwrap();
    provider.assert_finished();
    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[2], requests[3]);
    let sent = serde_json::to_string(&provider.canonical_requests()[3]).unwrap();
    assert_eq!(sent.matches("Context pressure: soft").count(), 1);
    assert!(sent.contains(&format!("Outstanding operations: {op}.")));
    let live = agent.session();
    let replay = Session::open(live.env().clone(), live.id()).unwrap();
    assert_eq!(live.state(), replay.state());
    let state = replay.state();
    assert_eq!(state.pressure.unwrap().tier, PressureTier::Soft);
    assert_ne!(state.pressure_event, first);
    let events = replay
        .env()
        .journal
        .read_events(&replay.id(), Seq::ZERO)
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind.as_str() == "context.pressure_measured")
            .count(),
        2
    );
    assert_eq!(state.context.stack().unwrap().attempt_ids(), [attempt]);
    assert_eq!(
        state
            .operations
            .outstanding()
            .map(|o| o.id)
            .collect::<Vec<_>>(),
        [op]
    );
    let proposal = events
        .iter()
        .filter(|e| e.kind.as_str() == "proposal.recorded")
        .map(|e| serde_json::from_value::<Proposal>(e.data.clone()).unwrap())
        .find(|p| p.kind == kind)
        .unwrap();
    let facts = proposal.informed_by.unwrap();
    assert_eq!(facts.pressure, state.pressure_event);
    assert_eq!(facts.outstanding_operations, [op]);
    let input = &state.invocations.get(run.invocations[0]).unwrap().input;
    assert!(input.included_source_refs.contains(&SourceRef::Event {
        event: facts.pressure.unwrap()
    }));
    assert_eq!(
        state.pressure.unwrap().revision_id,
        input.context_revision_id
    );
}

#[tokio::test]
async fn same_visible_tier_reuses_the_notice_but_a_model_switch_remeasures() {
    let script = Script::new()
        .turn(enter())
        .turn(Turn::new().text("checking"))
        .turn(Turn::new().text("still checking"))
        .turn(Turn::new().text("unknown limits"));
    let (mut agent, provider) = fixture(script, ApprovalMode::AcceptAll);
    agent.run().await.unwrap();
    agent.run().await.unwrap();
    let first = agent.session().state().pressure.unwrap();
    assert_eq!(first.budget_tokens, 8000);
    for (i, model) in ["wide", "unlisted"].into_iter().enumerate() {
        agent
            .session_mut()
            .set_control(Control::ModelOverride {
                role: "main".into(),
                provider: "scripted".into(),
                model: model.into(),
                effort: None,
            })
            .unwrap();
        agent.submit(&Item::text(Role::User, "Continue.")).unwrap();
        let run = agent.run().await.unwrap();
        let input = &agent
            .session()
            .state()
            .invocations
            .get(run.invocations[0])
            .unwrap()
            .input;
        let facts = shown_inputs(agent.session(), input.invocation_id, Command::Finish)
            .unwrap()
            .unwrap();
        let request = &provider.canonical_requests()[i + 2];
        let sent = serde_json::to_string(request).unwrap();
        assert_eq!(sent.matches("Context pressure: fits").count(), 1);
        if i == 0 {
            let measured = agent.session().state().pressure.unwrap();
            assert_eq!(measured.budget_tokens, 16000);
            assert_ne!(measured.model_config_ref, first.model_config_ref);
            assert_eq!(measured.model_config_ref, input.model_config_ref);
            assert_eq!(facts.pressure, agent.session().state().pressure_event);
        } else {
            assert!(sent.contains("Context pressure: unmeasured"));
            assert_eq!(facts.pressure, None);
        }
    }
    provider.assert_finished();
}
