//! A retry in place of a result that a scope status message follows (#1342),
//! or that a compaction removed (#1378).

use super::goals::{enter_scope, newest};
use super::handles::{call, compact, open};
use super::openings::{command_to, fixture, look, visible};
use super::pressure::start_operation;
use super::*;
use verona_model::entry::ContextEntry;
use verona_model::id::{AttemptId, EntryId};
use verona_model::proposal::ScopeStatus;

const REFUSAL: &str = "would cut away parent work";
const STATUS: &str = "Current scope status.";

/// What follows the last result in the context, besides the messages and the
/// goals that every cut carries.
fn after_result(agent: &AgentLoop) -> Vec<EntryId> {
    let entries = agent.session().state().context.head().unwrap().entries();
    let result = entries
        .iter()
        .rposition(|e| matches!(e.body, EntryBody::ScopeResult { .. }));
    entries[result.unwrap() + 1..]
        .iter()
        .filter(|e| e.base.retention.anchor().is_none())
        .map(|e| e.id())
        .collect()
}

/// The status messages in the context.
fn statuses(agent: &AgentLoop) -> Vec<EntryId> {
    let mut entries = agent.session().state().context.head().unwrap().entries();
    entries.retain(|e| ScopeStatus::of(&e.body).is_some());
    entries.into_iter().map(ContextEntry::id).collect()
}

async fn finish(agent: &mut AgentLoop, p: &ScriptedProvider, narrative: &str) {
    let args = json!({"narrative":narrative});
    let (accepted, text) = call(agent, p, "scope_finish", args).await;
    assert!(accepted, "{text}");
}

fn assert_retries(agent: &AgentLoop, earlier: AttemptId) {
    let s = agent.session();
    let top = *open(agent).last().unwrap();
    assert_eq!(s.state().attempts.get(top).unwrap().retry_of, Some(earlier));
    let replay = Session::open(s.env().clone(), s.id()).unwrap();
    assert_eq!(replay.state(), s.state());
}

#[tokio::test]
async fn a_closed_scope_is_retried_in_place_after_a_compaction() {
    let (mut agent, p, preamble) = fixture([0, 0]);
    command_to(&mut agent, &preamble, "outer", "style", "Do outer.");
    let mut handle = enter_scope(&mut agent, &p, json!({"goal":"Read every input."})).await;
    compact(&mut agent, &p).await;

    for (round, user) in [(0, None), (1, None), (2, Some("Try that once more."))] {
        let closed = open(&agent)[1];
        finish(&mut agent, &p, "The old answer.").await;
        // The new context has no status of the parent before the result, so
        // the next request adds one after it.
        if let Some(text) = user {
            agent.submit(&Item::text(Role::User, text)).unwrap();
        }
        let retry = json!({"attempt":handle});
        let (accepted, text) = call(&mut agent, &p, "scope_retry", retry).await;
        assert!(accepted, "round {round}: {text}");
        let sent = p.canonical_requests().pop().unwrap().items;
        let result = sent
            .iter()
            .rposition(|item| visible(item).contains("The old answer."));
        let follows = sent[result.unwrap() + 1..].iter().map(visible);
        assert_eq!(follows.filter(|text| text.contains(STATUS)).count(), 1);
        handle = newest(&agent);

        assert_eq!(open(&agent).len(), 2);
        assert_retries(&agent, closed);
        // The old status went with the result. The new attempt gets its own,
        // and what the parent shows is still there once.
        assert_eq!(statuses(&agent), []);
        let texts = [
            STATUS,
            "The old answer.",
            "Read every input.",
            "Do outer.",
            "outer-contract",
            "style-text",
            "Try that once more.",
        ];
        let asked = usize::from(user.is_some());
        let seen = look(&mut agent, &p, texts).await;
        assert_eq!(seen, [1, 0, 1, 1, 1, 1, asked], "round {round}");
    }
}

