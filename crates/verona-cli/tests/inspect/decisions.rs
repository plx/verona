//! Public decision views of fixed journal prefixes (#704).

use super::{diffs::session, *};
use serde_json::json;
use verona_model::{
    id::{EventId, Seq, SequentialIdGen},
    proposal::InformedBy,
};
use verona_store::journal::NewEvent;

#[test]
fn missing_sessions_and_invalid_positions_leave_storage_untouched() {
    let fixture = Fixture::new();
    let id = SystemIdGen.next_id::<SessionId>().to_string();
    for args in [
        &["decisions"][..],
        &["decisions", "--session", &id, "--json"],
    ] {
        let result = fixture.run(args);
        assert!(!result.status.success());
        assert_eq!(result.stdout, b"");
        assert!(!fixture.root.join("home").exists());
    }

    let store = Arc::new(ProjectStore::open(fixture.project(), Arc::new(ModelIndexer)).unwrap());
    let s = session(&store);
    let head = s.head();
    let empty = fixture.json(&["decisions"]);
    assert_eq!(
        empty,
        json!({
            "session_id":s.id(), "as_of_seq":head, "proposals":[], "signals":[]
        })
    );
    for at in [Seq::ZERO, head.next().unwrap()] {
        let result = fixture.run(&["decisions", "--through", &at.to_string(), "--json"]);
        assert!(!result.status.success());
        assert_eq!(result.stdout, b"");
        assert!(
            String::from_utf8(result.stderr)
                .unwrap()
                .contains("no event at sequence")
        );
    }
    assert_eq!(store.head(&s.id()).unwrap(), head);
}

#[test]
fn a_damaged_later_event_does_not_affect_the_selected_prefix() {
    let fixture = Fixture::new();
    let store = Arc::new(ProjectStore::open(fixture.project(), Arc::new(ModelIndexer)).unwrap());
    let mut s = session(&store);
    enter(&mut s, "Internal goal");
    let id = s.id().to_string();
    let through = s.head().to_string();
    let prefix = ["decisions", "--session", &id, "--through", &through];
    let before = fixture.json(&prefix);
    let last = store
        .read_events(&s.id(), Seq::ZERO)
        .unwrap()
        .pop()
        .unwrap();
    let mut damaged = NewEvent::from_stored(&last.to_stored().unwrap());
    damaged.id = s.next_id::<EventId>();
    damaged.payload = b"PRIVATE_BAD_PAYLOAD".to_vec();
    store.append(&s.id(), s.head(), &[damaged]).unwrap();
    let database = store.session_path(&s.id()).display().to_string();
    drop(s);

    // Each view finds the damage while it reads the events, after it has
    // opened the file.
    for view in ["decisions", "settings", "cache", "context"] {
        let failed = fixture.run(&[view, "--session", &id, "--json"]);
        assert!(!failed.status.success());
        assert_eq!(failed.stdout, b"");
        let diagnostic = String::from_utf8(failed.stderr).unwrap();
        let named = format!("reading session {id} from {database}: ");
        assert!(diagnostic.contains(&named), "{view}: {diagnostic}");
        assert!(!diagnostic.contains("PRIVATE_BAD_PAYLOAD"));
    }
    assert_eq!(fixture.json(&prefix), before);
}

