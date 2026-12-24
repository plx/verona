//! Reading the full goal of an open scope by its handle (#1363).

use super::goals::{enter_scope, newest, stated};
use super::handles::{call, compact, compacting, open, roles};
use super::openings::{command_to, finish_top, fixture, look, retry_top};
use super::*;
use verona_context::spill::{SpillLimits, SpillPolicy};
use verona_permissions::approval::{
    ApprovalConfig, ApprovalDecision, ApprovalFlow, ApprovalRequest, Approver, ApproverUnavailable,
};
use verona_provider::request::ToolSpec;
use verona_types::{BaselineTokens, Blake3Digest, ByteSize, SpillHandle};

const FULL: &str =
    "Check the first input line by line. It is done when every \"odd\" line is named.";
const BRIEF: &str = "Check one input.";

/// How a text that does not hold the full goal tells the model to read it.
pub(super) fn how(handle: &str) -> String {
    format!("Call scope_succeed with only {{\"attempt\":\"{handle}\"}} to read its full goal.")
}

fn full(handle: &str, goal: &str) -> (bool, String) {
    let text = format!("Attempt {handle} is open. Its full goal:\n{goal}");
    (true, text)
}

fn refused(text: impl Into<String>) -> (bool, String) {
    (false, text.into())
}

pub(super) async fn read(
    agent: &mut AgentLoop,
    p: &ScriptedProvider,
    handle: &str,
) -> (bool, String) {
    call(agent, p, "scope_succeed", json!({"attempt":handle})).await
}

/// Enters a scope with a full goal and a brief.
async fn enter_brief(agent: &mut AgentLoop, p: &ScriptedProvider) -> String {
    enter_scope(agent, p, json!({"goal":FULL, "brief":BRIEF})).await
}

/// How many events of a kind the session holds.
fn events(agent: &AgentLoop, kind: &str) -> usize {
    let s = agent.session();
    let events = s.env().journal.read_events(&s.id(), Seq::ZERO).unwrap();
    events.iter().filter(|e| e.kind.as_str() == kind).count()
}

#[tokio::test]
async fn the_goal_of_each_open_scope_is_read_in_full_before_and_after_compactions() {
    let (mut agent, p, preamble) = fixture([0, 0]);
    command_to(&mut agent, &preamble, "outer", "", "Do outer.");
    let outer = newest(&agent);
    let inner = enter_brief(&mut agent, &p).await;
    for round in 0..3 {
        let before = (open(&agent), events(&agent, "proposal.recorded"));
        for (handle, goal) in [(&outer, "Do outer."), (&inner, FULL)] {
            let answer = read(&mut agent, &p, handle).await;
            assert_eq!(answer, full(handle, goal), "after {round} compactions");
        }
        // The next request holds the answer, and nothing else has changed.
        assert_eq!(look(&mut agent, &p, ["Its full goal:"]).await, [2]);
        let after = (open(&agent), events(&agent, "proposal.recorded"));
        assert_eq!(after, before);
        compact(&mut agent, &p).await;
        assert_eq!(
            look(&mut agent, &p, ["Its full goal:", BRIEF]).await,
            [0, 1]
        );
    }
    let s = agent.session();
    let reopened = Session::open(s.env().clone(), s.id()).unwrap();
    assert_eq!(reopened.state(), s.state());
}

#[tokio::test]
async fn a_revised_goal_is_read_in_its_latest_form() {
    let (mut agent, p, _) = fixture([0, 0]);
    let first = enter_brief(&mut agent, &p).await;
    let revise = json!({"goal":"Check \"every\" input.", "brief":"Check all."});
    let (accepted, text) = call(&mut agent, &p, "scope_succeed", revise).await;
    assert!(accepted, "{text}");
    let second = newest(&agent);
    for _ in 0..2 {
        let answer = read(&mut agent, &p, &second).await;
        assert_eq!(answer, full(&second, "Check \"every\" input."));
        // The handle of the replaced goal does not bring that goal back.
        let answer = read(&mut agent, &p, &first).await;
        let text = format!("Attempt {first} is closed. Open attempts, outermost first: {second}.");
        assert_eq!(answer, refused(text));
        compact(&mut agent, &p).await;
    }
}

#[tokio::test]
async fn only_the_goal_of_an_open_scope_of_this_session_is_read() {
    let (mut agent, p, _) = fixture([0, 0]);
    let outer = enter_scope(&mut agent, &p, json!({"goal":"Read every input."})).await;
    let inner = enter_brief(&mut agent, &p).await;

    // Another session knows none of these handles.
    let (mut other, provider, _) = fixture([0, 0]);
    for handle in [&outer, &inner] {
        let text = format!("Unknown attempt handle {handle}. No attempt is open.");
        assert_eq!(read(&mut other, &provider, handle).await, refused(text));
    }

    finish_top(&mut agent, &p, json!("done")).await;
    for _ in 0..2 {
        let open = format!("Open attempts, outermost first: {outer}.");
        let text = format!("Attempt {inner} is closed. {open}");
        assert_eq!(read(&mut agent, &p, &inner).await, refused(text));
        let text = format!("Unknown attempt handle a99. {open}");
        assert_eq!(read(&mut agent, &p, "a99").await, refused(text));
        compact(&mut agent, &p).await;
    }
    finish_top(&mut agent, &p, json!("done")).await;
    let text = format!("Attempt {outer} is closed. No attempt is open.");
    assert_eq!(read(&mut agent, &p, &outer).await, refused(text));
}