#[tokio::test]
async fn a_retry_in_place_removes_a_status_that_changed_after_the_result() {
    let (mut agent, p, _) = fixture([0, 0]);
    enter_scope(&mut agent, &p, json!({"goal":"Do outer."})).await;
    let handle = enter_scope(&mut agent, &p, json!({"goal":"Read every input."})).await;
    let [parent, closed] = open(&agent)[..] else {
        panic!("two scopes are open");
    };
    finish(&mut agent, &p, "The old answer.").await;
    // No compaction: the parent has a status from before the result, and this
    // makes it out of date.
    let operation = start_operation(&mut agent.session, parent);
    let running = format!("Outstanding operations: {operation}.");
    let retry = json!({"attempt":handle});
    let (accepted, text) = call(&mut agent, &p, "scope_retry", retry).await;
    assert!(accepted, "{text}");
    let texts = [STATUS, running.as_str()];
    let sent = p.canonical_requests().pop().unwrap().items;
    let sent = serde_json::to_string(&sent).unwrap();
    assert_eq!(texts.map(|text| sent.matches(text).count()), [2, 1]);

    // The operation belongs to the parent and not to the new attempt.
    assert_retries(&agent, closed);
    assert_eq!(look(&mut agent, &p, texts).await, [2, 0]);
    // The parent is told again once it goes on.
    finish(&mut agent, &p, "The new answer.").await;
    assert_eq!(look(&mut agent, &p, texts).await, [2, 1]);
}

#[tokio::test]
async fn a_retry_in_place_never_cuts_away_work_next_to_a_status() {
    let (mut agent, p, _) = fixture([0, 0]);
    enter_scope(&mut agent, &p, json!({"goal":"Do outer."})).await;
    let handle = enter_scope(&mut agent, &p, json!({"goal":"Read every input."})).await;
    compact(&mut agent, &p).await;
    let closed = open(&agent)[1];
    finish(&mut agent, &p, "The old answer.").await;
    assert_eq!(statuses(&agent), []);
    p.push(Turn::new().text("I compared both answers."));
    agent.run().await.unwrap();
    // The status and then the work.
    let ids = after_result(&agent);
    assert_eq!(ids.len(), 2);
    assert_eq!(statuses(&agent)[0], ids[0]);

    let retry = json!({"attempt":handle});
    let (accepted, text) = call(&mut agent, &p, "scope_retry", retry.clone()).await;
    assert!(!accepted && text.contains(REFUSAL), "{text}");
    // A newer status after the work changes nothing.
    let parent = open(&agent)[0];
    start_operation(&mut agent.session, parent);
    let (accepted, text) = call(&mut agent, &p, "scope_retry", retry).await;
    assert!(!accepted && text.contains(REFUSAL), "{text}");
    assert_eq!(statuses(&agent).len(), 2);
    let live = agent.session().state().context.head().unwrap().ids();
    assert!(ids.iter().all(|id| live.contains(id)));
    assert_eq!(open(&agent), [parent]);

    let at_head = json!({"attempt":handle, "placement":"head"});
    let (accepted, text) = call(&mut agent, &p, "scope_retry", at_head).await;
    assert!(accepted, "{text}");
    assert_retries(&agent, closed);
}

#[tokio::test]
async fn a_scope_closed_before_a_compaction_is_retried_at_the_head() {
    let (mut agent, p, _) = fixture([0, 0]);
    enter_scope(&mut agent, &p, json!({"goal":"Do outer."})).await;
    let handle = enter_scope(&mut agent, &p, json!({"goal":"Read every input."})).await;
    let closed = open(&agent)[1];
    finish(&mut agent, &p, "The old answer.").await;
    compact(&mut agent, &p).await;
    let parent = open(&agent)[0];

    let by_default = json!({"attempt":handle});
    let (accepted, text) = call(&mut agent, &p, "scope_retry", by_default).await;
    assert!(!accepted);
    assert_eq!(
        text,
        "`Retry` has no result of the earlier attempt to replace; retry at the head"
    );
    assert_eq!(open(&agent), [parent]);

    // What the refusal suggests works.
    let at_head = json!({"attempt":handle, "placement":"head"});
    let (accepted, text) = call(&mut agent, &p, "scope_retry", at_head).await;
    assert!(accepted, "{text}");
    assert_eq!(open(&agent).len(), 2);
    assert_retries(&agent, closed);
}
