//! Inspector comparisons over historical journal and projected stores. Owned by #288.

use std::sync::Arc;

use serde_json::{Value, json};
use verona_core::{
    prepare::RequestPreamble,
    session::{EventDraft, Session, SessionEnv},
};
use verona_model::{
    apply::Payload,
    entry::EntryBody,
    epoch::EpochReason,
    fold::{Fold, fold},
    id::{EntryId, IdGen, ObjectRef, RevisionId, SystemIdGen},
    invocation::InvocationInput,
    proposal::ProposalKind,
    rebuild::{Disposition, Dropped, Rebuild, Style, rebuild},
    refs::{ActorRef, EntryRef},
    revision::{Trigger, TriggerKind},
    scope::{ClosureDisposition, Declaration},
    transition::{Append, ContextTransition, NewEntry, Succeed, append, succeed},
};
use verona_store::{catalog::ModelIndexer, layout::ProjectStore, objects::FsObjectStore};
use verona_types::MediaType;

use super::{Fixture, NoProtocolGroups, accepted, enter, finish, outcome, scope};

pub(super) fn session(store: &Arc<ProjectStore>) -> Session {
    let mut session = Session::create(SessionEnv::new(
        Arc::<ProjectStore>::clone(store),
        Arc::<FsObjectStore>::clone(store.objects()),
    ))
    .expect("create fixture session");
    session
        .start_epoch(&RequestPreamble::default())
        .expect("start fixture epoch");
    session
}

pub(super) fn commit(session: &mut Session, transition: ContextTransition) {
    session
        .commit(vec![EventDraft::new(
            transition.revision.defined_by.event_id,
            ActorRef::Harness,
            Payload::ContextTransitionCommitted(Box::new(transition)),
        )])
        .expect("commit context transition");
}

pub(super) fn content(s: &Session, id: EntryId) -> NewEntry {
    NewEntry::new(
        id,
        EntryBody::Content {
            content_ref: s
                .put_json(&verona_content::item::Item::text(
                    verona_content::item::Role::Assistant,
                    id.to_string(),
                ))
                .expect("store entry content"),
            source_refs: vec![],
            origin_attempt_id: None,
            protocol_group_id: None,
        },
    )
}

fn append_entries<const N: usize>(s: &mut Session) -> [EntryId; N] {
    let ids = std::array::from_fn(|_| s.next_id());
    let at = s.event_ref(s.next_id());
    let added = ids.iter().map(|&id| content(s, id)).collect();
    let transition = append(
        s.state(),
        Append {
            expected_head: s.state().head_revision_id,
            revision_id: s.next_id(),
            added,
            defined_by: at,
        },
    )
    .expect("append entries");
    commit(s, transition);
    ids
}

fn revision(s: &Session) -> String {
    s.state()
        .head_revision_id
        .expect("selected revision")
        .to_string()
}

fn fold_middle(s: &mut Session, after: EntryId, through: EntryId) -> EntryId {
    let at = s.event_ref(s.next_id());
    let attempt = s.next_id();
    let result = s.next_id();
    let outcome = outcome(s, attempt, at);
    let transition = fold(
        s.state(),
        Fold {
            expected_head: s.state().head_revision_id,
            revision_id: s.next_id(),
            after,
            through: Some(through),
            checkpoint: None,
            scope: scope(s, "Check work", Declaration::Retroactive, at),
            attempt_id: attempt,
            disposition: ClosureDisposition::Completed,
            reason_ref: None,
            projection_id: outcome.projections[0].id,
            outcome,
            result_entry_id: result,
            decision: accepted(s, ProposalKind::Fold, None, at),
            trigger: Trigger {
                kind: TriggerKind::Manual,
                evidence: vec![],
            },
            cost: None,
            defined_by: at,
        },
        &NoProtocolGroups,
        &SystemIdGen,
    )
    .expect("fold covered region");
    commit(s, transition);
    result
}

