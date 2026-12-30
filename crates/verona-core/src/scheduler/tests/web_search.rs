//! Which `web_search` a request offers while it replays reasoning (#1204),
//! and after the user rules hosted search out (#1222).

use std::num::NonZeroUsize;

use super::super::web_search::SentTools;
use super::*;
use verona_content::block::{ContentBlock, ProviderBinding, ReasoningBlock};
use verona_model::control::{ControlChange, DecisionKind};
use verona_model::epoch::EpochReason;
use verona_model::invocation::DispatchStatus;
use verona_model::proposal::ApprovalMode;
use verona_model::rebuild::Disposition;
use verona_model::revision::TriggerKind;
use verona_protocol::command::{Control, PermissionMode as ControlMode};
use verona_provider::adapter::{AdapterInfo, ProviderAdapter, WireDialect};
use verona_provider::error::{ErrorDetail, ProviderError};
use verona_provider::event::StopReason;
use verona_provider::request::{Provenance, RequestItem, ToolDefinition};
use verona_tools_web::search::{Settings, WebSearch};
use verona_types::{ANTHROPIC_ADAPTER, ANTHROPIC_NAMESPACE};

const MODEL: &str = "claude-opus-5-5";

pub(super) fn thought(provider: &str) -> ReasoningBlock {
    ReasoningBlock {
        text: "private thought".into(),
        signature: Some("fixture".into()),
        binding: Some(ProviderBinding::provider(provider)),
        ..ReasoningBlock::default()
    }
}

/// A turn that starts with a thought this provider can read.
pub(super) fn thinking() -> Turn {
    Turn::new().block(thought(ANTHROPIC_NAMESPACE.as_str()))
}

/// A loop on a model with hosted search, which the host has turned on.
pub(super) fn hosted(script: Script) -> (AgentLoop, Arc<ScriptedProvider>) {
    hosted_with(script, LoopConfig::new(ModelConfig::new(MODEL)))
}

/// As [`hosted`], but each run makes one request.
fn hosted_step(script: Script) -> (AgentLoop, Arc<ScriptedProvider>) {
    let config = LoopConfig::new(ModelConfig::new(MODEL));
    hosted_with(script, config.with_max_iterations(NonZeroUsize::MIN))
}

fn hosted_with(script: Script, config: LoopConfig) -> (AgentLoop, Arc<ScriptedProvider>) {
    let search = WebSearch::configured(Settings {
        hosted: true,
        searxng_url: None,
    })
    .unwrap()
    .unwrap();
    let registration = search.registration();
    let provider = Arc::new(ScriptedProvider::new(
        script
            .adapter_info(AdapterInfo::new(ANTHROPIC_ADAPTER.clone(), "1"))
            .dialect(WireDialect::Messages),
    ));
    let timeline = Arc::new(Timeline::default());
    let mut tools = probes(&timeline);
    tools.push(Arc::new(search));
    tools.extend(edit_tools::tools());
    let (mut session, setup) = loop_fixture(Script::new(), tools, None, |prompt, registry| {
        let mut preamble = RequestPreamble::assemble(prompt, registry);
        preamble.set_web_search(Some(registration));
        preamble.set_editing(Some(edit_tools::policy()));
        preamble
    });
    session
        .commit(vec![EventDraft::new(
            session.next_id(),
            ActorRef::User,
            Payload::ControlChanged(ControlChange::ApprovalMode {
                decision: DecisionKind::LifecycleProposal,
                mode: ApprovalMode::AcceptAll,
            }),
        )])
        .unwrap();
    let setup = LoopSetup {
        adapter: Arc::<ScriptedProvider>::clone(&provider),
        config,
        ..setup
    }
    .with_scope_tools()
    .unwrap();
    let mut agent = AgentLoop::start(session, setup).unwrap();
    allow_scopes(&mut agent, None);
    agent
        .submit(&Item::text(Role::User, "Run the checks."))
        .unwrap();
    (agent, provider)
}

/// Allows the scope tools, with one more rule.
pub(super) fn allow_scopes(agent: &mut AgentLoop, rule: Option<Rule>) {
    agent.scheduler.rules = RuleSet::new();
    let scopes = ["scope_enter", "scope_succeed", "scope_finish"];
    for rule in scopes
        .map(|name| Rule::allow(ToolSelector::name(name)))
        .into_iter()
        .chain(rule)
    {
        agent.scheduler.rules.push(Layer::Session, rule);
    }
}

pub(super) fn deny_search() -> Rule {
    Rule::deny(ToolSelector::name("web_search"))
}

