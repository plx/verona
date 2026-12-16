//! Journal-order history through the read-only CLI (#667).
use super::{diffs::session, *};
use serde_json::json;
use verona_model::id::Seq;

#[test]
fn transitions_need_no_content_objects_and_do_not_change_the_journal() {
    let fixture = Fixture::new();
    let store = Arc::new(ProjectStore::open(fixture.project(), Arc::new(ModelIndexer)).unwrap());
    let mut s = session(&store);
    let id = s.id().to_string();
    let empty = fixture.json(&["transitions"]);
    assert_eq!(empty["session_id"], id);
    assert_eq!(empty["transitions"], json!([]));

    s.receive_user_message(&Item::text(Role::User, "Private request text."))
        .unwrap();
    let retained = s.state().context.head().unwrap().head_id().unwrap();
    let attempt = enter(&mut s, "Private scope goal.");
    let before = s.state().head_revision_id.unwrap();
    finish(&mut s, attempt);
    let after = s.state().head_revision_id.unwrap();
    let head = s.head();
    let events = store.read_events(&s.id(), Seq::ZERO).unwrap();
    // No object directory is needed, even for a session with a scope outcome.
    let objects = store.objects().root();
    fs::rename(objects, fixture.0.join("parked")).unwrap();
    let view = fixture.json(&["transitions", "--session", &id]);
    let text = fixture.output(&["transitions", "--session", &id]);
    assert_eq!(view["as_of_seq"], json!(head));
    let rows = view["transitions"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["operation"], "context.append");
    assert_eq!(rows[1]["opened"], json!([attempt]));
    let last = &rows[2];
    assert_eq!(last["seq"], json!(head));
    assert_eq!(last["event_id"], json!(events.last().unwrap().id));
    assert_eq!(last["operation"], "scope.finish");
    assert_eq!(last["class"], "cut_and_extend");
    assert_eq!(last["revision"]["id"], json!(after));
    assert_eq!(last["revision"]["previous_head"], json!(before));
    assert_eq!(last["revision"]["basis"], json!(retained));
    assert_eq!(last["closed"], json!([attempt]));
    assert_eq!(last["decision"]["type"], "embedded");
    assert_eq!(last["decision"]["policy_id"], "pol_accept@1");
    assert_eq!(last.get("cost"), Some(&Value::Null));
    for needle in [
        "scope.finish",
        "pol_accept@1",
        &before.to_string(),
        &after.to_string(),
        &retained.to_string(),
        &attempt.to_string(),
        "not recorded",
    ] {
        assert!(text.contains(needle), "{needle} missing in {text}");
    }
    for private in [
        "Private request text.",
        "Private scope goal.",
        "Check passed",
    ] {
        assert!(!text.contains(private));
        assert!(!view.to_string().contains(private));
    }
    assert!(!objects.exists());
    assert_eq!(store.head(&s.id()).unwrap(), head);
    assert_eq!(store.read_events(&s.id(), Seq::ZERO).unwrap(), events);
}

#[test]
fn missing_sessions_are_errors_and_do_not_initialize_a_project() {
    let fixture = Fixture::new();
    let id = SystemIdGen.next_id::<SessionId>().to_string();
    for args in [
        &["transitions"][..],
        &["transitions", "--session", &id, "--json"],
    ] {
        let result = fixture.run(args);
        assert_eq!(result.status.code(), Some(1));
        assert_eq!(result.stdout, Vec::<u8>::new());
        assert!(!fixture.0.join("home").exists());
    }
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(16))]
    #[test]
    fn links_match_each_committed_predecessor_across_nested_cuts(
        steps in proptest::collection::vec(proptest::bool::ANY, 1..12)
    ) {
        let fixture = Fixture::new();
        let store = Arc::new(ProjectStore::open(fixture.project(), Arc::new(ModelIndexer)).unwrap());
        let mut s = session(&store);
        let mut stack = Vec::new();
        let mut expected = Vec::new();
        for open in steps {
            let previous = s.state().head_revision_id;
            let basis = if open || stack.is_empty() {
                let old = s.state().context.head().unwrap().head_id();
                stack.push((enter(&mut s, "Explore"), old));
                old
            } else {
                let (attempt, resume) = stack.pop().unwrap();
                finish(&mut s, attempt);
                resume
            };
            expected.push(json!([s.head(), s.state().head_revision_id, previous, basis, s.state().context.head().unwrap().head_id()]));
        }
        let view = fixture.json(&["transitions"]);
        let seen: Vec<_> = view["transitions"].as_array().unwrap().iter().map(|row| {
            let r = &row["revision"];
            json!([row["seq"],r["id"],r["previous_head"],r["basis"],r["head"]])
        }).collect();
        proptest::prop_assert_eq!(seen, expected);
    }
}