fn entry_ids(entries: &Value) -> Vec<&Value> {
    entries
        .as_array()
        .expect("entry list")
        .iter()
        .map(|entry| &entry["id"])
        .collect()
}

#[test]
fn middle_fold_distinguishes_archived_region_from_copied_tail_in_both_directions() {
    let fixture = Fixture::new();
    let store = Arc::new(ProjectStore::open(fixture.project(), Arc::new(ModelIndexer)).unwrap());
    let mut s = session(&store);
    let [basis, x, y, tail] = append_entries(&mut s);
    let before = revision(&s);
    let result = fold_middle(&mut s, basis, y);
    let after = revision(&s);
    let tail_copy = s.state().context.head().unwrap().head_id().unwrap();
    let args = ["diff", "revisions", &before, &after];
    let diff = fixture.json(&args);
    assert_eq!(
        entry_ids(&diff["removed"]),
        vec![&json!(x), &json!(y), &json!(tail)]
    );
    assert_eq!(
        entry_ids(&diff["added"]),
        vec![&json!(result), &json!(tail_copy)]
    );
    assert_eq!(
        diff["replacements"],
        json!([
            {"kind":"fold","before":[x,y],"after":[result]},
            {"kind":"copy","before":[tail],"after":[tail_copy]}
        ])
    );
    assert!(
        fixture
            .output(&args)
            .contains(&format!("Replacement (fold): {x}, {y} -> {result}"))
    );
    let reverse = fixture.json(&["diff", "revisions", &after, &before]);
    assert_eq!(reverse["added"], diff["removed"]);
    assert_eq!(reverse["removed"], diff["added"]);
    assert_eq!(
        reverse["replacements"],
        json!([
            {"kind":"fold","before":[result],"after":[x,y]},
            {"kind":"copy","before":[tail_copy],"after":[tail]}
        ])
    );
    let unchanged = fixture.json(&["diff", "revisions", &after, &after]);
    for field in ["added", "removed", "replacements"] {
        assert_eq!(unchanged[field], json!([]));
    }
    let unknown = SystemIdGen.next_id::<RevisionId>().to_string();
    let err = fixture.run(&["diff", "revisions", &after, &unknown]);
    assert_eq!(err.status.code(), Some(1));
    assert!(String::from_utf8(err.stderr).unwrap().contains(&unknown));
}

