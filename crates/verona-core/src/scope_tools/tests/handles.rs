//! Attempt handles across a compaction (#1302).

use super::*;
use verona_catalog::snapshot::from_models_dev_value;
use verona_model::id::AttemptId;

/// The settings that give the compaction role a model of its own.
pub(super) fn roles() -> verona_config::load::Loader {
    verona_config::load::Loader::new().defaults(toml::toml! {
        [roles.main]
        [roles.compaction]
        [providers.priority]
        global = ["scripted"]
        [providers.scripted.roles.main]
        model = "normal"
        [providers.scripted.roles.compaction]
        model = "compact"
    })
}

/// An agent whose main model accepts far less input than its compaction model.
pub(super) fn compacting() -> (AgentLoop, Arc<ScriptedProvider>) {
    let limits =
        |input| json!({"tool_call":true,"limit":{"context":240_000,"input":input,"output":4096}});
    let catalog = from_models_dev_value(
        json!({"scripted":{"models":{"normal":limits(20_000),"compact":limits(200_000)}}}),
        None,
    )
    .unwrap();
    let settings = roles().load().unwrap();
    let (mut agent, provider) =
        pressure::configured_agent(Script::new(), ApprovalMode::AcceptAll, catalog, &settings);
    for name in ["scope_raise", "scope_retry"] {
        agent
            .scheduler
            .rules
            .push(Layer::Session, Rule::allow(ToolSelector::name(name)));
    }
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
    (agent, provider)
}

/// Runs one scope tool call. Returns whether it was accepted, and its text.
pub(super) async fn call(
    agent: &mut AgentLoop,
    p: &ScriptedProvider,
    name: &str,
    args: Value,
) -> (bool, String) {
    let id = format!("call-{}", agent.session().head());
    p.push(Turn::new().tool_call(id, name, args));
    let run = agent.run().await.unwrap();
    let result = recorded(agent, run.operations[0]);
    let text = result["content"][0]["text"].as_str().unwrap();
    (result["is_error"] != true, text.to_owned())
}

/// Opens three nested scopes. Returns the handles that the model is shown,
/// outermost first.
async fn open_three(agent: &mut AgentLoop, p: &ScriptedProvider) -> [String; 3] {
    let mut shown = [const { String::new() }; 3];
    for (handle, goal) in shown.iter_mut().zip(["direct", "read", "check"]) {
        let (_, text) = call(agent, p, "scope_enter", json!({"goal":goal})).await;
        let opened = text.strip_prefix("Opened ").unwrap();
        *handle = opened.split_once('.').unwrap().0.to_owned();
    }
    shown
}

pub(super) fn open(agent: &AgentLoop) -> Vec<AttemptId> {
    let stack = agent.session().state().context.stack().unwrap();
    stack.attempt_ids()
}

fn handles(agent: &AgentLoop) -> std::collections::BTreeMap<String, AttemptId> {
    retry::handles(agent.session())
}

/// Fills the context, so that the next request compacts it first.
pub(super) async fn compact(agent: &mut AgentLoop, p: &ScriptedProvider) {
    let before = open(agent);
    p.push(Turn::new().text("finding ".repeat(60_000)));
    agent.run().await.unwrap();
    agent.submit(&Item::text(Role::User, "Go on.")).unwrap();
    p.push(Turn::new().text("Summary of the work so far."));
    agent.run().await.unwrap();
    p.assert_finished();
    let state = agent.session().state();
    let continued: Vec<_> = open(agent)
        .into_iter()
        .map(|id| state.attempts.get(id).unwrap().continues.unwrap())
        .collect();
    assert_eq!(continued, before);
}

#[tokio::test]
async fn a_signal_reaches_the_outermost_scope_after_each_compaction() {
    for compactions in 1..=2 {
        let (mut agent, p) = compacting();
        let [outer, _, _] = open_three(&mut agent, &p).await;
        for _ in 0..compactions {
            compact(&mut agent, &p).await;
        }
        let receiver = open(&agent)[0];
        let signal = json!({
            "kind":"premise_invalid",
            "finding":"the input was stale",
            "requested_receiver":outer,
        });
        let (accepted, text) = call(&mut agent, &p, "scope_raise", signal).await;
        assert!(accepted, "after {compactions}: {text}");
        assert_eq!(open(&agent), [receiver]);
    }
}

#[tokio::test]
async fn a_compaction_moves_only_the_handles_of_the_open_scopes() {
    let (mut agent, p) = compacting();
    let shown = open_three(&mut agent, &p).await;
    let done = json!({"narrative":"checked"});
    assert!(call(&mut agent, &p, "scope_finish", done).await.0);
    let before = handles(&agent);
    compact(&mut agent, &p).await;

    let after = handles(&agent);
    let [outer, middle] = open(&agent)[..] else {
        panic!("two scopes are open");
    };
    assert_eq!(after[&shown[0]], outer);
    assert_eq!(after[&shown[1]], middle);
    // A scope that closed earlier keeps its handle. The compaction's own
    // number named the innermost scope before #1302, and still does. The load
    // that states the goals comes after it and names nothing.
    assert_eq!(after[&shown[2]], before[&shown[2]]);
    let revisions = agent.session().state().context.revisions().count();
    let own = format!("a{}", revisions - 1);
    assert_eq!(after[&own], middle);
    assert_eq!(after.len(), before.len() + 1);

    let s = agent.session();
    let reopened = Session::open(s.env().clone(), s.id()).unwrap();
    assert_eq!(retry::handles(&reopened), after);
}

