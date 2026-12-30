//! First-hand headlines through the scheduler and the public reader (#664).

use super::*;
use crate::api::SessionReader;
use futures::TryStreamExt;
use verona_model::{
    id::InvocationId,
    outcome::{Outcome, Rung},
    refs::SourceRef,
};
use verona_protocol::event::{ClientEvent, Durable};

fn selected<'s>(s: &'s Session, rung: &Rung) -> &'s Outcome {
    let state = s.state();
    let (outcome, projection) = state
        .context
        .head()
        .unwrap()
        .iter_rev()
        .find_map(|entry| match entry.body {
            EntryBody::ScopeResult {
                outcome_id,
                projection_id,
                ..
            } => Some((state.context.outcome(outcome_id).unwrap(), projection_id)),
            _ => None,
        })
        .unwrap();
    assert_eq!(outcome.projection(rung).unwrap().id, projection);
    outcome
}

fn check_headline(s: &Session, outcome: &Outcome, author: InvocationId, text: &str) {
    let headline = outcome.coarser_than(&Rung::RESULT).unwrap();
    assert_eq!(headline.rung, Rung::HEADLINE);
    assert_ne!(headline.id, outcome.projection(&Rung::RESULT).unwrap().id);
    assert!(headline.first_hand);
    assert_eq!(headline.defined_by, outcome.defined_by);
    assert_eq!(
        headline.authored_by,
        ActorRef::Model {
            invocation_id: Some(author)
        }
    );
    assert!(outcome.source_refs.contains(&SourceRef::Invocation {
        invocation_id: author
    }));
    let stored: Item = crate::controls::read_object(s, headline.content_ref.unwrap()).unwrap();
    assert_eq!(stored, Item::text(Role::User, text));
}

#[tokio::test]
async fn a_finish_keeps_the_result_and_replays_the_exact_line_only_when_supplied() {
    let line = r#"  {"summary":"読み込み ✓"}  "#;
    for (headline, prior_text) in [(Some(line), false), (Some(line), true), (None, false)] {
        let mut args = json!({"narrative":"Found the parser bug.","structured":true});
        if let Some(line) = headline {
            args["headline"] = json!(line);
        }
        let script = Script::new()
            .turn(Turn::new().tool_call(
                "open",
                "scope_enter",
                json!({"goal":"Verify parser", "outcome_contract":{"type":"boolean"}}),
            ))
            .turn(Turn::new().tool_call("bad", "scope_finish", json!({"headline":"Insufficient"})))
            .turn(
                Turn::new()
                    .expect(Matcher::contains_text("requires a structured outcome"))
                    .tool_call("finish", "scope_finish", args),
            )
            .turn(
                Turn::new()
                    .expect(Matcher::tool_result("open"))
                    .expect(Matcher::contains_text("Found the parser bug."))
                    .text("done"),
            );
        let (mut agent, model) = engine(script, ApprovalMode::AcceptAll);
        if prior_text {
            // The store retains the media type of the first writer per digest.
            let bytes = serde_json::to_vec(&Item::text(Role::User, line)).unwrap();
            agent
                .session()
                .put(&verona_types::MediaType::TEXT_UTF8, &bytes)
                .unwrap();
        }
        let reader = agent.session().reader();
        let subscription = reader.subscribe(Seq::ZERO).await.unwrap();
        let run = agent.run().await.unwrap();
        model.assert_finished();
        assert_eq!(recorded(&agent, run.operations[1])["is_error"], true);
        let s = agent.session();
        let outcome = selected(s, &Rung::RESULT);
        assert_eq!(
            outcome.contract_check.as_ref().unwrap().result,
            ContractResult::Met
        );
        if let Some(line) = headline {
            check_headline(s, outcome, run.invocations[2], line);
        } else {
            assert_eq!(outcome.projections.len(), 1);
        }
        let last = serde_json::to_string(&model.canonical_requests()[3].items).unwrap();
        assert!(!last.contains("読み込み"));
        let saved = outcome.clone();
        let env = s.env().clone();
        let head = s.head();
        drop(agent);

        let events: Vec<ClientEvent> = subscription.try_collect().await.unwrap();
        let cold = SessionReader::open(&env, reader.id()).unwrap();
        let history: Vec<_> = cold
            .subscribe(Seq::ZERO)
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        assert_eq!(
            events
                .into_iter()
                .filter(ClientEvent::is_durable)
                .collect::<Vec<_>>(),
            history
        );
        let closed: Vec<_> = history
            .iter()
            .filter_map(|event| {
                let ClientEvent::Durable(row) = event else {
                    return None;
                };
                match &row.event {
                    Durable::ScopeClosed {
                        attempt,
                        outcome,
                        headline,
                        ..
                    } => Some((*attempt, *outcome, headline.as_deref())),
                    _ => None,
                }
            })
            .collect();
        assert_eq!(closed, [(saved.attempt_id, Some(saved.id), headline)]);
        assert_eq!(
            cold.offload(SessionReader::state)
                .await
                .unwrap()
                .context
                .outcome(saved.id),
            Some(&saved)
        );
        assert_eq!(cold.head().unwrap(), head);
    }
}

