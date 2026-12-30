//! What an open scope shows after its context is rebuilt (#1320).

use super::handles::{call, compact, compacting, open};
use super::*;
use verona_model::capability::Manual;
use verona_model::entry::{CapabilityAction, Retention};
use verona_model::id::{ObjectRef, OperationId};
use verona_model::pressure::PressureTier;
use verona_model::refs::SourceRef;
use verona_model::transition::{ContextTransition, NewEntry};
use verona_tokens::heuristic::HeuristicEstimator;
use verona_types::BaselineTokens;

/// An agent with two manuals, `style` and `checks`, whose instructions end in
/// `style-text` and `checks-text`, each after `filler` words.
pub(super) fn fixture(filler: [usize; 2]) -> (AgentLoop, Arc<ScriptedProvider>, RequestPreamble) {
    let (mut agent, p) = compacting();
    for name in ["scope_succeed", "scope_finish"] {
        agent
            .scheduler
            .rules
            .push(Layer::Session, Rule::allow(ToolSelector::name(name)));
    }
    let manual = |name: &str, filler| Manual {
        name: name.into(),
        description: format!("How to follow {name}."),
        body: format!("{}{name}-text", "rule ".repeat(filler)),
    };
    // Entry checks the advertised finish route as well as the manual index.
    let mut preamble = agent.setup.preamble.clone();
    preamble
        .index_manuals(
            agent.session.store(),
            [&manual("style", filler[0]), &manual("checks", filler[1])],
        )
        .unwrap();
    (agent, p, preamble)
}

/// A command needs the same finish route that dispatch recognizes (#1596).
#[test]
fn a_hidden_finish_tool_or_a_different_instance_cannot_close_a_command() {
    let (mut agent, _) = compacting();
    let command = verona_commands::command::Command::parse(
        std::path::Path::new("check.md"),
        "---\ndescription: Check\nresult_contract: {type: boolean}\n---\nCheck it.",
    )
    .unwrap();
    let call = crate::commands::Prepared::new(&command, &[], None, Vec::new()).unwrap();
    let initial = agent.session.state().context.stack().unwrap();
    let mut rejected = |preamble: &RequestPreamble, tools: &ToolRegistry| {
        let error = call.enter(&mut agent.session, preamble, tools).unwrap_err();
        assert!(error.to_string().contains("scope_finish"), "{error}");
        assert_eq!(agent.session.state().context.stack().unwrap(), initial);
    };
    rejected(&RequestPreamble::default(), &agent.setup.tools);

    let tools = Arc::make_mut(&mut agent.setup.tools);
    tools.unregister(Command::Finish.name()).unwrap();
    tools
        .register(ToolOrigin::Builtin, Arc::new(Command::Finish))
        .unwrap();
    rejected(&agent.setup.preamble, tools);
}

/// Opens a command with the goal `Do <name>.` and a contract titled
/// `<name>-contract`.
fn command(agent: &mut AgentLoop, preamble: &RequestPreamble, name: &str, manuals: &str) {
    command_to(agent, preamble, name, manuals, &format!("Do {name}."));
}

/// Opens such a command with another goal.
pub(super) fn command_to(
    agent: &mut AgentLoop,
    preamble: &RequestPreamble,
    name: &str,
    manuals: &str,
    goal: &str,
) {
    let source = format!(
        "---\ndescription: Work\ncapabilities: [{manuals}]\nresult_contract: {{type: boolean, title: {name}-contract}}\n---\n{goal}"
    );
    let path = std::path::Path::new("work.md");
    let command = verona_commands::command::Command::parse(path, &source).unwrap();
    crate::commands::Prepared::new(&command, &[], None, Vec::new())
        .unwrap()
        .enter(&mut agent.session, preamble, &agent.setup.tools)
        .unwrap();
}

pub(super) fn titled(kind: &str, title: &str) -> Value {
    json!({"type":kind, "title":title})
}

