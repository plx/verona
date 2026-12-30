//! A stored grant that this version cannot fully read allows nothing (#1227).

use super::*;

/// Give `session` a user grant whose stored permits are `permits`.
fn grant(session: &mut Session, permits: &Value) {
    let event = session.next_id();
    let grant = Grant {
        id: session.next_id(),
        permits_ref: session.put_json(permits).unwrap(),
        scope: GrantScope::Session,
        granted_by: ActorRef::User,
        defined_by: session.event_ref(event),
    };
    session
        .commit(vec![EventDraft::new(
            event,
            ActorRef::User,
            Payload::GrantGiven(grant),
        )])
        .unwrap();
}

/// Reopen a session that holds the grant and have the model call `change`.
/// Returns the recorded effect and whether the tool ran.
async fn call_under(permits: &Value) -> (Value, bool) {
    let trace = Arc::new(Timeline::default());
    let script = || {
        two_turns(
            Turn::new().tool_call("c", "change", json!({"mode":"add"})),
            "c",
        )
    };
    let (mut session, setup) =
        loop_fixture(script(), probes(&trace), None, RequestPreamble::assemble);
    grant(&mut session, permits);
    let reopened = Session::open(session.env().clone(), session.id()).unwrap();
    let mut agent = AgentLoop::start(reopened, setup).unwrap();
    agent
        .submit(&Item::text(Role::User, "Run the checks."))
        .unwrap();
    let outcome = agent.run().await.unwrap();
    assert_eq!(outcome.stop, LoopStop::EndTurn);
    assert_eq!(agent.session().state().grants.active().count(), 1);
    let effect = recorded(&agent, outcome.operations[0])["decision"]["effect"].clone();
    let ran = !trace.seen.lock().unwrap().is_empty();
    (effect, ran)
}

#[tokio::test]
async fn a_grant_with_an_unknown_field_asks_again_and_the_session_still_runs() {
    let remembered = json!({"remembered_tool_rule":{"scope":"session","rule":{
        "effect":"allow","tool":{"name":"change"},
        "args":[{"field":{"name":"mode","pattern":"add"}}]
    }}});
    let command = json!({"command_tool":"change"});
    for (permits, parts) in [
        (
            &remembered,
            &[
                "",
                "/remembered_tool_rule",
                "/remembered_tool_rule/rule",
                "/remembered_tool_rule/rule/args/0/field",
            ][..],
        ),
        (&command, &[""][..]),
    ] {
        assert_eq!(call_under(permits).await, (json!("allow"), true));
        for part in parts {
            let mut newer = permits.clone();
            newer.pointer_mut(part).unwrap()["until"] = json!("2027-01-01");
            assert_eq!(call_under(&newer).await, (json!("ask"), false), "{newer}");
        }
    }
}