/// What each request offered, and how many thoughts it replayed.
pub(super) fn sent(provider: &ScriptedProvider) -> Vec<(Offer, usize)> {
    provider
        .canonical_requests()
        .iter()
        .map(|request| {
            let replayed = request
                .items
                .iter()
                .filter(|item| item.provenance == Provenance::Original)
                .flat_map(|item| &item.item.content)
                .filter(|block| matches!(block, ContentBlock::Reasoning(_)))
                .count();
            (Offer::of(request), replayed)
        })
        .collect()
}

pub(super) async fn ask_again(agent: &mut AgentLoop) {
    agent.submit(&Item::text(Role::User, "Again.")).unwrap();
    agent.run().await.unwrap();
}

pub(super) fn switch_model(agent: &mut AgentLoop, model: &str) {
    let control = Control::ModelOverride {
        role: "main".into(),
        provider: "anthropic".into(),
        model: model.into(),
        effort: None,
    };
    agent.session.set_control(control).unwrap();
}

#[test]
fn the_offer_is_read_from_a_request_body_in_every_dialect() {
    use verona_provider_anthropic::client::AnthropicClient;
    use verona_provider_compat::{chat::ChatClient, gemini::GeminiClient};
    use verona_provider_openai::client::OpenAiClient;

    let anthropic = AnthropicClient::new().unwrap();
    let openai = OpenAiClient::new().unwrap();
    let chat = ChatClient::new("lab", "https://example.invalid/v1").unwrap();
    let gemini = GeminiClient::new().unwrap();
    let search = WebSearch::configured(Settings {
        hosted: true,
        searxng_url: Some("https://example.org/search".parse().unwrap()),
    })
    .unwrap()
    .unwrap();
    let cases: [(&dyn ProviderAdapter, &str, bool); 4] = [
        (&anthropic, MODEL, true),
        (&openai, "gpt-6.2-astra", true),
        (&chat, "gpt-4.1", false),
        (&gemini, "gemini-3-pro", false),
    ];
    for (adapter, model, hosts) in cases {
        let mut request = CanonicalRequest::new(model);
        request.items.push(RequestItem::new(
            "message",
            Item::text(Role::User, "Use web_search."),
        ));
        for name in ["read", "web_search"] {
            let schema = json!({"type":"object","properties":{}});
            let offer = |request: &CanonicalRequest| {
                let body = adapter.lower(request).unwrap().body;
                serde_json::from_slice::<SentTools>(&body).unwrap().offer()
            };
            assert_eq!(offer(&request), Offer::Absent, "{model}");
            request
                .preamble
                .tools
                .push(ToolDefinition::function(name, name, "Sample", schema));
            let declared = if name == "web_search" {
                Offer::Local
            } else {
                Offer::Absent
            };
            assert_eq!(offer(&request), declared, "{model}");
            if name == "web_search" {
                let registration = search.registration();
                registration.select(&mut request, &adapter.info().id, true);
                assert_eq!(offer(&request), Offer::of(&request), "{model}");
                assert_eq!(offer(&request) == Offer::Hosted, hosts, "{model}");
            }
        }
    }
}