#[tokio::test]
async fn a_retry_that_shows_the_brief_says_how_to_read_the_full_goal() {
    let (mut agent, p, _) = fixture([0, 0]);
    let first = enter_brief(&mut agent, &p).await;
    compact(&mut agent, &p).await;
    retry_top(&mut agent, &p).await;
    let retried = newest(&agent);
    // The compaction's message is gone, and so is the call with the full goal.
    assert_eq!(stated(&mut agent, &p).await, [""; 0]);
    let opened = format!("Opened {retried}. {BRIEF}\n{}", how(&retried));
    let shown = serde_json::to_string(&opened).unwrap();
    let texts = [shown.trim_matches('"'), "line by line"];
    // The request in turn holds the item as JSON.
    assert_eq!(look(&mut agent, &p, texts).await, [1, 0]);
    assert_eq!(read(&mut agent, &p, &retried).await, full(&retried, FULL));
    let text = format!("Attempt {first} is closed. Open attempts, outermost first: {retried}.");
    assert_eq!(read(&mut agent, &p, &first).await, refused(text));

    // A goal without a brief is shown in full.
    let whole = enter_scope(&mut agent, &p, json!({"goal":"Read every input."})).await;
    let (_, text) = call(&mut agent, &p, "scope_retry", json!({"attempt":whole})).await;
    assert_eq!(
        text,
        format!("Opened {}. Read every input.", newest(&agent))
    );
}

#[tokio::test]
async fn a_long_goal_spills_like_any_output_and_holds_no_secret() {
    let (mut agent, p, _) = fixture([0, 0]);
    agent.scheduler.spill = SpillPolicy::new(SpillLimits::new(
        ByteSize::new(600),
        BaselineTokens::new(1_000),
    ));
    agent
        .scheduler
        .secrets
        .add_credential(&Secret::new("hunter2"));
    let goal = format!("{}Use hunter2.{}", "step ".repeat(300), " more".repeat(300));
    let args = json!({"goal":goal, "brief":BRIEF});
    let handle = enter_scope(&mut agent, &p, args).await;
    compact(&mut agent, &p).await;
    p.push(Turn::new().tool_call("read", "scope_succeed", json!({"attempt":handle})));
    let run = agent.run().await.unwrap();
    let stored = recorded(&agent, run.operations[0]);
    let shown = stored["content"][0]["text"].as_str().unwrap();
    assert!(shown.len() <= 600, "{} bytes", shown.len());
    let (_, expected) = full(&handle, &goal.replace("hunter2", "[REDACTED]"));
    assert!(shown.starts_with("Attempt a") && shown.ends_with(" more"));
    // The spilled text is the whole answer, and the usual tool reads it.
    let spilled = SpillHandle::from_digest(Blake3Digest::of(expected.as_bytes()));
    assert!(shown.contains(&spilled.to_string()));
    let hidden = "Use [REDACTED].";
    let args = json!({"handle":spilled, "offset":expected.find(hidden), "length":hidden.len()});
    let (accepted, text) = call(&mut agent, &p, "read_spill", args).await;
    assert_eq!((accepted, text.as_str()), (true, hidden));
}

#[tokio::test]
async fn reading_a_goal_needs_no_approval_and_never_revises_it() {
    use verona_protocol::command::{Control, PermissionMode};
    // No rule allows `scope_succeed` here, and nobody can approve it.
    let (mut agent, p) = compacting();
    let handle = enter_brief(&mut agent, &p).await;
    let before = open(&agent);
    let revise = json!({"goal":"Guess."});
    assert!(
        !call(&mut agent, &p, "scope_succeed", revise.clone())
            .await
            .0
    );
    let only = "Give only attempt to read a goal. Leave attempt out to revise the current goal.";
    let both = json!({"goal":"Guess.", "attempt":handle});
    for mode in [PermissionMode::Default, PermissionMode::Plan] {
        let control = Control::PermissionMode { mode };
        agent.session_mut().set_control(control).unwrap();
        assert_eq!(read(&mut agent, &p, &handle).await, full(&handle, FULL));
        let answer = call(&mut agent, &p, "scope_succeed", both.clone()).await;
        assert_eq!(answer, refused(only));
        let null = json!({"goal":"Guess.", "attempt":null});
        assert!(!call(&mut agent, &p, "scope_succeed", null).await.0);
        assert_eq!(open(&agent), before);
    }
    let control = Control::PermissionMode {
        mode: PermissionMode::Default,
    };
    agent.session_mut().set_control(control).unwrap();

    // Neither a goal nor an attempt is still refused when the tool is allowed.
    let rule = Rule::allow(ToolSelector::name("scope_succeed"));
    agent.scheduler.rules.push(Layer::Session, rule);
    for args in [json!({}), json!({"brief":BRIEF})] {
        let answer = call(&mut agent, &p, "scope_succeed", args).await;
        assert_eq!(answer, refused("Supply the goal as a string."));
    }
    assert_eq!(
        call(&mut agent, &p, "scope_succeed", both).await,
        refused(only)
    );
    assert_eq!(open(&agent), before);

    // A rule that asks or denies covers reading too.
    for restrict in [Rule::ask, Rule::deny] {
        let rule = restrict(ToolSelector::name("scope_succeed"));
        agent.scheduler.rules.push(Layer::Session, rule);
        let (accepted, text) = read(&mut agent, &p, &handle).await;
        assert!(!accepted && !text.contains(FULL), "{text}");
    }
}

