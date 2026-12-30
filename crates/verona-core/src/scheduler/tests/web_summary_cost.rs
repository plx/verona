//! The summary of a fetched page does not change what a cut costs (#1395).

use verona_model::control::{ApprovalMode, ControlChange, DecisionKind};
use verona_provider::adapter::Capabilities;

use super::web_deadline::{harness_in, page};
use super::*;

/// The recorded cost of a scope whose last answer fetches a page and also
/// finishes the scope. With a `prompt`, the summarizer reads the page first.
async fn finish_cost(prompt: Option<&str>) -> u64 {
    let mut fetch = json!({"url": page().await});
    let mut turns = vec![
        Turn::new().tool_call("enter", "scope_enter", json!({"goal":"Read the page"})),
        Turn::new(),
        Turn::new().text("done"),
    ];
    if let Some(prompt) = prompt {
        fetch["prompt"] = json!(prompt);
        turns.insert(2, Turn::new().text("Tuesday"));
    }
    turns[1] = Turn::new().tool_call("page", "web_fetch", fetch).tool_call(
        "exit",
        "scope_finish",
        json!({"narrative":"Verified"}),
    );
    let requests = turns.len();
    // One breakpoint is for the preamble. The other one leaves with the scope,
    // so the cut bills again what came before the scope.
    let script = Script::new()
        .capabilities(Capabilities {
            prompt_caching: true,
            max_cache_breakpoints: Some(2),
            ..Capabilities::default()
        })
        .turns(turns);
    let fetch = Arc::new(verona_tools_web::fetch::WebFetch::new().unwrap());
    let (mut agent, provider) =
        harness_in(script, fetch, |setup| setup.with_scope_tools().unwrap());
    for name in ["scope_enter", "scope_finish"] {
        let rule = Rule::allow(ToolSelector::name(name));
        agent.scheduler.rules.push(Layer::Session, rule);
    }
    let accept = ControlChange::ApprovalMode {
        decision: DecisionKind::LifecycleProposal,
        mode: ApprovalMode::AcceptAll,
    };
    let session = agent.session_mut();
    let accept = EventDraft::new(
        session.next_id(),
        ActorRef::User,
        Payload::ControlChanged(accept),
    );
    session.commit(vec![accept]).unwrap();

    let run = agent.run().await.unwrap();
    assert_eq!(run.stop, LoopStop::EndTurn);
    assert_eq!(run.invocations.len(), requests);
    provider.assert_finished();
    let session = agent.session();
    let events = session
        .env()
        .journal
        .read_events(&session.id(), Seq::ZERO)
        .unwrap();
    let costs: Vec<_> = events
        .iter()
        .filter_map(|event| event.data["cost"]["tokens_billed_again"].as_u64())
        .collect();
    let [cost] = costs[..] else {
        panic!("expected one cut: {costs:?}");
    };
    cost
}

#[tokio::test]
async fn a_page_summary_does_not_hide_what_a_cut_bills_again() {
    let expected = finish_cost(None).await;
    assert!(expected > 0);
    assert_eq!(finish_cost(Some("What day?")).await, expected);
}
