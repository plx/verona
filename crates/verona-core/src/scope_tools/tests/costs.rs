//! Costs observed at the engine's scope tools and in the journal (#654).
use super::*;
use crate::prepare::{RequestCosts, entry_of};
use verona_content::block::{ContentBlock, ProviderBinding, ReasoningBlock};
use verona_model::policy::TransitionCost;
use verona_model::refs::EntryRef;
use verona_model::transition::{ContextTransition, TransitionClass};
use verona_provider::adapter::Capabilities;
use verona_provider::request::RequestItem;
use verona_tokens::heuristic::HeuristicEstimator;

pub(super) fn saved(s: &Session) -> Vec<TransitionCost> {
    let reopened = Session::open(s.env().clone(), s.id()).unwrap();
    assert_eq!(s.state(), reopened.state());
    reopened
        .env()
        .journal
        .read_events(&s.id(), Seq::ZERO)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind.as_str() == "context.transition_committed")
        .filter_map(|e| {
            let tx: ContextTransition = serde_json::from_value(e.data).unwrap();
            match tx.class {
                TransitionClass::CutAndExtend => {
                    Some(tx.cost.expect("accepted cut must record its estimate"))
                }
                TransitionClass::Extend => {
                    assert!(tx.cost.is_none());
                    None
                }
                TransitionClass::Rebuild => panic!("unexpected rebuild in scope fixture"),
            }
        })
        .collect()
}

fn uncached() -> Script {
    Script::new().capabilities(Capabilities {
        reasoning: true,
        ..Capabilities::default()
    })
}

#[tokio::test]
async fn no_cache_breakpoints_or_copies_records_an_explicit_zero() {
    let (mut agent, provider) = engine(
        uncached()
            .turn(Turn::new().tool_call(
                "enter",
                "scope_enter",
                json!({"goal":"Inspect the result"}),
            ))
            .turn(Turn::new().tool_call("exit", "scope_finish", json!({"narrative":"Verified"})))
            .turn(Turn::new().text("done")),
        ApprovalMode::AcceptAll,
    );
    agent.run().await.unwrap();
    provider.assert_finished();
    assert_eq!(saved(agent.session()), [TransitionCost::default()]);
}

fn signed(text: &str) -> ReasoningBlock {
    ReasoningBlock {
        text: text.to_owned(),
        signature: Some("signed".into()),
        binding: Some(ProviderBinding::provider("scripted")),
        ..ReasoningBlock::default()
    }
}

#[tokio::test]
async fn finish_bills_carried_corrections_and_only_drops_originals_beyond_the_cut() {
    let (mut agent, provider) = one_turn(
        uncached()
            .turn(Turn::new().block(signed("retained")).tool_call(
                "outer",
                "scope_enter",
                json!({"goal":"Inspect the result"}),
            ))
            .turn(Turn::new().tool_call("inner", "scope_enter", json!({"goal":"Check one step"})))
            .turn(Turn::new().block(signed("discarded")).tool_call(
                "inspect",
                "lookup",
                json!({"text":"log"}),
            ))
            .turn(Turn::new().tool_call(
                "finish",
                "scope_finish",
                json!({"narrative":"Step correct"}),
            ))
            .turn(Turn::new().tool_call("done", "scope_finish", json!({"narrative":"Verified"})))
            .turn(Turn::new().text("done")),
    );
    for _ in 0..3 {
        agent.run().await.unwrap();
    }
    let correction = Item::text(Role::User, "Keep the tests unchanged.");
    agent.submit(&correction).unwrap();
    for _ in 0..3 {
        agent.run().await.unwrap();
    }
    provider.assert_finished();
    let requests = provider.canonical_requests();
    let before = &requests[3];
    let removed = before
        .items
        .iter()
        .find(|i| {
            i.item
                .tool_calls()
                .any(|call| call.id.as_str() == "inspect")
        })
        .unwrap();
    assert!(
        removed
            .item
            .content
            .iter()
            .any(ContentBlock::is_provider_bound)
    );
    let entry_id = entry_of(&removed.source).unwrap();
    let s = agent.session();
    let tokens = RequestCosts::item_tokens(&correction, &HeuristicEstimator::default()).get();
    assert!(tokens > 0);
    assert_eq!(
        saved(s),
        [
            TransitionCost {
                tokens_billed_again: tokens,
                bound_content_dropped: vec![EntryRef {
                    session_id: s.id(),
                    entry_id
                }]
            },
            TransitionCost {
                tokens_billed_again: tokens,
                bound_content_dropped: vec![]
            },
        ]
    );
    for request in &requests[4..] {
        assert!(request.items.iter().any(|i| i.item == correction));
        let items = serde_json::to_string(&request.items).unwrap();
        assert!(items.contains("retained"));
        assert!(!items.contains("discarded"));
    }
}