/// Fails the test when a person is asked to approve something.
#[derive(Debug)]
struct Unasked;

#[async_trait]
impl Approver for Unasked {
    async fn approve(
        &self,
        request: &ApprovalRequest,
    ) -> Result<ApprovalDecision, ApproverUnavailable> {
        panic!("asked about {request:?}")
    }
}

#[tokio::test]
async fn reading_a_goal_asks_nobody_when_each_scope_change_needs_a_person() {
    let (mut agent, p) = compacting();
    let handle = enter_brief(&mut agent, &p).await;
    let s = agent.session_mut();
    let manual = Payload::ControlChanged(ControlChange::ApprovalMode {
        decision: DecisionKind::LifecycleProposal,
        mode: ApprovalMode::Manual,
    });
    s.commit(vec![EventDraft::new(s.next_id(), ActorRef::User, manual)])
        .unwrap();
    agent.scheduler.approvals =
        ApprovalFlow::interactive(ApprovalConfig::default(), Arc::new(Unasked));
    assert_eq!(read(&mut agent, &p, &handle).await, full(&handle, FULL));
}

/// Starts another session with the setup of `current`, whose epoch declares
/// what `preamble` does.
fn started_with(current: &AgentLoop, preamble: &RequestPreamble) -> AgentLoop {
    let mut s = Session::create(current.session().env().clone()).unwrap();
    s.commit(vec![EventDraft::new(
        s.next_id(),
        ActorRef::User,
        Payload::ControlChanged(ControlChange::ApprovalMode {
            decision: DecisionKind::LifecycleProposal,
            mode: ApprovalMode::AcceptAll,
        }),
    )])
    .unwrap();
    s.start_epoch(preamble).unwrap();
    let settings = roles().load().unwrap();
    let (setup, providers) = (current.setup.clone(), current.providers.clone());
    let mut agent = AgentLoop::start_with_providers(s, setup, Some(&settings), providers).unwrap();
    agent.scheduler.rules = current.scheduler.rules.clone();
    agent
}

#[tokio::test]
async fn an_epoch_that_does_not_offer_it_is_not_told_to_read_a_goal() {
    let (current, p, _) = fixture([0, 0]);
    // The definition that an epoch from before #1363 keeps.
    let mut old = current.setup.preamble.clone();
    for tool in &mut old.base.tools {
        if let ToolSpec::Function {
            name, input_schema, ..
        } = &mut tool.spec
            && name == "scope_succeed"
        {
            let properties = input_schema["properties"].as_object_mut().unwrap();
            assert!(properties.remove("attempt").is_some());
        }
    }
    // A child whose list leaves the tool out.
    let mut restricted = current.setup.preamble.clone();
    restricted.retain_tools(|name| name != "scope_succeed");
    for (preamble, offered) in [
        (&old, false),
        (&restricted, false),
        (&current.setup.preamble, true),
    ] {
        let mut agent = started_with(&current, preamble);
        agent.submit(&Item::text(Role::User, "Start.")).unwrap();
        let handle = enter_brief(&mut agent, &p).await;
        compact(&mut agent, &p).await;
        let [shown] = &stated(&mut agent, &p).await[..] else {
            panic!("one scope is open");
        };
        let brief = format!("Attempt {handle} is still open. Its goal in brief:\n{BRIEF}");
        assert_eq!(*shown == brief, !offered, "{shown}");
        assert_eq!(shown.contains("scope_succeed"), offered, "{shown}");
        let (_, text) = call(&mut agent, &p, "scope_retry", json!({})).await;
        let brief = format!("Opened {}. {BRIEF}", newest(&agent));
        assert_eq!(text == brief, !offered, "{text}");
        assert_eq!(text.contains("scope_succeed"), offered, "{text}");
    }
}
