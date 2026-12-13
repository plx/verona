//! A request cut tracks user provenance, even across a queued notice or peer (#665).

use super::*;
use crate::inputs::Incoming;
use verona_model::{
    id::{EntryId, MessageId},
    message::MessageReceived,
    refs::EventRef,
};
use verona_prompt::notices::Notice;

const LABEL: &str = "Start of the current user request";

fn notice(s: &mut Session) -> MessageId {
    s.queue_input(
        &Incoming::notice(Notice::Reminder {
            text: "Still on battery power.".into(),
        })
        .unwrap(),
    )
    .unwrap()
}

// A peer's content also reaches the model in the user role. Record the
// actual sender and remote cause just as the receiving engine does.
fn peer(s: &mut Session) -> MessageId {
    let origin = EventRef {
        session_id: s.next_id(),
        event_id: s.next_id(),
    };
    let from = ActorRef::Session {
        session_id: origin.session_id,
    };
    let message_id = s.next_id();
    let receipt = MessageReceived {
        message_id,
        from: from.clone(),
        target_session_id: s.id(),
        target_attempt_id: None,
        origin: Some(origin),
        in_reply_to: None,
        content_ref: s
            .put_json(&Item::text(Role::User, "Found the logs."))
            .unwrap(),
    };
    s.commit(vec![
        EventDraft::new(s.next_id(), from, Payload::MessageReceived(receipt)).caused_by(origin),
    ])
    .unwrap();
    message_id
}

async fn positions(
    agent: &mut AgentLoop,
    p: &ScriptedProvider,
    name: &str,
    id: &str,
) -> Vec<Value> {
    p.push(Turn::new().tool_call(id, name, json!({})));
    let run = agent.run().await.unwrap();
    let output = recorded(agent, run.operations[0]);
    output["structured"]["scope_cut_offers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|o| o["label"] == LABEL)
        .cloned()
        .collect()
}

fn start(agent: &AgentLoop) -> EntryId {
    agent
        .session()
        .state()
        .context
        .head()
        .unwrap()
        .head_id()
        .unwrap()
}

#[tokio::test]
async fn both_cuts_keep_the_user_position_and_carry_later_input_on_reopen() {
    for tool in ["scope_rewind", "scope_fold"] {
        let (mut agent, p) = one_turn(Script::new());
        let user = agent
            .submit(&Item::text(Role::User, "Check only today's logs."))
            .unwrap();
        let original = start(&agent);
        let first = positions(&mut agent, &p, tool, "before").await;
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["after"], json!(original));
        let others = if tool == "scope_fold" {
            [notice(agent.session_mut()), peer(agent.session_mut())]
        } else {
            [peer(agent.session_mut()), notice(agent.session_mut())]
        };
        let s = agent.session();
        let env = s.env().clone();
        let id = s.id();
        let setup = agent.setup.clone();
        let scheduler = agent.scheduler.clone();
        drop(agent);
        let mut agent = AgentLoop::start(Session::open(env, id).unwrap(), setup).unwrap();
        agent.set_scheduler(scheduler);

        let after = positions(&mut agent, &p, tool, "after").await;
        assert_eq!(after.len(), 1);
        assert_eq!(after[0]["after"], json!(original), "{tool}");
        let mut args = json!({"cut":first[0]["handle"]});
        if tool == "scope_fold" {
            args["goal"] = json!("Check the logs");
            args["narrative"] = json!("No work remains");
        }
        p.push(Turn::new().tool_call("choose", tool, args));
        let run = agent.run().await.unwrap();
        let result = recorded(&agent, run.operations[0]);
        assert_ne!(result["is_error"], true, "{tool}: {result}");
        p.push(Turn::new().text("Done."));
        let last = agent.run().await.unwrap().invocations[0];
        let s = agent.session();
        for message in [user, others[0], others[1]] {
            assert!(
                s.state()
                    .inbox
                    .get(message)
                    .unwrap()
                    .presented_in
                    .contains(&last)
            );
        }
        assert_eq!(
            Session::open(s.env().clone(), id).unwrap().state(),
            s.state()
        );
        p.assert_finished();
    }
}

#[tokio::test]
async fn a_new_user_request_replaces_the_offer_and_invalidates_the_old_handle() {
    let (mut agent, p) = one_turn(Script::new());
    let prior = positions(&mut agent, &p, "scope_rewind", "old").await;
    agent
        .submit(&Item::text(Role::User, "Check a different file."))
        .unwrap();
    let latest = start(&agent);
    notice(agent.session_mut());
    let current = positions(&mut agent, &p, "scope_rewind", "new").await;
    assert_eq!(current.len(), 1);
    assert_eq!(current[0]["after"], json!(latest));
    assert_ne!(prior[0]["after"], current[0]["after"]);
    p.push(Turn::new().tool_call("stale", "scope_rewind", json!({"cut":prior[0]["handle"]})));
    let run = agent.run().await.unwrap();
    assert_eq!(recorded(&agent, run.operations[0])["is_error"], true);
}

#[tokio::test]
async fn no_user_request_in_a_session_started_with_peer_input_and_notices() {
    for name in ["scope_rewind", "scope_fold"] {
        let (template, p) = one_turn(Script::new());
        let session = Session::create(SessionEnv::new(
            Arc::new(SqliteJournal::open_in_memory().unwrap()),
            Arc::new(MemoryObjectStore::new()),
        ))
        .unwrap();
        let mut agent = AgentLoop::start(session, template.setup).unwrap();
        agent.set_scheduler(template.scheduler);
        peer(agent.session_mut());
        notice(agent.session_mut());
        assert_eq!(
            positions(&mut agent, &p, name, "positions").await,
            Vec::<Value>::new()
        );
    }
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(32))]
    #[test]
    fn only_a_user_submission_moves_the_request(
        steps in proptest::collection::vec(0u8..3, 1..12),
        fold in proptest::bool::ANY
    ) {
        let (mut agent, p) = one_turn(Script::new());
        let mut expected = start(&agent);
        for step in steps {
            match step {
                0 => {
                    // Same text and role as the peer. Only the sender differs.
                    agent.submit(&Item::text(Role::User, "Found the logs.")).unwrap();
                    expected = start(&agent);
                }
                1 => { peer(agent.session_mut()); }
                _ => { notice(agent.session_mut()); }
            }
        }
        let name = if fold { "scope_fold" } else { "scope_rewind" };
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let current = rt.block_on(positions(&mut agent, &p, name, "offer"));
        proptest::prop_assert_eq!(current.len(), 1);
        proptest::prop_assert_eq!(&current[0]["after"], &json!(expected));
    }
}