#[test]
fn a_compound_unwind_keeps_one_row_and_both_policy_identities() {
    use std::collections::BTreeMap;
    use verona_model::{
        event::Attribution,
        policy::TransitionCost,
        proposal::{Signal, SignalKind},
        unwind::{Unwind, resolve_default, unwind},
    };
    let fixture = Fixture::new();
    let store = Arc::new(ProjectStore::open(fixture.project(), Arc::new(ModelIndexer)).unwrap());
    let mut s = session(&store);
    let receiver = enter(&mut s, "Build");
    let child = enter(&mut s, "Check assumptions");
    let raiser = enter(&mut s, "Review logs");
    let signal_id = s.next_id();
    let at = s.event_ref(s.next_id());
    let signal = Signal {
        id: signal_id,
        kind: SignalKind::GOAL_MOOT,
        raised_by: raiser,
        payload_ref: s.put_json(&"Already complete").unwrap(),
        requested_receiver: Some(receiver),
        defined_by: at,
    };
    s.commit(vec![EventDraft::new(
        at.event_id,
        ActorRef::Harness,
        Payload::SignalRaised(signal),
    )])
    .unwrap();
    let at = s.event_ref(s.next_id());
    let policy = PolicyId::new("resolver", 2).unwrap();
    let resolution = resolve_default(s.state(), signal_id, policy, at).unwrap();
    s.commit(vec![EventDraft::new(
        at.event_id,
        ActorRef::Harness,
        Payload::SignalResolved(resolution),
    )])
    .unwrap();
    let at = s.event_ref(s.next_id());
    let mut result = outcome(&s, child, at);
    result.signal_id = Some(signal_id);
    let mut t = unwind(
        s.state(),
        Unwind {
            expected_head: s.state().head_revision_id,
            revision_id: s.next_id(),
            signal_id,
            projection_id: result.projections[0].id,
            outcome: result,
            result_entry_id: s.next_id(),
            operations: BTreeMap::new(),
            contributions: BTreeMap::new(),
            trigger: None,
            defined_by: at,
        },
        &NoProtocolGroups,
        &SystemIdGen,
    )
    .unwrap();
    t.cost = Some(TransitionCost {
        tokens_billed_again: 19,
        bound_content_dropped: vec![],
    });
    let draft = EventDraft::new(
        at.event_id,
        ActorRef::Harness,
        Payload::ContextTransitionCommitted(Box::new(t)),
    );
    s.commit(vec![draft.attributed(Attribution {
        policy_id: Some(PolicyId::new("scope", 3).unwrap()),
        ..Default::default()
    })])
    .unwrap();
    let view = fixture.json(&["transitions"]);
    let rows = view["transitions"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    let row = rows.last().unwrap();
    assert_eq!(row["operation"], "scope.unwind");
    assert_eq!(row["closed"], json!([raiser, child]));
    assert_eq!(
        row["decision"],
        json!({"type":"signal","signal_id":signal_id,"policy_id":"pol_resolver@2"})
    );
    assert_eq!(row["policy_id"], "pol_scope@3");
    assert_eq!(row["cost"]["tokens_billed_again"], 19);
    super::decisions::check_unwind(&fixture, row, raiser, receiver);
}
