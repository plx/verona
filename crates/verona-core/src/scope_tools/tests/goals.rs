//! What a compaction shows again of the goals of the open scopes (#1352).

use super::full_goal::{how, read};
use super::handles::{call, compact, open, roles};
use super::openings::{
    called, command_to, finish_top, fixture, look, retry_top, titled, transitions, uncounted,
};
use super::*;
use crate::checks::{Check, CheckStatus};
use verona_content::block::ContentBlock;
use verona_model::entry::Retention;
use verona_model::id::{ObjectRef, OperationId};
use verona_model::proposal::{Decision, Proposal, ProposalKind, ProposalSurface, Verdict};
use verona_model::refs::SourceRef;
use verona_model::scope::{Declaration, Scope, ScopeDraft};
use verona_model::transition::{Enter, LifecycleDecision, enter};
use verona_types::MediaType;

/// What the next request states about the goals of the open attempts.
pub(super) async fn stated(agent: &mut AgentLoop, p: &ScriptedProvider) -> Vec<String> {
    look(agent, p, []).await;
    let request = p.canonical_requests().pop().unwrap();
    let texts = request
        .items
        .iter()
        .filter_map(|it| match &it.item.content[..] {
            [ContentBlock::Text(block)] => Some(block.text.clone()),
            _ => None,
        });
    texts.filter(|text| text.starts_with("Attempt a")).collect()
}

/// The handle of the attempt that has just opened.
pub(super) fn newest(agent: &AgentLoop) -> String {
    format!("a{}", agent.session().state().context.revisions().count())
}

pub(super) async fn enter_scope(
    agent: &mut AgentLoop,
    p: &ScriptedProvider,
    args: Value,
) -> String {
    let (accepted, text) = call(agent, p, "scope_enter", args).await;
    assert!(accepted, "{text}");
    newest(agent)
}

async fn revise(agent: &mut AgentLoop, p: &ScriptedProvider, goal: &str) -> String {
    let (accepted, text) = call(agent, p, "scope_succeed", json!({"goal":goal})).await;
    assert!(accepted, "{text}");
    newest(agent)
}

fn goal(handle: &str, text: &str) -> String {
    format!("Attempt {handle} is still open. Its goal:\n{text}")
}

fn brief(handle: &str, text: &str) -> String {
    let how = how(handle);
    format!("Attempt {handle} is still open. {how} Its goal in brief:\n{text}")
}

fn too_large(handle: &str) -> String {
    format!(
        "Attempt {handle} is still open. Its goal is too large to show again in this context. The handoff may cover only part of it. {}",
        how(handle)
    )
}

#[tokio::test]
async fn each_open_scope_shows_its_goal_once_after_each_compaction() {
    let (mut agent, p, preamble) = fixture([0, 0]);
    command_to(&mut agent, &preamble, "outer", "", "Do outer.");
    let outer = newest(&agent);
    let middle = enter_scope(&mut agent, &p, json!({"goal":"Read every input."})).await;
    let args = json!({"goal":"Check the first input line by line.", "brief":"Check one input."});
    let inner = enter_scope(&mut agent, &p, args).await;
    assert_eq!(stated(&mut agent, &p).await, [""; 0]);

    let texts = ["Do outer.", "Read every input.", "Check one input."];
    let expected = [
        goal(&outer, texts[0]),
        goal(&middle, texts[1]),
        brief(&inner, texts[2]),
    ];
    let done = json!({"narrative":"done"});
    for (depth, shown, result) in [
        (3, [1, 1, 1], done.clone()),
        (2, [1, 1, 0], done),
        (1, [1, 0, 0], json!({"structured":true})),
    ] {
        for round in 0..2 {
            compact(&mut agent, &p).await;
            let seen = stated(&mut agent, &p).await;
            assert_eq!(seen, expected[..depth], "{depth} open, compaction {round}");
            assert_eq!(look(&mut agent, &p, texts).await, shown);
        }
        let (accepted, text) = call(&mut agent, &p, "scope_finish", result).await;
        assert!(accepted, "{text}");
        // The scopes that are still open lose nothing.
        assert_eq!(stated(&mut agent, &p).await, expected[..depth - 1]);
    }
}

#[tokio::test]
async fn a_revised_goal_is_shown_in_its_latest_form() {
    let (mut agent, p, _) = fixture([0, 0]);
    enter_scope(&mut agent, &p, json!({"goal":"First goal."})).await;
    let texts = ["First goal.", "Second goal.", "Third goal."];
    let second = revise(&mut agent, &p, texts[1]).await;
    for _ in 0..2 {
        compact(&mut agent, &p).await;
        assert_eq!(stated(&mut agent, &p).await, [goal(&second, texts[1])]);
        assert_eq!(look(&mut agent, &p, texts).await, [0, 1, 0]);
    }
    let third = revise(&mut agent, &p, texts[2]).await;
    for _ in 0..2 {
        compact(&mut agent, &p).await;
        assert_eq!(stated(&mut agent, &p).await, [goal(&third, texts[2])]);
        assert_eq!(look(&mut agent, &p, texts).await, [0, 0, 1]);
    }
}