#[test]
fn diff_tracks_planned_scope_and_reads_an_earlier_epoch_after_rebuild() {
    let fixture = Fixture::new();
    let store = Arc::new(ProjectStore::open(fixture.project(), Arc::new(ModelIndexer)).unwrap());
    let mut s = session(&store);
    let attempt = enter(&mut s, "Check");
    let marker = s.state().context.head().unwrap().head_id().unwrap();
    let [work] = append_entries(&mut s);
    let before = revision(&s);
    finish(&mut s, attempt);
    let after = revision(&s);
    let result = s.state().context.head().unwrap().head_id().unwrap();
    let delta = fixture.json(&["diff", "revisions", &before, &after]);
    assert_eq!(
        delta["replacements"],
        json!([{"kind":"scope_result","before":[marker,work],"after":[result]}])
    );

    let at = s.event_ref(s.next_id());
    let change = rebuild(
        s.state(),
        Rebuild {
            from_revision: s.state().head_revision_id.unwrap(),
            to_epoch: s.next_id(),
            revision_id: s.next_id(),
            preamble_ref: s.put_json(&RequestPreamble::default()).unwrap(),
            reason: EpochReason::Rebuild,
            style: Style::Selective,
            layout: vec![],
            dropped: vec![Dropped {
                entry: EntryRef {
                    session_id: s.id(),
                    entry_id: result,
                },
                disposition: Disposition::Archived,
            }],
            opened: vec![],
            closed: vec![],
            decision: None,
            trigger: Trigger {
                kind: TriggerKind::Manual,
                evidence: vec![],
            },
            focus_ref: None,
            cost: verona_model::policy::TransitionCost {
                tokens_billed_again: 0,
                bound_content_dropped: vec![],
            },
            defined_by: at,
        },
        &NoProtocolGroups,
    )
    .unwrap();
    commit(&mut s, change);
    let [fresh] = append_entries(&mut s);
    let rebuilt = revision(&s);
    let chosen = s.id().to_string();
    // A more recent unrelated session cannot hide an explicitly selected history.
    let _later = session(&store);
    let history = fixture.json(&["transitions", "--session", &chosen]);
    assert_eq!(history["session_id"], chosen);
    let rows = history["transitions"].as_array().unwrap();
    let epoch_change = rows
        .iter()
        .find(|r| r["operation"] == "epoch.rebuild")
        .unwrap();
    assert_eq!(epoch_change["class"], "rebuild");
    assert_eq!(epoch_change["revision"]["previous_head"], after);
    assert_eq!(epoch_change["revision"]["basis"], Value::Null);
    assert_eq!(epoch_change["revision"]["head"], Value::Null);
    assert_eq!(epoch_change["trigger"]["kind"], "manual");
    assert_eq!(epoch_change["cost"]["tokens_billed_again"], 0);
    assert!(
        fixture
            .output(&["transitions", "--session", &chosen])
            .contains("Estimated tokens billed again 0")
    );
    let historical = fixture.json(&["diff", "revisions", &before, &after, "--session", &chosen]);
    assert_eq!(historical["replacements"], delta["replacements"]);
    let delta = fixture.json(&["diff", "revisions", &after, &rebuilt, "--session", &chosen]);
    assert_eq!(entry_ids(&delta["removed"]), vec![&json!(result)]);
    assert_eq!(entry_ids(&delta["added"]), vec![&json!(fresh)]);
    assert_eq!(delta["replacements"], json!([]));
}

#[test]
fn successor_diff_includes_work_before_the_succession_marker() {
    let fixture = Fixture::new();
    let store = Arc::new(ProjectStore::open(fixture.project(), Arc::new(ModelIndexer)).unwrap());
    let mut s = session(&store);
    let [_retained] = append_entries(&mut s);
    let old = enter(&mut s, "Check");
    let opening = s.state().context.head().unwrap().head_id().unwrap();
    let [work] = append_entries(&mut s);
    let at = s.event_ref(s.next_id());
    let scope_id = s.state().attempts.get(old).unwrap().scope_id;
    let successor = s
        .state()
        .scopes
        .get(scope_id)
        .unwrap()
        .successor(super::scope_draft(
            &s,
            "Check again",
            Declaration::Upfront,
            at,
        ));
    let attempt = s.next_id();
    let marker = s.next_id();
    let goal = s.next_id();
    let change = succeed(
        s.state(),
        Succeed {
            expected_head: s.state().head_revision_id,
            revision_id: s.next_id(),
            successor,
            attempt_id: attempt,
            marker_id: marker,
            revised_goal: content(&s, goal),
            reason_ref: None,
            operations: vec![],
            decision: accepted(&s, ProposalKind::Succeed, Some(old), at),
            trigger: None,
            defined_by: at,
        },
    )
    .unwrap();
    commit(&mut s, change);
    let [later] = append_entries(&mut s);
    let before = revision(&s);
    finish(&mut s, attempt);
    let after = revision(&s);
    let result = s.state().context.head().unwrap().head_id().unwrap();
    let covered = [opening, work, marker, goal, later];
    let diff = fixture.json(&["diff", "revisions", &before, &after]);
    assert_eq!(
        diff["replacements"],
        json!([
            {"kind":"scope_result","before":covered,"after":[result]}
        ])
    );
    let reverse = fixture.json(&["diff", "revisions", &after, &before]);
    assert_eq!(
        reverse["replacements"],
        json!([
            {"kind":"scope_result","before":[result],"after":covered}
        ])
    );
}

