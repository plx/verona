//! Estimated costs in the context view, epoch by epoch. Owned by #943.

use std::sync::Arc;

use serde_json::{Value, json};
use verona_content::{
    block::{ContentBlock, ToolResultBlock},
    item::Item,
};
use verona_core::{
    prepare::{RequestCosts, RequestPreamble},
    session::{Session, SessionEnv},
};
use verona_model::{
    entry::EntryBody,
    epoch::EpochReason,
    id::ObjectRef,
    invocation::WireDialect,
    policy::TransitionCost,
    rebuild::{Method, Rebuild, Style, rebuild},
    refs::EntryRef,
    revision::{Trigger, TriggerKind},
    transition::{Append, NewEntry, append},
};
use verona_permissions::provenance::mark_tool_results;
use verona_store::{catalog::ModelIndexer, layout::ProjectStore, objects::FsObjectStore};
use verona_tokens::{estimator::TokenEstimator, heuristic::HeuristicEstimator};

use super::{Fixture, NoProtocolGroups, cache, diffs, diffs::commit};

fn result(s: &Session, item: &Item) -> NewEntry {
    NewEntry::new(
        s.next_id(),
        EntryBody::Content {
            content_ref: s.put_json(item).expect("store tool result"),
            source_refs: vec![],
            origin_attempt_id: None,
            protocol_group_id: None,
        },
    )
}

/// Starts a new epoch that holds only `item` and whose preamble is stored
/// as `preamble`.
fn rebuild_with(s: &mut Session, item: &Item, preamble: ObjectRef) {
    let at = s.event_ref(s.next_id());
    let mut entry = result(s, item);
    let live = s.state().context.head().expect("live path").entries();
    entry.derived_from = live
        .iter()
        .map(|source| EntryRef {
            session_id: s.id(),
            entry_id: source.id(),
        })
        .collect();
    let command = Rebuild {
        from_revision: s.state().head_revision_id.expect("live revision"),
        to_epoch: s.next_id(),
        revision_id: s.next_id(),
        preamble_ref: preamble,
        reason: EpochReason::PreambleChange,
        style: Style::Selective,
        layout: vec![(entry, Method::Copy)],
        dropped: vec![],
        opened: vec![],
        closed: vec![],
        decision: None,
        trigger: Trigger {
            kind: TriggerKind::Manual,
            evidence: vec![],
        },
        focus_ref: None,
        cost: TransitionCost::default(),
        defined_by: at,
    };
    let transition = rebuild(s.state(), command, &NoProtocolGroups).expect("rebuild epoch");
    commit(s, transition);
}

fn only_cost(context: &Value) -> u64 {
    let [row] = context["entries"].as_array().expect("rows").as_slice() else {
        panic!("expected one entry: {context}")
    };
    row["estimated_tokens"].as_u64().expect("estimate")
}

#[test]
fn a_tool_result_costs_the_notice_only_in_an_epoch_that_labels_results() {
    let fixture = Fixture::new();
    let store = Arc::new(ProjectStore::open(fixture.project(), Arc::new(ModelIndexer)).unwrap());
    let env = SessionEnv::new(
        Arc::<ProjectStore>::clone(&store),
        Arc::<FsObjectStore>::clone(store.objects()),
    );
    let mut s = Session::create(env).unwrap();
    // Preambles stored before Verona labeled tool results have no label field.
    let unlabeled: RequestPreamble = serde_json::from_str(r#"{"system":[],"tools":[]}"#).unwrap();
    s.start_epoch(&unlabeled).unwrap();
    let mut item = Item::user(vec![
        ToolResultBlock::new("read-1", vec![ContentBlock::text("observed")]).into(),
    ]);
    let transition = append(
        s.state(),
        Append {
            expected_head: None,
            revision_id: s.next_id(),
            added: vec![result(&s, &item)],
            defined_by: s.event_ref(s.next_id()),
        },
    )
    .unwrap();
    commit(&mut s, transition);
    let first = s.state().head_revision_id.unwrap().to_string();
    // No invocation has used the new epoch yet.
    let labeled = s.put_json(&RequestPreamble::default()).unwrap();
    rebuild_with(&mut s, &item, labeled);

    let cost = |item: &Item| RequestCosts::item_tokens(item, &HeuristicEstimator::default()).get();
    assert_eq!(
        only_cost(&fixture.json(&["context", "--revision", &first])),
        cost(&item)
    );
    mark_tool_results(&mut item);
    let current = fixture.json(&["context"]);
    assert_eq!(only_cost(&current), cost(&item));
    assert_eq!(current["preparation_error"], Value::Null);

    let error = fails_without(&fixture, &store, labeled);
    assert!(error.contains("counting the entries"), "{error}");
}

#[test]
fn missing_model_settings_are_an_error_and_not_a_different_estimate() {
    let fixture = Fixture::new();
    let store = Arc::new(ProjectStore::open(fixture.project(), Arc::new(ModelIndexer)).unwrap());
    let mut s = diffs::session(&store);
    let dialect = Some(WireDialect::Messages);
    let model = "claude-haiku-5-5";
    cache::answered(&mut s, "anthropic", dialect, model, &json!({}), (0, 0));
    let estimator = &fixture.json(&["context"])["estimator"];
    assert_ne!(estimator, HeuristicEstimator::default().family().as_str());

    let answered = s.state().invocations.records().next().unwrap();
    fails_without(&fixture, &store, answered.input.model_config_ref);
}

/// Deletes `object` and returns the error the context view then prints.
fn fails_without(fixture: &Fixture, store: &ProjectStore, object: ObjectRef) -> String {
    std::fs::remove_file(store.objects().object_path(object.as_digest())).unwrap();
    let failed = fixture.run(&["context"]);
    assert_eq!(failed.status.code(), Some(1));
    let error = String::from_utf8(failed.stderr).unwrap();
    assert!(error.contains(&object.as_digest().to_string()), "{error}");
    error
}