#[tokio::test]
async fn a_retry_after_a_compaction_does_not_state_the_goal_twice() {
    let (mut agent, p, preamble) = fixture([0, 0]);
    command_to(&mut agent, &preamble, "outer", "", "Do outer.");
    let outer = goal(&newest(&agent), "Do outer.");
    enter_scope(&mut agent, &p, json!({"goal":"Read every input."})).await;
    for _ in 0..2 {
        compact(&mut agent, &p).await;
        retry_top(&mut agent, &p).await;
        let retried = newest(&agent);
        // The retry's own opening states the goal of the new attempt.
        assert_eq!(stated(&mut agent, &p).await, [outer.as_str()]);
        let texts = ["Do outer.", "Read every input."];
        assert_eq!(look(&mut agent, &p, texts).await, [1, 1]);
        compact(&mut agent, &p).await;
        let inner = goal(&retried, "Read every input.");
        assert_eq!(stated(&mut agent, &p).await, [outer.clone(), inner]);
    }
}

#[tokio::test]
async fn the_handle_that_a_command_scope_shows_takes_a_signal() {
    let (mut agent, p, preamble) = fixture([0, 0]);
    command_to(&mut agent, &preamble, "outer", "", "Do outer.");
    enter_scope(&mut agent, &p, json!({"goal":"Read every input."})).await;
    enter_scope(&mut agent, &p, json!({"goal":"Check one input."})).await;
    compact(&mut agent, &p).await;
    let shown = stated(&mut agent, &p).await;
    let handle = shown[0].split(' ').nth(1).unwrap();
    let receiver = open(&agent)[0];
    let signal = json!({
        "kind":"premise_invalid", "finding":"stale", "requested_receiver":handle,
    });
    let (accepted, text) = call(&mut agent, &p, "scope_raise", signal).await;
    assert!(accepted, "{text}");
    assert_eq!(open(&agent), [receiver]);
    assert_eq!(stated(&mut agent, &p).await, shown[..1]);
}

#[tokio::test]
async fn goals_come_before_contracts_and_the_goals_of_inner_scopes_first() {
    // Each of these fits alone. Two of them do not.
    let long = |text: &str| format!("{}{text}", "step ".repeat(4_500));
    let (mut agent, p, preamble) = fixture([4_500, 0]);
    let first = long("Do outer.");
    command_to(&mut agent, &preamble, "outer", "style", &first);
    let outer = newest(&agent);
    let notices = [
        "Capability style still applies",
        "scope_finish still checks the result",
    ];
    compact(&mut agent, &p).await;
    assert_eq!(stated(&mut agent, &p).await, [goal(&outer, &first)]);
    assert_eq!(look(&mut agent, &p, notices).await, [1, 0]);

    let mut contract = titled("integer", "large-contract");
    contract["description"] = json!("number ".repeat(3_000));
    let args = json!({"goal":"Count.", "outcome_contract":contract});
    let inner = enter_scope(&mut agent, &p, args).await;
    let expected = [goal(&outer, &first), goal(&inner, "Count.")];
    compact(&mut agent, &p).await;
    assert_eq!(stated(&mut agent, &p).await, expected);
    assert_eq!(look(&mut agent, &p, notices).await, [1, 1]);
    finish_top(&mut agent, &p, json!(3)).await;

    let second = long("Do inner.");
    command_to(&mut agent, &preamble, "inner", "", &second);
    let expected = [too_large(&outer), goal(&newest(&agent), &second)];
    compact(&mut agent, &p).await;
    assert_eq!(stated(&mut agent, &p).await, expected);
}

#[tokio::test]
async fn a_goal_that_is_too_large_is_left_out_with_a_notice() {
    let (mut agent, p, preamble) = fixture([0, 0]);
    let large = format!("{}Do outer.", "step ".repeat(7_000));
    command_to(&mut agent, &preamble, "outer", "style", &large);
    let outer = newest(&agent);
    for _ in 0..2 {
        compact(&mut agent, &p).await;
        assert_eq!(stated(&mut agent, &p).await, [too_large(&outer)]);
        let texts = ["Do outer.", "outer-contract", "style-text"];
        assert_eq!(look(&mut agent, &p, texts).await, [0, 1, 1]);
        let (accepted, full) = read(&mut agent, &p, &outer).await;
        assert!(accepted && full.ends_with("Do outer."));
    }
    finish_top(&mut agent, &p, json!(true)).await;
    assert_eq!(stated(&mut agent, &p).await, [""; 0]);
}