#[tokio::test]
async fn a_new_epoch_keeps_open_and_succeeded_scopes() {
    let script = Script::new()
        .turn(thinking().tool_call("outer", "scope_enter", json!({"goal":"Read the logs"})))
        .turn(thinking().tool_call("inner", "scope_enter", json!({"goal":"Find the error"})))
        .turn(thinking().tool_call("work", "probe", json!({"label":"evidence"})))
        .turn(thinking().tool_call("revise", "scope_succeed", json!({"goal":"Explain it"})))
        .turn(thinking().text("Explained."));
    let (mut agent, provider) = hosted(script);
    agent.run().await.unwrap();
    let before = agent.session.state().clone();
    let stack = before.context.stack().unwrap();
    let old_epoch = agent.session.epoch().unwrap().clone();

    allow_scopes(&mut agent, Some(deny_search()));
    provider.push(
        thinking()
            .expect(RequestMatcher::tool_result("work"))
            .tool_call("close", "scope_finish", json!({"narrative":"Verified"})),
    );
    provider.push(
        Turn::new()
            .expect(RequestMatcher::tool_result("inner"))
            .expect(RequestMatcher::contains_text("Verified"))
            .text("Done."),
    );
    ask_again(&mut agent).await;
    provider.assert_finished();
    assert_eq!(
        sent(&provider),
        [
            (Offer::Hosted, 0),
            (Offer::Hosted, 1),
            (Offer::Hosted, 2),
            (Offer::Hosted, 3),
            (Offer::Hosted, 4),
            (Offer::Absent, 0),
            // The finished scope took its thinking with it.
            (Offer::Absent, 0),
        ]
    );

    let session = &agent.session;
    let state = session.state();
    let epoch = session.epoch().unwrap();
    assert_eq!(epoch.reason, EpochReason::PreambleChange);
    assert_eq!(epoch.preamble_ref, old_epoch.preamble_ref);
    assert_ne!(epoch.id, old_epoch.id);
    // Both attempts stayed open across the rebuild. Then the inner one closed.
    assert_eq!(
        state.context.stack().unwrap().attempt_ids(),
        stack.attempt_ids()[..1]
    );
    let events = session
        .env()
        .journal
        .read_events(&session.id(), Seq::ZERO)
        .unwrap();
    let rebuilds: Vec<verona_model::transition::ContextTransition> = events
        .into_iter()
        .filter(|event| event.data["rebuild"].is_object())
        .map(|event| serde_json::from_value(event.data).unwrap())
        .collect();
    let [rebuild] = rebuilds.as_slice() else {
        panic!("one new epoch: {rebuilds:?}");
    };
    // One marker stands for the inner attempt and the one it succeeded.
    let markers = rebuild.entries.iter().filter(|e| e.body.is_scope_marker());
    assert_eq!(markers.count(), 2);
    let [dropped] = rebuild.rebuild.as_ref().unwrap().dropped.as_slice() else {
        panic!("one marker is left out");
    };
    assert_eq!(dropped.disposition, Disposition::Superseded);
    let trigger = rebuild.trigger.as_ref().unwrap();
    assert_eq!(trigger.kind, TriggerKind::Other("preamble_change".into()));
    assert_eq!(trigger.evidence.len(), 1);
    let cost = rebuild.cost.as_ref().unwrap();
    assert_eq!(cost.bound_content_dropped.len(), 5);
    assert!(cost.tokens_billed_again > 0);
    let reopened = Session::open(session.env().clone(), session.id()).unwrap();
    assert_eq!(reopened.state(), state);
}

#[tokio::test]
async fn thinking_from_two_offers_starts_one_epoch() {
    let script = Script::new()
        .turn(thinking().text("One."))
        .turn(thinking().text("Two."))
        .turn(thinking().text("Three."))
        .turn(Turn::new().text("Four."));
    let (mut agent, provider) = hosted(script);
    let first = agent.run().await.unwrap().invocations[0];
    ask_again(&mut agent).await;
    // An earlier version could change the offer and keep the thinking.
    agent.search_offers.record(first, Offer::Absent);
    ask_again(&mut agent).await;
    ask_again(&mut agent).await;
    assert_eq!(
        sent(&provider),
        [
            (Offer::Hosted, 0),
            (Offer::Hosted, 1),
            (Offer::Hosted, 0),
            (Offer::Hosted, 1),
        ]
    );
}

#[tokio::test]
async fn reasoning_that_the_provider_cannot_read_does_not_hold_the_offer() {
    let other = Turn::new().block(thought("openai")).text("One.");
    let script = Script::new().turn(other).turn(Turn::new().text("Two."));
    let (mut agent, provider) = hosted(script);
    allow_scopes(&mut agent, Some(deny_search()));
    agent.run().await.unwrap();
    let epoch = agent.session.epoch().unwrap().id;
    allow_scopes(&mut agent, None);
    ask_again(&mut agent).await;
    assert_eq!(sent(&provider), [(Offer::Absent, 0), (Offer::Hosted, 1)]);
    assert_eq!(agent.session.epoch().unwrap().id, epoch);
}

#[tokio::test]
async fn a_model_without_hosted_search_does_not_read_thinking_from_one_with_it() {
    let script = Script::new()
        .turn(thinking().text("One."))
        .turn(thinking().text("Two."))
        .turn(Turn::new().text("Three."));
    let (mut agent, provider) = hosted(script);
    agent.run().await.unwrap();
    for model in ["claude-without-search", MODEL] {
        switch_model(&mut agent, model);
        ask_again(&mut agent).await;
    }
    assert_eq!(
        sent(&provider),
        [(Offer::Hosted, 0), (Offer::Absent, 0), (Offer::Absent, 1)]
    );
}

fn plan_mode() -> Control {
    Control::PermissionMode {
        mode: ControlMode::Plan,
    }
}

fn busy() -> Turn {
    Turn::error(ProviderError::Overloaded {
        detail: ErrorDetail::new("busy"),
        retry_after: Some(Duration::from_secs(3)),
        should_retry: None,
    })
}