/// How often the next request shows each text.
pub(super) async fn look<const N: usize>(
    agent: &mut AgentLoop,
    p: &ScriptedProvider,
    texts: [&str; N],
) -> [usize; N] {
    agent.submit(&Item::text(Role::User, "Look.")).unwrap();
    p.push(Turn::new().text("Seen."));
    let run = agent.run().await.unwrap();
    assert_eq!(run.invocations.len(), 1);
    let requests = p.canonical_requests();
    let items = serde_json::to_string(&requests.last().unwrap().items).unwrap();
    texts.map(|text| items.matches(text).count())
}

pub(super) async fn retry_top(agent: &mut AgentLoop, p: &ScriptedProvider) {
    let (accepted, text) = call(agent, p, "scope_retry", json!({})).await;
    assert!(accepted, "{text}");
}

pub(super) async fn finish_top(agent: &mut AgentLoop, p: &ScriptedProvider, structured: Value) {
    let before = open(agent).len();
    let args = json!({"structured":structured});
    let (accepted, text) = call(agent, p, "scope_finish", args).await;
    assert!(accepted, "{text}");
    assert_eq!(open(agent).len(), before - 1);
}

#[tokio::test]
async fn each_open_scope_shows_its_manuals_and_contract_once_after_every_rebuild() {
    let (mut agent, p, preamble) = fixture([0, 0]);
    command(&mut agent, &preamble, "outer", "style");
    // The parent already shows `style`.
    command(&mut agent, &preamble, "inner", "style, checks");
    let leaf = json!({"goal":"leaf", "outcome_contract":titled("integer", "leaf-contract")});
    assert!(call(&mut agent, &p, "scope_enter", leaf).await.0);

    let texts = [
        "style-text",
        "checks-text",
        "outer-contract",
        "inner-contract",
        "leaf-contract",
    ];
    for (depth, shown, result) in [
        (3, [1, 1, 1, 1, 1], json!(7)),
        (2, [1, 1, 1, 1, 0], json!(true)),
        (1, [1, 0, 1, 0, 0], json!(true)),
    ] {
        assert_eq!(open(&agent).len(), depth);
        for round in 0..2 {
            compact(&mut agent, &p).await;
            let seen = look(&mut agent, &p, texts).await;
            assert_eq!(seen, shown, "{depth} open, compaction {round}");
            retry_top(&mut agent, &p).await;
            let seen = look(&mut agent, &p, texts).await;
            assert_eq!(seen, shown, "{depth} open, retry {round}");
        }
        finish_top(&mut agent, &p, result).await;
        // The scopes that are still open lose nothing.
        let next = [[1, 1, 1, 1, 0], [1, 0, 1, 0, 0], [0; 5]][3 - depth];
        let seen = look(&mut agent, &p, texts).await;
        assert_eq!(seen, next, "after closing scope {depth}");
    }
    compact(&mut agent, &p).await;
    assert_eq!(look(&mut agent, &p, texts).await, [0; 5]);
}

#[tokio::test]
async fn a_signal_to_an_outer_scope_keeps_what_it_opened_with() {
    let (mut agent, p, preamble) = fixture([0, 0]);
    command(&mut agent, &preamble, "outer", "style");
    let outer = format!("a{}", agent.session().state().context.revisions().count());
    command(&mut agent, &preamble, "inner", "checks");
    compact(&mut agent, &p).await;
    let signal = json!({
        "kind":"premise_invalid", "finding":"stale", "requested_receiver":outer,
    });
    let (accepted, text) = call(&mut agent, &p, "scope_raise", signal).await;
    assert!(accepted, "{text}");
    assert_eq!(open(&agent).len(), 1);
    let texts = [
        "style-text",
        "outer-contract",
        "checks-text",
        "inner-contract",
    ];
    assert_eq!(look(&mut agent, &p, texts).await, [1, 1, 0, 0]);
}