// Independent oracle over the two requests captured by the provider. These
// fixtures contain no bound blocks in the retained portion.
fn retained_items<'a>(
    before: &'a [RequestItem],
    after: &[RequestItem],
) -> (&'a [RequestItem], u64) {
    let shared = before
        .iter()
        .zip(after)
        .take_while(|(a, b)| a.source == b.source)
        .count();
    assert!(
        shared > 0
            && before[shared..]
                .iter()
                .any(|i| i.cache_breakpoint.is_some())
    );
    let retained = &before[..shared];
    let protected = retained
        .iter()
        .rposition(|i| i.cache_breakpoint.is_some())
        .map_or(0, |last| last + 1);
    let expected = retained[protected..]
        .iter()
        .map(|i| RequestCosts::item_tokens(&i.item, &HeuristicEstimator::default()).get())
        .sum::<u64>();
    (retained, expected)
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(16))]
    #[test]
    fn only_the_retained_suffix_after_the_last_surviving_mark_is_billed_again(
        goal in "[a-zA-Z ]{1,90}", hidden in "[a-zA-Z ]{1,120}"
    ) {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap().block_on(async {
            // Two slots cover the preamble and the soon-to-disappear tail.
            // More slots protect part or all of the retained prefix.
            for limit in [2, 3, 4] {
                let script = Script::new().capabilities(Capabilities {
                    prompt_caching: true, max_cache_breakpoints: Some(limit), ..Capabilities::default()
                }).turn(Turn::new().tool_call("enter", "scope_enter", json!({"goal":format!("Inspect {goal}")})))
                    .turn(Turn::new().tool_call("work", "lookup", json!({"text":hidden})))
                    .turn(Turn::new().tool_call("exit", "scope_finish", json!({"narrative":"Verified"})))
                    .turn(Turn::new().text("done"));
                let (mut agent, provider) = engine(script, ApprovalMode::AcceptAll);
                agent.run().await.unwrap();
                provider.assert_finished();
                let requests = provider.canonical_requests();
                let (_, expected) = retained_items(&requests[2].items, &requests[3].items);
                if limit == 2 { assert!(expected > 0); }
                if limit == 4 { assert_eq!(expected, 0); }
                assert_eq!(saved(agent.session()), [TransitionCost {
                    tokens_billed_again: expected, bound_content_dropped: vec![],
                }]);
            }
        });
    }
}