/// The frozen input of an invocation that sends `bytes`.
pub(super) fn input(
    s: &mut Session,
    bytes: &[u8],
    source_map: Option<ObjectRef>,
) -> InvocationInput {
    let [entry] = append_entries(s);
    InvocationInput {
        invocation_id: s.next_id(),
        context_revision_id: s
            .state()
            .head_revision_id
            .expect("selected fixture revision"),
        epoch_id: s.state().epoch_id.expect("fixture epoch"),
        preamble_ref: s
            .put_json(&RequestPreamble::default())
            .expect("store preamble"),
        observed_through_seq: s.head(),
        included_source_refs: vec![],
        control_revision_ref: s.event_ref(s.next_id()),
        adapter_id: "fixture".into(),
        adapter_version: "1".into(),
        wire_dialect: None,
        model_config_ref: s
            .put_json(&json!({"model":"fixture"}))
            .expect("store model settings"),
        request_ref: s.put(&MediaType::JSON, bytes).expect("store exact request"),
        source_map_ref: source_map,
        omitted_bound_content: vec![],
        cache_marks: Some(vec![EntryRef {
            session_id: s.id(),
            entry_id: entry,
        }]),
        reported_transformations_ref: None,
    }
}

pub(super) fn prepared(s: &mut Session, bytes: &[u8], source_map: Option<ObjectRef>) -> String {
    let input = input(s, bytes, source_map);
    let invocation_id = input.invocation_id;
    s.commit(vec![EventDraft::new(
        s.next_id(),
        ActorRef::Harness,
        Payload::InvocationPrepared(input),
    )])
    .expect("prepare invocation");
    invocation_id.to_string()
}

#[test]
fn invocation_input_diff_preserves_lexical_and_binary_changes_across_sessions() {
    let fixture = Fixture::new();
    let store = Arc::new(ProjectStore::open(fixture.project(), Arc::new(ModelIndexer)).unwrap());
    let mut first = session(&store);
    let before = prepared(&mut first, br#"{"n":0,"n":1}"#, None);
    let mut second = session(&store);
    let maps = second.put_json(&json!({})).unwrap();
    let after = prepared(&mut second, br#"{"n":0,"n":1.0}"#, Some(maps));
    // Exercise both the read-only projection and the journal fallback.
    store.load_session(first.id()).unwrap();
    let diff = fixture.json(&["diff", "invocations", &before, &after]);
    assert_eq!(diff["before"]["session_id"], json!(first.id()));
    assert_eq!(diff["after"]["session_id"], json!(second.id()));
    assert_eq!(
        diff["request"],
        json!({"offset":12,"removed":{"encoding":"utf-8","body":""},
        "added":{"encoding":"utf-8","body":".0"}})
    );
    let fields = diff["fields"].as_array().unwrap();
    assert!(fields.contains(&json!({"field":"source_map_ref","after":maps})));
    assert!(
        fields
            .iter()
            .all(|f| f["field"] != "adapter_id" && f["field"] != "status")
    );
    let binary = prepared(&mut second, b"{\"n\":0,\"n\":\xff}", None);
    let args = ["diff", "invocations", &before, &binary];
    assert_eq!(
        fixture.json(&args)["request"],
        json!({"offset":11,"removed":{"encoding":"utf-8","body":"1"},
        "added":{"encoding":"bytes","body":[255]}})
    );
    assert!(fixture.output(&args).contains("Request at byte 11"));
    let same = fixture.json(&["diff", "invocations", &before, &before]);
    assert_eq!(same["fields"], json!([]));
    assert!(same["request"].is_null());
    let err = fixture.run(&[
        "diff",
        "invocations",
        &before,
        &after,
        "--session",
        &first.id().to_string(),
    ]);
    assert_eq!(err.status.code(), Some(1));
    assert!(String::from_utf8(err.stderr).unwrap().contains(&after));
}