#[tokio::test]
async fn a_retry_shows_the_contract_that_a_revised_goal_brought() {
    let (mut agent, p, _) = fixture([0, 0]);
    let texts = ["first-contract", "second-contract"];
    let enter = json!({"goal":"one", "outcome_contract":titled("boolean", "first-contract")});
    assert!(call(&mut agent, &p, "scope_enter", enter).await.0);
    let handle = format!("a{}", agent.session().state().context.revisions().count());
    // The call that entered the scope stays in view and states the contract.
    retry_top(&mut agent, &p).await;
    assert_eq!(look(&mut agent, &p, texts).await, [1, 0]);

    let revise = json!({"goal":"two", "outcome_contract":titled("integer", "second-contract")});
    let (accepted, text) = call(&mut agent, &p, "scope_succeed", revise).await;
    assert!(accepted, "{text}");
    assert_eq!(look(&mut agent, &p, texts).await, [1, 1]);
    for _ in 0..2 {
        retry_top(&mut agent, &p).await;
        assert_eq!(look(&mut agent, &p, texts).await, [1, 1]);
    }
    for _ in 0..2 {
        compact(&mut agent, &p).await;
        assert_eq!(stated_by(&agent), "scope_succeed");
        assert_eq!(look(&mut agent, &p, texts).await, [0, 1]);
        retry_top(&mut agent, &p).await;
        assert_eq!(look(&mut agent, &p, texts).await, [0, 1]);
    }
    // The contract that is shown is the one that `scope_finish` checks.
    let refused = json!({"structured":true});
    let (accepted, text) = call(&mut agent, &p, "scope_finish", refused).await;
    assert!(!accepted && text.contains("does not meet the scope's contract"));

    // A revised goal without a contract has none to show.
    let revise = json!({"goal":"three"});
    assert!(call(&mut agent, &p, "scope_succeed", revise).await.0);
    retry_top(&mut agent, &p).await;
    assert_eq!(look(&mut agent, &p, texts).await, [0, 0]);
    let done = json!({"narrative":"done"});
    assert!(call(&mut agent, &p, "scope_finish", done).await.0);

    // The first attempt, tried again at the head, has the contract it began with.
    let again = json!({"attempt":handle, "placement":"head"});
    let (accepted, text) = call(&mut agent, &p, "scope_retry", again).await;
    assert!(accepted, "{text}");
    assert_eq!(look(&mut agent, &p, texts).await, [1, 0]);
}

/// The tool whose call `operation` answers.
pub(super) fn called(agent: &AgentLoop, operation: OperationId) -> String {
    let state = agent.session().state();
    let request = state.operations.get(operation).unwrap().request_ref;
    let call: verona_content::block::ToolCallBlock =
        crate::controls::read_object(agent.session(), request).unwrap();
    call.name.into()
}

/// The tool whose call the newest entry, a stated contract, names as a source.
/// The open attempt is its origin.
fn stated_by(agent: &AgentLoop) -> String {
    let state = agent.session().state();
    let entry = state.context.head().unwrap().head().unwrap();
    let EntryBody::Content {
        source_refs,
        origin_attempt_id,
        ..
    } = &entry.body
    else {
        panic!("a message states the contract");
    };
    assert_eq!(origin_attempt_id.as_ref(), open(agent).last());
    let [
        SourceRef::Object { .. },
        SourceRef::Operation { operation_id },
    ] = source_refs[..]
    else {
        panic!("a contract and a call, not {source_refs:?}");
    };
    called(agent, operation_id)
}

/// The transitions that the session committed, oldest first.
pub(super) fn transitions(agent: &AgentLoop) -> Vec<ContextTransition> {
    let s = agent.session();
    let events = s.env().journal.read_events(&s.id(), Seq::ZERO).unwrap();
    events
        .into_iter()
        .filter(|event| event.kind.as_str() == "context.transition_committed")
        .map(|event| serde_json::from_value(event.data).unwrap())
        .collect()
}

/// The tokens of the next request that the last compaction did not count.
pub(super) async fn uncounted(agent: &mut AgentLoop, p: &ScriptedProvider) -> u64 {
    let committed = transitions(agent);
    let rebuild = committed.iter().rfind(|t| t.rebuild.is_some()).unwrap();
    let estimated = rebuild.cost.as_ref().unwrap().tokens_billed_again;
    look(agent, p, []).await;
    let measured = agent.session().state().pressure.unwrap();
    assert_eq!(measured.tier, PressureTier::Fits);
    measured.estimated_tokens - estimated
}