#[tokio::test]
async fn a_goal_counts_in_the_size_of_the_new_context() {
    let (mut agent, p, preamble) = fixture([0, 0]);
    let long = format!("{}Do outer.", "step ".repeat(3_000));
    command_to(&mut agent, &preamble, "outer", "", &long);
    compact(&mut agent, &p).await;
    // The next request adds a short message and the scope status.
    let added = uncounted(&mut agent, &p).await;
    assert!(added < 200, "{added} tokens were not counted");
    assert_eq!(look(&mut agent, &p, ["Do outer."]).await, [1]);
}

/// Opens a scope as a host that commits its own transition does, with the goal
/// in `goal_ref` and no message that states it.
fn host_scope(agent: &mut AgentLoop, goal_ref: ObjectRef) {
    let s = agent.session_mut();
    let id = s.next_id();
    let at = s.event_ref(id);
    let proposal = Proposal {
        id: s.next_id(),
        kind: ProposalKind::Enter,
        proposed_by: ActorRef::User,
        surface: ProposalSurface::Host,
        attempt_id: None,
        body_ref: goal_ref,
        informed_by: None,
        defined_by: at,
    };
    let verdict = Verdict {
        proposal_id: proposal.id,
        mode: ApprovalMode::AcceptAll,
        decided_by: ActorRef::User,
        policy_id: verona_context::compaction::policy(),
        decision: Decision::Accept,
        reason_ref: None,
        defined_by: at,
    };
    let command = Enter {
        expected_head: s.state().head_revision_id,
        revision_id: s.next_id(),
        scope: Scope::new(ScopeDraft {
            id: s.next_id(),
            goal_ref,
            goal_brief_ref: None,
            outcome_contract_ref: None,
            signal_hints: Vec::new(),
            goal_authority: ActorRef::User,
            declared: Declaration::Upfront,
            revises: None,
            template_ref: None,
            defined_by: at,
        }),
        attempt_id: s.next_id(),
        marker_id: s.next_id(),
        initial: Vec::new(),
        decision: LifecycleDecision::Embedded {
            proposal: Box::new(proposal),
            verdict: Box::new(verdict),
        },
        trigger: None,
        defined_by: at,
    };
    let tx = Payload::ContextTransitionCommitted(Box::new(enter(s.state(), command).unwrap()));
    s.commit(vec![EventDraft::new(id, ActorRef::User, tx)])
        .unwrap();
}

#[tokio::test]
async fn a_goal_that_a_host_stored_as_plain_text_is_shown_as_it_is() {
    let quoted = "\"Sort the inbox.\"";
    for (media_type, stored, text) in [
        (
            MediaType::TEXT_UTF8,
            "Sort the \"inbox\".",
            "Sort the \"inbox\".",
        ),
        // This one also reads as a JSON string, which the last one is.
        (MediaType::TEXT_UTF8, quoted, quoted),
        (MediaType::JSON, quoted, "Sort the inbox."),
    ] {
        let (mut agent, p, _) = fixture([0, 0]);
        let stored = agent.session().put(&media_type, stored.as_bytes());
        host_scope(&mut agent, stored.unwrap());
        let handle = newest(&agent);
        compact(&mut agent, &p).await;
        assert_eq!(stated(&mut agent, &p).await, [goal(&handle, text)]);
        let (_, full) = read(&mut agent, &p, &handle).await;
        assert_eq!(full.split_once('\n').unwrap().1, text);
        let (accepted, opened) = call(&mut agent, &p, "scope_retry", json!({})).await;
        assert!(accepted);
        assert_eq!(opened, format!("Opened {}. {text}", newest(&agent)));
    }
}

#[tokio::test]
async fn a_goal_whose_bytes_were_stored_before_as_plain_text_is_still_decoded() {
    let (mut agent, p, _) = fixture([0, 0]);
    let text = "Sort the \"inbox\".";
    let bytes = serde_json::to_vec(text).unwrap();
    agent.session().put(&MediaType::TEXT_UTF8, &bytes).unwrap();
    let handle = enter_scope(&mut agent, &p, json!({"goal":text})).await;
    compact(&mut agent, &p).await;
    assert_eq!(stated(&mut agent, &p).await, [goal(&handle, text)]);
}

