//! A correction of the estimate does not outlive the content that caused it
//! (#1394).

use serde_json::json;
use verona_permissions::rule::{Layer, Rule, ToolSelector};
use verona_types::BaselineTokens;

use super::omitted::{answer, rebilled, reconciled, session_with_limit};
use super::*;
use crate::prepare::RequestCosts;

/// The most input that Claude accepts in [`Compacted`].
const LIMIT: u64 = 60_000;

const SUMMARY: &str = "The forecast is known.";

/// Sends `message` as the user, and returns the invocations that it takes.
async fn send(agent: &mut AgentLoop, message: &str) -> Vec<InvocationId> {
    agent.submit(&Item::text(Role::User, message)).unwrap();
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    outcome.invocations
}

/// Claude's count of one message of text.
fn offline(text: &str) -> BaselineTokens {
    let estimator = EstimatorRegistry::default()
        .estimator_for(&verona_types::ANTHROPIC_ADAPTER, "claude-opus-4-8");
    RequestCosts::item_tokens(&Item::text(Role::User, text), estimator.as_ref())
}

/// An answer that is so long that the request after it needs a compaction.
fn long_answer(reported: u64) -> Turn {
    Turn::new().text("a ".repeat(60_000)).tokens(reported, 5)
}

/// A session after a compaction.
struct Compacted {
    agent: AgentLoop,
    /// The last request before the compaction.
    before: InvocationId,
    /// The first request after it.
    after: InvocationId,
}

impl Compacted {
    /// The user starts with `message` and gets `first` and then a long answer.
    /// The compaction removes both answers. For the last request before it, the
    /// provider reports `reported` input tokens.
    async fn new(message: &str, first: Turn, reported: u64) -> Self {
        let turns = vec![
            first.tokens(900, 40),
            long_answer(reported),
            Turn::new().text(SUMMARY).tokens(100, 5),
            Turn::new().text("Done.").tokens(200, 5),
        ];
        let mut agent = session_with_limit(LIMIT, turns, vec![], |setup| setup);
        assert_eq!(send(&mut agent, message).await.len(), 1);
        let [before] = send(&mut agent, "Go on.").await[..] else {
            panic!("expected one invocation");
        };
        let [_, after] = send(&mut agent, "Go on.").await[..] else {
            panic!("expected a summary and an answer");
        };
        // The compaction records what the next request then counts.
        let estimated = reconciled(&agent, after).prediction.estimated;
        assert_eq!(rebilled(&agent), [estimated.get()]);
        Self {
            agent,
            before,
            after,
        }
    }

    fn requests(&self) -> [Reconciliation; 2] {
        [self.before, self.after].map(|id| reconciled(&self.agent, id))
    }
}

#[tokio::test]
async fn a_compaction_that_removes_a_search_removes_its_correction() {
    let searched = answer(Some("anthropic"));
    let session = Compacted::new("Go on.", searched, 9_000).await;
    let [before, after] = session.requests();
    // The search counts several times too high offline.
    assert!(before.prediction.baseline > BaselineTokens::new(40_000));
    let after = after.prediction;
    assert!(after.baseline < BaselineTokens::new(200), "{after:?}");
    assert_eq!(after.estimated, after.baseline.as_uncalibrated_billed());
}

#[tokio::test]
async fn an_overhead_still_applies_after_a_compaction() {
    let session = Compacted::new("Go on.", answer(None), 3_000).await;
    let [before, after] = session.requests();
    let overhead = before
        .reported
        .saturating_sub(before.prediction.baseline.as_marginal_billed());
    assert!(overhead > BilledTokens::new(2_000), "{overhead}");
    let after = after.prediction;
    let expected = after.baseline.as_marginal_billed().saturating_add(overhead);
    assert_eq!(after.estimated, expected);
}

#[tokio::test]
async fn a_message_that_a_compaction_copies_keeps_its_correction() {
    let message = "a ".repeat(40_000);
    let session = Compacted::new(&message, answer(None), 15_000).await;
    let [before, after] = session.requests();
    let after = after.prediction;
    assert!(after.baseline > BaselineTokens::new(40_000), "{after:?}");
    // The summary and the last message are new to the provider. The copies of
    // the two earlier messages cost no more than it reported for them and the
    // first answer.
    let added = offline(&format!("Conversation handoff:\n{SUMMARY}"))
        .saturating_add(offline("Go on."))
        .as_marginal_billed();
    assert_eq!(after.estimated, before.reported.saturating_add(added));
}