/// Runs `agent`, and starts plan mode while its first request waits for a
/// retry.
async fn run_into_plan_mode(
    agent: &mut AgentLoop,
    provider: &ScriptedProvider,
) -> Result<LoopStop, LoopError> {
    let steering = agent.steering();
    let (outcome, ()) = tokio::join!(agent.run(), async {
        while provider.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        steering.set_control(plan_mode(), None).await.unwrap();
    });
    outcome.map(|outcome| outcome.stop)
}

#[tokio::test(start_paused = true)]
async fn a_withdrawn_retry_is_replaced_at_the_same_provider() {
    let script = Script::new().turn(busy()).turn(Turn::new().text("Done."));
    let (mut agent, provider) = hosted(script);
    let started = tokio::time::Instant::now();
    let check = crate::diagnostics::tests::observe_retries();
    let stop = run_into_plan_mode(&mut agent, &provider).await.unwrap();
    // The user withdrew the retry, so nobody gave up on the provider.
    let retry = json!({
        "message": "attempt failed, retry allowed",
        "attempt": 1,
        "delay": 3_000_000_000_u64,
        "source": "RetryAfter",
    });
    check(&[retry], &["busy"]);
    assert_eq!(stop, LoopStop::EndTurn);
    // The new request keeps the wait that the provider asked for.
    assert!(started.elapsed() >= Duration::from_secs(3));
    assert_eq!(sent(&provider), [(Offer::Hosted, 0), (Offer::Absent, 0)]);

    let session = &agent.session;
    let events = session
        .env()
        .journal
        .read_events(&session.id(), Seq::ZERO)
        .unwrap();
    let kinds: Vec<_> = events
        .iter()
        .map(|event| event.kind.as_str())
        .filter(|kind| kind.starts_with("invocation."))
        .collect();
    assert_eq!(
        kinds,
        [
            "invocation.prepared",
            // The first send: its intent, and the refusal.
            "invocation.dispatched",
            "invocation.dispatched",
            // The retry: its intent, and why it was not sent.
            "invocation.dispatched",
            "invocation.dispatched",
            "invocation.failed",
            "invocation.prepared",
            "invocation.dispatched",
            "invocation.dispatched",
            "invocation.completed",
        ]
    );
    let failed = events
        .iter()
        .find(|event| event.kind.as_str() == "invocation.failed")
        .unwrap();
    let replaced = events
        .iter()
        .rfind(|event| event.kind.as_str() == "invocation.prepared")
        .unwrap();
    assert_eq!(replaced.caused_by, [session.event_ref(failed.id)]);
    let reopened = Session::open(session.env().clone(), session.id()).unwrap();
    assert_eq!(reopened.state(), session.state());
}

#[tokio::test(start_paused = true)]
async fn a_request_can_be_withdrawn_until_its_answer_starts() {
    let wait = Duration::from_secs(20);
    // The adapter can wait too, for example in its rate-limit queue.
    let held = Turn::new().delay(wait).text("I search.");
    let answering = Turn::new().text("I").delay(wait).text(" search.");
    for (turn, withdrawn) in [(held, true), (answering, false)] {
        let (mut agent, provider) = hosted(Script::new().turn(turn));
        if withdrawn {
            provider.push(Turn::new().text("Done."));
        }
        let started = tokio::time::Instant::now();
        let stop = run_into_plan_mode(&mut agent, &provider).await.unwrap();
        assert_eq!(stop, LoopStop::EndTurn);
        assert_eq!(started.elapsed() < wait, withdrawn);
        provider.assert_finished();
        let offers = if withdrawn {
            vec![(Offer::Hosted, 0), (Offer::Absent, 0)]
        } else {
            vec![(Offer::Hosted, 0)]
        };
        assert_eq!(sent(&provider), offers);

        // The provider may have received the request, so the journal keeps
        // the attempt.
        let session = &agent.session;
        let first = session.state().invocations.records().next().unwrap();
        let status = if withdrawn {
            DispatchStatus::Failed
        } else {
            DispatchStatus::Responded
        };
        assert_eq!(first.status, status);
        assert_eq!(first.transport_attempts.len(), 1);
        let reopened = Session::open(session.env().clone(), session.id()).unwrap();
        assert_eq!(reopened.state(), session.state());
    }
}

#[tokio::test(start_paused = true)]
async fn a_withdrawn_retry_at_the_iteration_limit_says_why_the_run_stopped() {
    let (mut agent, provider) = hosted_step(Script::new().turn(busy()));
    let error = run_into_plan_mode(&mut agent, &provider).await.unwrap_err();
    let shown = ErrorChain::new(&error).to_string();
    assert!(
        shown.ends_with("failed: hosted web search is no longer allowed"),
        "{shown}"
    );
    assert_eq!(sent(&provider), [(Offer::Hosted, 0)]);
}