#[test]
fn an_escalation_and_its_later_verdict_need_no_object_contents_or_live_writer() {
    let fixture = Fixture::new();
    let store = Arc::new(ProjectStore::open(fixture.project(), Arc::new(ModelIndexer)).unwrap());
    let mut s = session(&store);
    let attempt = enter(&mut s, "Internal goal");
    let at = s.event_ref(s.next_id());
    let LifecycleDecision::Embedded {
        mut proposal,
        mut verdict,
    } = accepted(&s, ProposalKind::Finish, Some(attempt), at)
    else {
        panic!("the decision is embedded")
    };
    let private = "Private name\n\u{1b}[31m";
    // Give the later proposal the smaller ID so journal order cannot pass.
    proposal.id = SequentialIdGen::default().next_id();
    verdict.proposal_id = proposal.id;
    let operation = s.next_id();
    proposal.informed_by = Some(InformedBy {
        pressure: None,
        outstanding_operations: vec![operation],
    });
    proposal.proposed_by = ActorRef::External {
        name: private.into(),
    };
    let id = json!(proposal.id);
    let author = proposal.proposed_by.clone();
    s.commit(vec![EventDraft::new(
        at.event_id,
        author,
        Payload::ProposalRecorded(*proposal),
    )])
    .unwrap();
    let pending = s.head().to_string();
    let decide = |s: &mut Session, mut v: Verdict| {
        v.defined_by = s.event_ref(s.next_id());
        s.commit(vec![EventDraft::new(
            v.defined_by.event_id,
            v.decided_by.clone(),
            Payload::VerdictRecorded(v),
        )])
        .unwrap();
        s.head().to_string()
    };
    verdict.mode = ApprovalMode::Auto;
    verdict.decision = Decision::Escalate;
    verdict.decided_by =
        serde_json::from_value(json!({"type":"future","private":private})).unwrap();
    let escalated = decide(&mut s, *verdict.clone());
    verdict.decision = Decision::Reject;
    verdict.decided_by = ActorRef::User;
    verdict.reason_ref = Some(s.put_json(&"Internal reason").unwrap());
    decide(&mut s, *verdict);
    let session_id = s.id();
    let events = store.read_events(&session_id, Seq::ZERO).unwrap();
    let head = s.head();
    drop(s);
    let objects = store.objects().root();
    fs::rename(objects, fixture.root.join("parked")).unwrap();

    let before = fixture.json(&["decisions", "--through", &pending]);
    assert_eq!(before["proposals"][0]["proposal_id"], id);
    assert_eq!(before["proposals"][0].get("verdict"), Some(&Value::Null));
    let earlier = fixture.json(&["decisions", "--through", &escalated]);
    let proposal = &earlier["proposals"][0];
    assert_eq!(proposal["proposal_id"], id);
    assert_eq!(proposal["proposed_by"], json!({"type":"external"}));
    assert_eq!(proposal["verdict"]["decision"], "escalate");
    assert_eq!(proposal["verdict"]["decided_by"], json!({"type":"unknown"}));
    let text = fixture.output(&["decisions", "--through", &escalated]);
    assert!(text.contains("Verdict escalate  by unknown"));
    assert!(!text.contains('\u{1b}'));
    let final_view = fixture.json(&["decisions", "--session", &session_id.to_string()]);
    let rows = final_view["proposals"].as_array().unwrap();
    let latest = &rows[0];
    assert_eq!(latest["verdict"]["decision"], "reject");
    assert_eq!(latest["verdict"]["defined_by"]["seq"], json!(head));
    assert_eq!(latest.get("committed_by"), Some(&Value::Null));
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["proposal_id"], id);
    assert_eq!(
        rows[0]["informed_by"]["outstanding_operations"],
        json!([operation])
    );
    assert!(text.contains(&format!("Outstanding operation {operation}")));
    let embedded = &rows[1];
    assert_eq!(embedded["kind"], "enter");
    assert_eq!(embedded["defined_by"], embedded["verdict"]["defined_by"]);
    assert_eq!(embedded["defined_by"], embedded["committed_by"]);
    for view in [&earlier, &final_view] {
        for hidden in ["Internal goal", "Private name", "Internal reason", "future"] {
            assert!(!view.to_string().contains(hidden));
            assert!(!text.contains(hidden));
        }
    }
    assert_eq!(store.head(&session_id).unwrap(), head);
    assert_eq!(store.read_events(&session_id, Seq::ZERO).unwrap(), events);
    assert!(!objects.exists());
}

pub(super) fn check_unwind(
    fixture: &Fixture,
    transition: &Value,
    raiser: AttemptId,
    receiver: AttemptId,
) {
    let latest = fixture.json(&["decisions"]);
    let signal = &latest["signals"][0];
    assert_eq!(signal["signal_id"], transition["decision"]["signal_id"]);
    assert_eq!(signal["kind"], "goal_moot");
    assert_eq!(signal["raised_by"], json!(raiser));
    assert_eq!(signal["requested_receiver"], json!(receiver));
    let resolution = &signal["resolution"];
    assert_eq!(
        resolution["verdict"],
        json!({"type":"unwind_to", "receiver":receiver})
    );
    assert_eq!(resolution["resolver"]["type"], "harness");
    assert_eq!(resolution["policy_id"], "pol_resolver@2");
    assert_eq!(signal["carried_out_by"]["event_id"], transition["event_id"]);
    assert_eq!(signal["carried_out_by"]["seq"], transition["seq"]);
    let pending = fixture.json(&[
        "decisions",
        "--through",
        &signal["defined_by"]["seq"].to_string(),
    ]);
    assert_eq!(pending["signals"][0].get("resolution"), Some(&Value::Null));
    let decided = fixture.json(&[
        "decisions",
        "--through",
        &resolution["defined_by"]["seq"].to_string(),
    ]);
    assert_eq!(&decided["signals"][0]["resolution"], resolution);
    assert_eq!(
        decided["signals"][0].get("carried_out_by"),
        Some(&Value::Null)
    );
    let text = fixture.output(&["decisions"]);
    assert!(text.contains(&format!("unwind_to  receiver {receiver}")));
    assert!(!text.contains("Already complete"));
    assert!(!latest.to_string().contains("Already complete"));
}