#[tokio::test]
async fn what_the_scopes_show_again_counts_in_the_size_of_the_new_context() {
    let (mut agent, p, preamble) = fixture([3_000, 0]);
    command(&mut agent, &preamble, "outer", "style");
    compact(&mut agent, &p).await;
    let load = transitions(&agent).pop().unwrap();
    let [_goal, contract, manual] = &load.entries[..] else {
        panic!("the load follows the rebuild");
    };
    // A copy names the entry that it shows again.
    for copy in [contract, manual] {
        assert_eq!(copy.base.derived_from.len(), 1);
    }
    // The next request adds a short message and the scope status.
    let added = uncounted(&mut agent, &p).await;
    assert!(added < 200, "{added} tokens were not counted");
    assert_eq!(look(&mut agent, &p, ["style-text"]).await, [1]);
}

#[tokio::test]
async fn a_manual_that_is_too_large_is_left_out_with_a_notice() {
    let (mut agent, p, preamble) = fixture([7_000, 0]);
    command(&mut agent, &preamble, "outer", "style, checks");
    command(&mut agent, &preamble, "inner", "checks");
    let texts = [
        "style-text",
        "Capability style still applies",
        "checks-text",
        "outer-contract",
        "inner-contract",
    ];
    for _ in 0..2 {
        compact(&mut agent, &p).await;
        assert_eq!(look(&mut agent, &p, texts).await, [0, 1, 1, 1, 1]);
        let measured = agent.session().state().pressure.unwrap();
        assert_eq!(measured.tier, PressureTier::Fits);
    }
    finish_top(&mut agent, &p, json!(true)).await;
    assert_eq!(look(&mut agent, &p, texts).await, [0, 1, 1, 1, 0]);
}

#[tokio::test]
async fn a_contract_that_is_too_large_is_left_out_with_a_notice() {
    let (mut agent, p, _) = fixture([0, 0]);
    let mut contract = titled("integer", "large-contract");
    contract["description"] = json!("number ".repeat(5_000));
    let enter = json!({"goal":"one", "outcome_contract":contract});
    assert!(call(&mut agent, &p, "scope_enter", enter).await.0);
    let texts = ["large-contract", "scope_finish still checks the result"];
    compact(&mut agent, &p).await;
    assert_eq!(look(&mut agent, &p, texts).await, [0, 1]);
    finish_top(&mut agent, &p, json!(3)).await;
}

#[tokio::test]
async fn contracts_come_first_and_then_the_manuals_of_inner_scopes() {
    // Each of these fits alone. Two of them do not.
    let texts = ["style-text", "checks-text", "large-contract"];
    let (mut agent, p, preamble) = fixture([4_500, 4_500]);
    command(&mut agent, &preamble, "outer", "style");
    compact(&mut agent, &p).await;
    assert_eq!(look(&mut agent, &p, texts).await, [1, 0, 0]);
    command(&mut agent, &preamble, "inner", "checks");
    compact(&mut agent, &p).await;
    assert_eq!(look(&mut agent, &p, texts).await, [0, 1, 0]);

    let mut contract = titled("integer", "large-contract");
    contract["description"] = json!("number ".repeat(3_000));
    let enter = json!({"goal":"one", "outcome_contract":contract});
    assert!(call(&mut agent, &p, "scope_enter", enter).await.0);
    compact(&mut agent, &p).await;
    assert_eq!(look(&mut agent, &p, texts).await, [0, 0, 1]);
}

#[tokio::test]
async fn what_is_left_out_always_leaves_a_notice() {
    let (mut agent, _, preamble) = fixture([300, 200]);
    command(&mut agent, &preamble, "outer", "style");
    command(&mut agent, &preamble, "inner", "checks");
    let s = agent.session();
    let estimator = HeuristicEstimator::default();
    let fitting =
        |limit| Openings::fitting(s, BaselineTokens::new(limit), &estimator, true).unwrap();
    let whole = |found: &Openings| {
        let manual = |e: &&(_, NewEntry)| matches!(e.1.body, EntryBody::Capability { .. });
        found.entries.iter().filter(manual).count()
    };
    let all = fitting(u64::MAX).tokens.get();
    assert_eq!(whole(&fitting(all)), 2);
    let mut fewest = 2;
    // Down to a limit that has room for no manual, but for each notice.
    for limit in (300..all).rev() {
        let found = fitting(limit);
        assert!(found.tokens.get() <= limit);
        assert_eq!(found.entries.len(), 6, "at most {limit} tokens");
        fewest = fewest.min(whole(&found));
    }
    assert_eq!(fewest, 0);
}