#[tokio::test]
async fn bad_headlines_leave_the_original_attempt_open() {
    let (mut agent, model) = one_turn(Script::new().turn(Turn::new().tool_call(
        "enter",
        "scope_enter",
        json!({"goal":"Read logs"}),
    )));
    agent.run().await.unwrap();
    let top = |s: &Session| s.state().context.stack().unwrap().top().unwrap().attempt_id;
    let original = top(agent.session());
    for (index, invalid) in [
        json!(""),
        json!(" \t "),
        json!("a\nb"),
        json!("a\r"),
        json!("a\u{2028}b"),
        json!(null),
        json!(7),
    ]
    .into_iter()
    .enumerate()
    {
        model.push(Turn::new().tool_call(
            format!("bad-{index}"),
            "scope_finish",
            json!({"headline":invalid}),
        ));
        let run = agent.run().await.unwrap();
        assert_eq!(recorded(&agent, run.operations[0])["is_error"], true);
        assert_eq!(top(agent.session()), original);
    }

    // Even a well-formed line cannot close an attempt without its review.
    let s = agent.session_mut();
    s.commit(vec![EventDraft::new(
        s.next_id(),
        ActorRef::User,
        Payload::ControlChanged(ControlChange::ApprovalMode {
            decision: DecisionKind::LifecycleProposal,
            mode: ApprovalMode::Manual,
        }),
    )])
    .unwrap();
    model.push(Turn::new().tool_call("unreviewed", "scope_finish", json!({"headline":"Ready"})));
    let run = agent.run().await.unwrap();
    assert_eq!(recorded(&agent, run.operations[0])["is_error"], true);
    assert_eq!(top(agent.session()), original);
}

#[tokio::test]
async fn only_a_committed_fold_adds_the_line_and_the_chosen_rung_stays_selected() {
    for selected_rung in [Rung::RESULT, Rung::TRACE] {
        let (mut agent, model) = one_turn(Script::new().turn(Turn::new().tool_call(
            "work",
            "lookup",
            json!({"text":"Parser documentation"}),
        )));
        agent.run().await.unwrap();
        model.push(Turn::new().tool_call(
            "missing-cut",
            "scope_fold",
            json!({"headline":"No cut"}),
        ));
        let early = agent.run().await.unwrap();
        assert_eq!(recorded(&agent, early.operations[0])["is_error"], true);
        model.push(Turn::new().tool_call("offers", "scope_fold", json!({})));
        let offers = agent.run().await.unwrap();
        let receipt = recorded(&agent, offers.operations[0]);
        let cut = &receipt["structured"]["scope_cut_offers"][0]["handle"];
        let mut args =
            json!({"cut":cut, "goal":"Locate documentation", "narrative":"See section 2."});
        if selected_rung == Rung::TRACE {
            args["rung"] = json!("trace");
            args["trace_calls"] = json!(["work"]);
        }
        args["headline"] = json!("invalid\nline");
        model.push(Turn::new().tool_call("bad", "scope_fold", args.clone()));
        let failed = agent.run().await.unwrap();
        assert_eq!(recorded(&agent, failed.operations[0])["is_error"], true);
        assert_eq!(agent.session().state().attempts.attempts().count(), 0);
        args["headline"] = json!("Section 2 covers parsing");
        model.push(Turn::new().tool_call("commit", "scope_fold", args));
        let run = agent.run().await.unwrap();
        assert_ne!(recorded(&agent, run.operations[0])["is_error"], true);
        let s = agent.session();
        let outcome = selected(s, &selected_rung);
        check_headline(s, outcome, run.invocations[0], "Section 2 covers parsing");
        assert_eq!(
            Session::open(s.env().clone(), s.id()).unwrap().state(),
            s.state()
        );
    }
}