#[tokio::test]
async fn a_repair_scope_shows_its_brief_and_names_the_check_that_failed() {
    let (mut agent, p, _) = fixture([0, 0]);
    let outer = enter_scope(&mut agent, &p, json!({"goal":"Read every input."})).await;
    let config = roles().flags(["checks.after_edit=test -f marker"]).load();
    agent.session_mut().apply_config(&config.unwrap()).unwrap();
    let s = agent.session();
    let check = Check::after_round(s, true, None).unwrap().unwrap();
    let operation: OperationId = s.next_id();
    let events = check.after_result(
        s,
        s.state(),
        operation,
        s.event_ref(s.next_id()),
        &ToolResult::error("no marker"),
        CheckStatus::Known { exit: Some(1) },
    );
    let events = events.unwrap();
    agent.session_mut().commit(events).unwrap();
    let repair = newest(&agent);
    let expected = [
        goal(&outer, "Read every input."),
        brief(&repair, "Repair the failed check: test -f marker"),
    ];
    for _ in 0..2 {
        compact(&mut agent, &p).await;
        let load = transitions(&agent).pop().unwrap();
        let EntryBody::Content { source_refs, .. } = &load.entries[1].body else {
            panic!("a message states the goal");
        };
        let failed = SourceRef::Operation {
            operation_id: operation,
        };
        assert_eq!(source_refs[1..], [failed]);
        assert_eq!(stated(&mut agent, &p).await, expected);
        // The full goal also holds the output of the check.
        let (accepted, full) = read(&mut agent, &p, &repair).await;
        assert!(accepted && full.contains("no marker"), "{full}");
    }
}

#[tokio::test]
async fn a_stated_goal_names_where_it_came_from_and_is_anchored_to_its_attempt() {
    let (mut agent, p, preamble) = fixture([0, 0]);
    command_to(&mut agent, &preamble, "outer", "", "Do outer.");
    enter_scope(&mut agent, &p, json!({"goal":"First goal."})).await;
    revise(&mut agent, &p, "Second goal.").await;
    for _ in 0..2 {
        compact(&mut agent, &p).await;
        let load = transitions(&agent).pop().unwrap();
        let [outer, _contract, inner] = &load.entries[..] else {
            panic!("two goals and the contract of the command");
        };
        let state = agent.session().state();
        for (entry, attempt) in [outer, inner].into_iter().zip(open(&agent)) {
            assert_eq!(entry.base.retention, Retention::anchored_to(attempt));
            let EntryBody::Content {
                source_refs,
                origin_attempt_id,
                ..
            } = &entry.body
            else {
                panic!("a message states the goal");
            };
            assert_eq!(*origin_attempt_id, Some(attempt));
            let scope = state.attempts.get(attempt).unwrap().scope_id;
            let scope = state.scopes.get(scope).unwrap();
            let object = scope.goal_ref();
            assert_eq!(source_refs[0], SourceRef::Object { object });
            // The command's definition, or the call that set the goal last.
            match (scope.goal_authority(), &source_refs[1..]) {
                (ActorRef::Command { template_ref }, [SourceRef::Object { object }]) => {
                    assert_eq!(object, template_ref);
                }
                (ActorRef::Model { .. }, [SourceRef::Operation { operation_id }]) => {
                    assert_eq!(called(&agent, *operation_id), "scope_succeed");
                }
                other => panic!("the goal and where it came from, not {other:?}"),
            }
        }
    }
}

#[tokio::test]
async fn a_new_try_at_a_folded_goal_names_the_call_that_opened_it() {
    let (mut agent, p, _) = fixture([0, 0]);
    let rule = Rule::allow(ToolSelector::name("scope_fold"));
    agent.scheduler.rules.push(Layer::Session, rule);
    look(&mut agent, &p, []).await;
    let (_, offers) = call(&mut agent, &p, "scope_fold", json!({})).await;
    let (cut, _) = offers.split_once(' ').unwrap();
    let args = json!({"cut":cut, "goal":"Look around.", "narrative":"seen"});
    let (accepted, text) = call(&mut agent, &p, "scope_fold", args).await;
    assert!(accepted, "{text}");
    let args = json!({"attempt":newest(&agent), "placement":"head"});
    let (accepted, text) = call(&mut agent, &p, "scope_retry", args).await;
    assert!(accepted, "{text}");
    let handle = newest(&agent);
    compact(&mut agent, &p).await;
    // The fold never opened, so no message of its own states the goal.
    let load = transitions(&agent).pop().unwrap();
    let EntryBody::Content { source_refs, .. } = &load.entries[0].body else {
        panic!("a message states the goal");
    };
    let [_, SourceRef::Operation { operation_id }] = source_refs[..] else {
        panic!("the goal and a call, not {source_refs:?}");
    };
    assert_eq!(called(&agent, operation_id), "scope_retry");
    assert_eq!(
        stated(&mut agent, &p).await,
        [goal(&handle, "Look around.")]
    );
}