#[tokio::test]
async fn a_session_compacted_before_this_change_resumes_with_what_it_recorded() {
    let (mut agent, p, preamble) = fixture([0, 0]);
    command(&mut agent, &preamble, "outer", "style");
    compact(&mut agent, &p).await;
    let texts = ["Do outer.", "style-text", "outer-contract"];
    let s = agent.session();
    let (env, id) = (s.env().clone(), s.id());
    // Before #1320 and #1352 a compaction ended with the rebuild. Keep that much.
    let mut rows = env.journal.read_events(&id, Seq::ZERO).unwrap();
    let last = rows
        .iter()
        .rposition(|row| row.data.get("rebuild").is_some());
    rows.truncate(last.unwrap() + 1);
    let mut old = env.clone();
    old.journal = Arc::new(SqliteJournal::open_in_memory().unwrap());
    old.journal.append_events(&id, Seq::ZERO, &rows).unwrap();

    let resumed = Session::open(old.clone(), id).unwrap();
    assert_eq!(resumed.state().context.stack().unwrap().len(), 1);
    let mut resumed = AgentLoop::start_with_providers(
        resumed,
        agent.setup.clone(),
        None,
        agent.providers.clone(),
    )
    .unwrap();
    resumed.scheduler.rules = agent.scheduler.rules.clone();
    // Opening it adds nothing to the journal.
    assert_eq!(old.journal.read_events(&id, Seq::ZERO).unwrap(), rows);
    assert_eq!(look(&mut resumed, &p, texts).await, [0, 0, 0]);
    let recorded = p.canonical_requests().pop().unwrap().items;
    assert_eq!(look(&mut agent, &p, texts).await, [1, 1, 1]);
    let current = p.canonical_requests().pop().unwrap().items;
    // The same entries, up to the summary. Then come the new ones.
    assert!(visible(&recorded[2]).contains("Summary of the work so far."));
    assert_eq!(recorded[..3], current[..3]);

    // The next compaction and any retry show them again.
    compact(&mut resumed, &p).await;
    assert_eq!(look(&mut resumed, &p, texts).await, [1, 1, 1]);
}

pub(super) fn visible(item: &verona_provider::request::RequestItem) -> String {
    serde_json::to_string(&item.item).unwrap()
}

#[tokio::test]
async fn a_compaction_follows_what_the_host_loaded_and_removed() {
    fn change(
        agent: &mut AgentLoop,
        manual: ObjectRef,
        action: CapabilityAction,
        retention: Retention,
    ) {
        agent
            .session_mut()
            .change_capability(manual, action, retention, ActorRef::User)
            .unwrap();
    }
    let (mut agent, p, preamble) = fixture([0, 0]);
    let index = preamble.capability_index();
    let [style, checks] = ["style", "checks"].map(|name| index.get(name).unwrap().reference);
    command(&mut agent, &preamble, "outer", "style");
    let outer = open(&agent)[0];
    assert!(
        call(&mut agent, &p, "scope_enter", json!({"goal":"leaf"}))
            .await
            .0
    );
    change(
        &mut agent,
        style,
        CapabilityAction::Remove,
        Retention::Region,
    );
    let anchored = Retention::anchored_to(outer);
    change(&mut agent, checks, CapabilityAction::Add, anchored);

    let texts = ["style-text", "checks-text"];
    for _ in 0..2 {
        compact(&mut agent, &p).await;
        assert_eq!(look(&mut agent, &p, texts).await, [0, 1]);
    }
    // A manual anchored to the outer scope outlives the inner one.
    let done = json!({"narrative":"done"});
    assert!(call(&mut agent, &p, "scope_finish", done).await.0);
    assert_eq!(look(&mut agent, &p, texts).await, [0, 1]);
    // A new attempt starts with what the scope opened with, and no more.
    retry_top(&mut agent, &p).await;
    assert_eq!(look(&mut agent, &p, texts).await, [1, 0]);
    compact(&mut agent, &p).await;
    assert_eq!(look(&mut agent, &p, texts).await, [1, 0]);
}