#[tokio::test]
async fn only_selected_native_trace_items_are_billed_without_their_bound_reasoning() {
    for rung in ["result", "trace"] {
        let (mut agent, provider) = one_turn(
            uncached()
                .turn(Turn::new().block(signed("private work")).tool_call(
                    "lookup",
                    "lookup",
                    json!({"text":"log"}),
                ))
                .turn(Turn::new().tool_call("options", "scope_fold", json!({}))),
        );
        agent.run().await.unwrap();
        let run = agent.run().await.unwrap();
        let receipt = recorded(&agent, run.operations[0]);
        let cut = &receipt["structured"]["scope_cut_offers"][0]["handle"];
        provider.push(Turn::new().tool_call(
            "choose",
            "scope_fold",
            json!({
                "cut":cut, "goal":"Find the report", "narrative":"Verified",
                "rung":rung, "trace_calls":["lookup"]
            }),
        ));
        let run = agent.run().await.unwrap();
        let result = recorded(&agent, run.operations[0]);
        assert_ne!(result["is_error"], true, "{result}");
        provider.push(Turn::new().text("Done."));
        agent.run().await.unwrap();
        let requests = provider.canonical_requests();
        let call = requests[2]
            .items
            .iter()
            .find(|i| i.item.tool_calls().any(|c| c.id.as_str() == "lookup"))
            .unwrap();
        let mut copied = 0;
        let mut tokens = 0;
        for i in &requests[3].items {
            if i.item.tool_calls().any(|c| c.id.as_str() == "lookup")
                || i.item
                    .tool_results()
                    .any(|r| r.call_id.as_str() == "lookup")
            {
                assert_eq!(i.provenance, verona_provider::request::Provenance::Copy);
                copied += 1;
                let mut visible = i.item.clone();
                visible.content.retain(|b| !b.is_provider_bound());
                tokens += RequestCosts::item_tokens(&visible, &HeuristicEstimator::default()).get();
            }
        }
        assert_eq!(copied, if rung == "trace" { 2 } else { 0 });
        assert_eq!(
            saved(agent.session()),
            [TransitionCost {
                tokens_billed_again: tokens,
                bound_content_dropped: vec![EntryRef {
                    session_id: agent.session().id(),
                    entry_id: entry_of(&call.source).unwrap(),
                }],
            }]
        );
    }
}

#[tokio::test]
async fn a_retained_native_trace_loses_cache_coverage_at_its_live_placement() {
    for limit in [2, 4] {
        let script = Script::new()
            .capabilities(Capabilities {
                prompt_caching: true,
                max_cache_breakpoints: Some(limit),
                ..Capabilities::default()
            })
            .turn(Turn::new().tool_call("lookup", "lookup", json!({"text":"retained record"})))
            .turn(Turn::new().tool_call("options", "scope_fold", json!({})));
        let (mut agent, provider) = one_turn(script);
        agent.run().await.unwrap();
        let run = agent.run().await.unwrap();
        let receipt = recorded(&agent, run.operations[0]);
        let cut = &receipt["structured"]["scope_cut_offers"][0]["handle"];
        provider.push(Turn::new().tool_call("choose", "scope_fold", json!({
            "cut":cut, "goal":"Save the record", "rung":"trace", "trace_calls":["lookup"], "narrative":"Verified"
        })));
        provider.push(Turn::new().tool_call(
            "enter",
            "scope_enter",
            json!({"goal":"Verify a second record"}),
        ));
        provider.push(Turn::new().tool_call("work", "lookup", json!({"text":"another record"})));
        provider.push(Turn::new().tool_call(
            "exit",
            "scope_finish",
            json!({"narrative":"Confirmed"}),
        ));
        provider.push(Turn::new().text("Done."));
        for _ in 0..5 {
            agent.run().await.unwrap();
        }
        provider.assert_finished();
        let requests = provider.canonical_requests();
        // A later finish retains the projected tool round. Its provider
        // sources still name the two archived entries.
        let (shared, expected) = retained_items(&requests[5].items, &requests[6].items);
        let trace = shared
            .iter()
            .filter(|i| {
                i.item.tool_calls().any(|c| c.id.as_str() == "lookup")
                    || i.item
                        .tool_results()
                        .any(|c| c.call_id.as_str() == "lookup")
            })
            .count();
        assert_eq!(trace, 2);
        if limit == 2 {
            assert!(expected > 0);
        } else {
            assert_eq!(expected, 0);
        }
        let costs = saved(agent.session());
        assert_eq!(costs.len(), 2);
        assert_eq!(costs[1].tokens_billed_again, expected);
    }
}
