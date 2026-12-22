//! Which `web_search` a request offers while it replays reasoning (#1204).

use super::super::web_search::{Offer, SentTools};
use super::*;
use verona_content::block::{ContentBlock, ProviderBinding, ReasoningBlock};
use verona_model::control::{ControlChange, DecisionKind};
use verona_model::epoch::EpochReason;
use verona_model::proposal::ApprovalMode;
use verona_model::rebuild::Disposition;
use verona_model::revision::TriggerKind;
use verona_provider::adapter::{AdapterInfo, ProviderAdapter, WireDialect};
use verona_provider::request::{Provenance, RequestItem, ToolDefinition};
use verona_tools_web::search::{Settings, WebSearch};
use verona_types::{ANTHROPIC_ADAPTER, ANTHROPIC_NAMESPACE};

const MODEL: &str = "claude-opus-5-5";

fn thought(provider: &str) -> ReasoningBlock {
    ReasoningBlock {
        text: "private thought".into(),
        signature: Some("fixture".into()),
        binding: Some(ProviderBinding::provider(provider)),
        ..ReasoningBlock::default()
    }
}

/// A turn that starts with a thought this provider can read.
fn thinking() -> Turn {
    Turn::new().block(thought(ANTHROPIC_NAMESPACE.as_str()))
}

/// A loop on a model with hosted search, which the host has turned on.
fn hosted(script: Script) -> (AgentLoop, Arc<ScriptedProvider>) {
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
    let (mut session, setup) = loop_fixture(Script::new(), tools, None, |prompt, registry| {
        let mut preamble = RequestPreamble::assemble(prompt, registry);
        preamble.set_web_search(Some(registration));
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
        adapter: provider.clone(),
        config: LoopConfig::new(ModelConfig::new(MODEL)),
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
fn allow_scopes(agent: &mut AgentLoop, rule: Option<Rule>) {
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

fn deny_search() -> Rule {
    Rule::deny(ToolSelector::name(WEB_SEARCH))
}

/// What each request offered, and how many thoughts it replayed.
fn sent(provider: &ScriptedProvider) -> Vec<(Offer, usize)> {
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

async fn ask_again(agent: &mut AgentLoop) {
    agent.submit(&Item::text(Role::User, "Again.")).unwrap();
    agent.run().await.unwrap();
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
        for name in ["read", WEB_SEARCH] {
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
            let declared = if name == WEB_SEARCH {
                Offer::Local
            } else {
                Offer::Absent
            };
            assert_eq!(offer(&request), declared, "{model}");
            if name == WEB_SEARCH {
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
        agent
            .session
            .set_control(verona_protocol::command::Control::ModelOverride {
                role: "main".into(),
                provider: "anthropic".into(),
                model: model.into(),
                effort: None,
            })
            .unwrap();
        ask_again(&mut agent).await;
    }
    assert_eq!(
        sent(&provider),
        [(Offer::Hosted, 0), (Offer::Absent, 0), (Offer::Absent, 1)]
    );
}
