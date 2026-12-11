//! Responses call matching, tree cuts, and canonical validation parity (#220).

use super::*;
use proptest::prelude::*;
use serde_json::json;
use verona_content::block::{ToolCallBlock, ToolResultBlock};
use verona_model::cut::LegalCut;
use verona_model::entry::{EntryBase, Retention};
use verona_model::id::{IdGen, ObjectRef, SequentialIdGen};
use verona_model::refs::{EntryRef, EventRef};
use verona_model::tree::EntryTree;
use verona_provider::request::{CanonicalRequest, RequestItem};

fn calls(ids: &[&str]) -> Item {
    Item::assistant(
        ids.iter()
            .map(|id| ToolCallBlock::new(*id, "read", json!({})).into())
            .collect(),
    )
}

fn result(id: &str) -> Item {
    Item::user(vec![
        ToolResultBlock::new(id, vec![ContentBlock::text("done")]).into(),
    ])
}

#[test]
fn only_the_target_round_must_finish_and_an_outside_result_can_answer_it() {
    let ids = SequentialIdGen::new();
    let target = Some(ids.next_id());
    let other = Some(ids.next_id());
    let batch = calls(&["a", "b"]);
    let pending = calls(&["elsewhere"]);
    let user = Item::text(Role::User, "separate user message");
    let a = result("a");
    let b = result("b");
    let sequence = [
        (target, &batch),
        (other, &pending),
        (None, &user),
        (target, &b),
        (None, &a),
    ];
    assert!(group_complete_in(target.unwrap(), sequence));
    assert!(!group_complete_in(other.unwrap(), sequence));
    assert_eq!(invalid_prefix_item(sequence), None);
    let mut foreign = sequence;
    foreign[4].0 = other;
    assert!(!group_complete_in(target.unwrap(), foreign));
    assert_eq!(invalid_prefix_item(foreign), Some(4));
    assert!(!trace_rounds_complete(&[&batch, &b, &a, &a]));
    assert!(!trace_rounds_complete(&[&a, &batch, &b]));
}

#[test]
fn legal_cut_checks_removed_answers_added_results_and_open_copies() {
    let ids = SequentialIdGen::new();
    let epoch = ids.next_id();
    let group = ids.next_id();
    let event = EventRef {
        session_id: ids.next_id(),
        event_id: ids.next_id(),
    };
    let entry = |parent, group| ContextEntry {
        base: EntryBase {
            id: ids.next_id(),
            epoch_id: epoch,
            parent,
            retention: Retention::Region,
            derived_from: vec![],
            defined_by: event,
        },
        body: EntryBody::Content {
            content_ref: ObjectRef::of(b"content"),
            source_refs: vec![],
            origin_attempt_id: None,
            protocol_group_id: group,
        },
    };
    let call = entry(None, Some(group));
    let answer = entry(Some(call.id()), Some(group));
    let tail = entry(Some(answer.id()), None);
    let replacement = entry(Some(call.id()), None);
    let orphan = entry(None, None);
    let mut copy = entry(None, Some(group));
    copy.base.derived_from.push(EntryRef {
        session_id: event.session_id,
        entry_id: call.id(),
    });
    let materialized = HashMap::from([
        (call.id(), calls(&["call"])),
        (answer.id(), result("call")),
        (tail.id(), Item::text(Role::User, "next")),
        (replacement.id(), result("call")),
        (orphan.id(), result("call")),
        (copy.id(), calls(&["call"])),
    ]);
    let rules = ResponsesRules::new(&materialized);
    let mut tree = EntryTree::new(epoch);
    let live = tree
        .extend(&tree.root(), vec![call.clone(), answer.clone(), tail])
        .unwrap();
    let cut = |after, added| LegalCut::validate(&tree, &live, after, added, &rules);
    assert!(
        matches!(cut(Some(call.id()),vec![]),Err(CutError::DividesProtocolGroup { group:g }) if g==group)
    );
    assert!(cut(Some(call.id()), vec![replacement]).is_ok());
    assert!(cut(Some(answer.id()), vec![]).is_ok());
    assert!(cut(None, vec![]).is_ok());
    assert!(
        matches!(cut(None,vec![orphan.clone()]),Err(CutError::ProtocolInput{entry,..}) if entry==orphan.id())
    );
    assert!(
        matches!(cut(None,vec![copy.clone()]),Err(CutError::CopyInOpenGroup{entry,..}) if entry==copy.id())
    );
    let mut missing = materialized;
    missing.remove(&call.id());
    assert!(
        matches!(ResponsesRules::new(&missing).check_sequence(&live.entries()),Err(CutError::ProtocolInput{entry,..}) if entry==call.id())
    );
}

proptest! {
    // For validly shaped text, call and result items, the Responses cut rule
    // for a complete trace must agree with request lowering's protocol gate.
    #[test]
    fn complete_trace_agrees_with_canonical_validation(actions in prop::collection::vec((0u8..5,0u8..5),0..35)) {
        let mut request = CanonicalRequest::new("fixture");
        for (index,(kind,id)) in actions.iter().enumerate() {
            let id = id.to_string();
            let mut item = match kind {0 | 3 => calls(&[&id]), 1 | 4 => result(&id), _ => Item::text(Role::User, "intervening text")};
            if *kind == 3 {item.role=Role::User;}
            if *kind == 4 {item.role=Role::Assistant;}
            request.items.push(RequestItem::new(index.to_string(),item));
        }
        let items:Vec<_>=request.items.iter().map(|i|&i.item).collect();
        prop_assert_eq!(trace_rounds_complete(&items),request.validate().is_ok());
    }
    #[test]
    fn result_order_does_not_change_a_complete_parallel_round(keys in prop::collection::vec(any::<u16>(),1..24)) {
        let ids=SequentialIdGen::new();
        let group=ids.next_id();
        let names:Vec<_>=(0..keys.len()).map(|n|n.to_string()).collect();
        let mut order:Vec<_>=(0..keys.len()).collect();
        order.sort_by_key(|&n|keys[n]);
        let mut items=vec![calls(&names.iter().map(String::as_str).collect::<Vec<_>>())];
        items.extend(order.iter().map(|&n|result(&names[n])));
        prop_assert!(group_complete_in(group,items.iter().map(|i|(Some(group),i))));
        items.pop();
        prop_assert!(!group_complete_in(group,items.iter().map(|i|(Some(group),i))));
    }
}