#[tokio::test]
async fn a_retry_takes_the_opening_handles_after_a_compaction() {
    let (mut agent, p) = compacting();
    let [outer, middle, inner] = open_three(&mut agent, &p).await;
    // Of the open attempts, only the top one can be retried. The handle of
    // another gets the same refusal before and after.
    let mut refused = Vec::new();
    for placement in ["resume", "head"] {
        let args = json!({"attempt":outer,"placement":placement});
        let result = call(&mut agent, &p, "scope_retry", args.clone()).await;
        assert!(!result.0, "{placement}");
        refused.push((args, result));
    }
    compact(&mut agent, &p).await;
    for (args, before) in refused {
        let after = call(&mut agent, &p, "scope_retry", args.clone()).await;
        assert_eq!(after, before, "{args}");
    }

    let top = open(&agent)[2];
    let (accepted, text) = call(&mut agent, &p, "scope_retry", json!({"attempt":inner})).await;
    assert!(accepted, "{text}");
    let retried = open(&agent)[2];
    let state = agent.session().state();
    assert_eq!(state.attempts.get(retried).unwrap().retry_of, Some(top));
    // The retry was shown a handle of its own, so the old one stays behind.
    assert_eq!(handles(&agent)[&inner], top);

    // A scope that closes after the compaction keeps its handle too.
    let closed = open(&agent)[1];
    for _ in 0..2 {
        let done = json!({"narrative":"done"});
        assert!(call(&mut agent, &p, "scope_finish", done).await.0);
    }
    let again = json!({"attempt":middle,"placement":"head"});
    let (accepted, text) = call(&mut agent, &p, "scope_retry", again).await;
    assert!(accepted, "{text}");
    let retried = open(&agent)[1];
    let state = agent.session().state();
    assert_eq!(state.attempts.get(retried).unwrap().retry_of, Some(closed));
}

#[tokio::test]
async fn the_refusal_of_an_unknown_handle_lists_the_open_ones() {
    let (mut agent, p) = compacting();
    let unknown = json!({"attempt":"a99"});
    let (accepted, text) = call(&mut agent, &p, "scope_retry", unknown.clone()).await;
    assert!(!accepted);
    assert_eq!(text, "Unknown attempt handle a99. No attempt is open.");

    let [outer, middle, _] = open_three(&mut agent, &p).await;
    let done = json!({"narrative":"checked"});
    assert!(call(&mut agent, &p, "scope_finish", done).await.0);
    compact(&mut agent, &p).await;
    // The messages that opened the scopes are gone. The new context states
    // each handle once with its goal (#1352).
    p.push(Turn::new().text("Continuing."));
    agent.run().await.unwrap();
    let requests = p.canonical_requests();
    let items = serde_json::to_string(&requests.last().unwrap().items).unwrap();
    assert!(items.contains("Summary of the work so far."));
    assert!(!items.contains("Opened a"));
    for handle in [&outer, &middle] {
        let stated = format!("Attempt {handle} is still open.");
        assert_eq!(items.matches(&stated).count(), 1);
    }

    // The list gives the handles that were shown, and not the number of the
    // compaction, which also names the innermost scope.
    let expected =
        format!("Unknown attempt handle a99. Open attempts, outermost first: {outer}, {middle}.");
    agent.submit(&Item::text(Role::User, "Go on.")).unwrap();
    let (accepted, text) = call(&mut agent, &p, "scope_retry", unknown).await;
    assert!(!accepted);
    assert_eq!(text, expected);
    let signal = json!({"kind":"premise_invalid","finding":"stale","requested_receiver":"a99"});
    let (accepted, text) = call(&mut agent, &p, "scope_raise", signal).await;
    assert!(!accepted);
    assert_eq!(text, expected);
}

#[tokio::test]
async fn a_command_scope_that_showed_no_handle_is_listed_and_takes_a_signal() {
    let (mut agent, p) = compacting();
    let path = std::path::Path::new("check.md");
    let command = verona_commands::command::Command::parse(
        path,
        "---\ndescription: Check\nresult_contract: {type: boolean}\n---\nCheck it.",
    )
    .unwrap();
    crate::commands::Prepared::new(&command, &[], None, Vec::new())
        .unwrap()
        .enter(
            &mut agent.session,
            &agent.setup.preamble,
            &agent.setup.tools,
        )
        .unwrap();
    let opened = format!("a{}", agent.session().state().context.revisions().count());
    let (_, text) = call(&mut agent, &p, "scope_enter", json!({"goal":"read"})).await;
    let requests = p.canonical_requests();
    let items = serde_json::to_string(&requests.last().unwrap().items).unwrap();
    assert!(items.contains("Check it."));
    assert!(!items.contains("Opened a"));
    let nested = text.strip_prefix("Opened ").unwrap();
    let nested = nested.split_once('.').unwrap().0;
    compact(&mut agent, &p).await;

    let receiver = open(&agent)[0];
    let signal = |handle: &str| json!({"kind":"premise_invalid","finding":"stale","requested_receiver":handle});
    let (accepted, text) = call(&mut agent, &p, "scope_raise", signal("a99")).await;
    assert!(!accepted);
    assert_eq!(
        text,
        format!("Unknown attempt handle a99. Open attempts, outermost first: {opened}, {nested}.")
    );
    let (accepted, text) = call(&mut agent, &p, "scope_raise", signal(&opened)).await;
    assert!(accepted, "{text}");
    assert_eq!(open(&agent), [receiver]);
}