#[tokio::test]
async fn an_entry_that_was_sent_once_is_kept_once() {
    let session = Compacted::new("Go on.", answer(None), 3_000).await;
    let state = session.agent.session().state();
    let copy = state.context.head().unwrap().entries()[0];
    let [original] = copy.base.derived_from[..] else {
        panic!("expected a copy: {copy:?}");
    };
    let input = &state.invocations.get(session.before).unwrap().input;
    let mut sent = SentEntries::of(input);
    assert!(sent.take(copy.id(), state));
    assert!(!sent.take(original.entry_id, state));
}

#[tokio::test]
async fn a_summary_does_not_take_the_correction_of_an_earlier_one() {
    let summary = || Turn::new().text(SUMMARY).tokens(1_000, 5);
    let turns = vec![
        long_answer(900),
        summary(),
        long_answer(900),
        summary(),
        Turn::new().text("Done.").tokens(900, 5),
    ];
    let mut agent = session_with_limit(LIMIT, turns, vec![], |setup| setup);
    send(&mut agent, "Go on.").await;
    let mut preambles = BTreeSet::new();
    for _ in 0..2 {
        let [summary, _] = send(&mut agent, "Go on.").await[..] else {
            panic!("expected a summary and an answer");
        };
        // Each holds a long excerpt of another answer.
        let summary = reconciled(&agent, summary).prediction;
        assert!(summary.baseline > BaselineTokens::new(30_000));
        assert_eq!(summary.estimated, summary.baseline.as_uncalibrated_billed());
        preambles.insert(*summary.preamble_override.unwrap().as_digest());
    }
    // So the first one is a sample for the second.
    assert_eq!(preambles.len(), 1);
}

/// A session that searches, either before it opens a scope or in the scope,
/// and then closes the scope. That cuts what the scope held. Returns the last
/// request before the cut and the first one after it.
async fn scope_closed(searched_in_scope: bool) -> [Reconciliation; 2] {
    let call = |name, input| Turn::new().tool_call(name, name, input);
    let search = answer(Some("anthropic")).tokens(1_000, 40);
    let enter = call("scope_enter", json!({"goal":"Check the forecast"})).tokens(1_000, 5);
    let finish = call("scope_finish", json!({"narrative":"Verified"})).tokens(9_000, 5);
    let done = Turn::new().text("Done.").tokens(9_000, 5);
    let turns = if searched_in_scope {
        vec![enter, search, finish, done]
    } else {
        vec![search, enter, finish, done]
    };
    let mut agent = session_with_limit(300_000, turns, vec![], |setup| {
        setup.with_scope_tools().unwrap()
    });
    for name in ["scope_enter", "scope_finish"] {
        let allow = Rule::allow(ToolSelector::name(name));
        agent.scheduler.rules.push(Layer::Session, allow);
    }
    let mut invocations = send(&mut agent, "Go on.").await;
    invocations.extend(send(&mut agent, "Go on.").await);
    let [_, _, before, after] = invocations[..] else {
        panic!("expected four invocations: {invocations:?}");
    };
    [before, after].map(|id| reconciled(&agent, id))
}

#[tokio::test]
async fn a_cut_removes_only_the_correction_for_what_it_removed() {
    let [before, after] = scope_closed(true).await;
    assert!(before.prediction.baseline > BaselineTokens::new(40_000));
    let after = after.prediction;
    assert!(after.baseline < BaselineTokens::new(3_000), "{after:?}");
    assert_eq!(after.estimated, after.baseline.as_uncalibrated_billed());

    // The search is still there, so the estimate does not jump to the offline
    // count. That could start a compaction that is not needed.
    let [before, after] = scope_closed(false).await;
    let after = after.prediction;
    assert!(after.baseline > BaselineTokens::new(40_000), "{after:?}");
    let added = after.estimated.saturating_sub(before.reported);
    assert!(
        added > BilledTokens::ZERO && added < BilledTokens::new(200),
        "{after:?}"
    );
}