/// The usage of the refused request is unknown, as before a provider fallback.
#[tokio::test(start_paused = true)]
async fn a_withdrawn_retry_stops_a_run_with_a_token_or_cost_budget() {
    use crate::budgets::Metric;
    for (key, metric) in [
        ("tokens", Metric::Tokens),
        ("cost_microusd", Metric::CostMicrousd),
    ] {
        let (mut agent, provider) = hosted(Script::new().turn(busy()));
        let config = verona_config::load::Loader::new()
            .flag(format!("budgets.session.{key}=1000000"))
            .load()
            .unwrap();
        agent.session_mut().apply_config(&config).unwrap();
        let stop = run_into_plan_mode(&mut agent, &provider).await.unwrap();
        let LoopStop::BudgetLimit(reason) = stop else {
            panic!("expected a budget stop, got {stop:?}");
        };
        assert_eq!((reason.metric, reason.spent), (metric, None));
        assert_eq!(sent(&provider), [(Offer::Hosted, 0)]);
    }
}

#[tokio::test]
async fn a_frozen_request_is_checked_after_every_wait() {
    let (mut agent, provider) = hosted(Script::new());
    let settings = agent.session.settings().unwrap();
    let now = agent.session.env().clock.now();
    let choice = agent
        .providers
        .candidates_at(&settings, &settings.role, now)
        .unwrap()
        .primary;
    let turn = agent.prepare(&choice, &settings, None).unwrap();
    let dispatch = agent
        .record_prepared(&turn.prepared, &choice, None, None, false)
        .unwrap();
    let invocation = dispatch.invocation;
    assert!(!agent.search_withdrawn(invocation).unwrap());
    allow_scopes(&mut agent, Some(deny_search()));
    assert!(agent.search_withdrawn(invocation).unwrap());
    allow_scopes(&mut agent, None);
    assert!(!agent.search_withdrawn(invocation).unwrap());

    // A command that has arrived is applied first.
    let steering = agent.steering();
    let mut command = Box::pin(steering.set_control(plan_mode(), None));
    assert!(futures::poll!(&mut command).is_pending());
    assert!(agent.search_withdrawn(invocation).unwrap());
    command.await.unwrap();

    // The first send waits too, for example for credentials.
    let owner = tokio_util::sync::CancellationToken::new();
    let (_, output) = agent
        .send_summary(
            dispatch,
            &choice,
            &turn.provider,
            turn.prepared.lowered,
            &turn.estimate,
            &owner,
        )
        .await
        .unwrap();
    assert!(output.is_none());
    assert_eq!(sent(&provider), []);
}

#[tokio::test]
async fn a_paused_turn_ends_with_a_notice_when_hosted_search_goes_away() {
    let model = |model: &str| Control::ModelOverride {
        role: "main".into(),
        provider: "anthropic".into(),
        model: model.into(),
        effort: None,
    };
    for (control, thinks, offer) in [
        (model(MODEL), false, Offer::Hosted),
        (model(MODEL), true, Offer::Hosted),
        (plan_mode(), false, Offer::Absent),
        (plan_mode(), true, Offer::Absent),
        (model("claude-without-search"), false, Offer::Absent),
    ] {
        let turn = if thinks { thinking() } else { Turn::new() };
        let paused = turn.text("I search.").stop(StopReason::Pause);
        let (mut agent, provider) = hosted_step(Script::new().turn(paused));
        let stop = agent.run().await.unwrap().stop;
        assert_eq!(stop, LoopStop::IterationLimit);

        agent.session.set_control(control).unwrap();
        provider.push(Turn::new().text("Done."));
        assert_eq!(agent.run().await.unwrap().stop, LoopStop::EndTurn);
        let requests = provider.canonical_requests();
        assert_eq!(Offer::of(&requests[1]), offer);
        let last = &requests[1].items.last().unwrap().item;
        if offer == Offer::Hosted {
            assert_eq!(last.role, Role::Assistant);
        } else {
            assert_eq!(last.role, Role::User);
            let text = serde_json::to_string(last).unwrap();
            assert!(
                text.contains("Hosted web search is no longer available"),
                "{text}"
            );
        }
        let session = &agent.session;
        let reopened = Session::open(session.env().clone(), session.id()).unwrap();
        assert_eq!(reopened.state(), session.state());
    }
}
