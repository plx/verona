//! Scope-local and rederivable capability placement, data model spec 11.1–11.2 (#217).

#![cfg(test)]

use proptest::prelude::*;
use verona_model::{
    capability::{Index, Manual, active, plan_hoist},
    entry::{CapabilityAction, ContextEntry, EntryBase, EntryBody, Retention},
    id::{AttemptId, IdGen, ObjectRef, SequentialIdGen, SessionId},
    refs::EventRef,
    tree::{EntryTree, Path},
};

struct History {
    ids: SequentialIdGen,
    tree: EntryTree,
    session: SessionId,
}

impl History {
    fn new() -> Self {
        let ids = SequentialIdGen::new();
        Self {
            tree: EntryTree::new(ids.next_id()),
            session: ids.next_id(),
            ids,
        }
    }
    fn push(&mut self, from: &Path, body: EntryBody, retention: Retention) -> Path {
        let contents = ContextEntry {
            base: EntryBase {
                id: self.ids.next_id(),
                epoch_id: self.tree.epoch_id(),
                parent: from.head_id(),
                retention,
                derived_from: Vec::new(),
                defined_by: EventRef {
                    session_id: self.session,
                    event_id: self.ids.next_id(),
                },
            },
            body,
        };
        self.tree
            .extend(from, vec![contents])
            .expect("valid fixture path")
    }
    fn open(&mut self, from: &Path) -> (AttemptId, Path) {
        let attempt_id = self.ids.next_id();
        (
            attempt_id,
            self.push(from, EntryBody::ScopeOpen { attempt_id }, Retention::Region),
        )
    }
    fn change(
        &mut self,
        from: &Path,
        reference: ObjectRef,
        action: CapabilityAction,
        retention: Retention,
    ) -> Path {
        self.push(
            from,
            EntryBody::Capability {
                action,
                capability_ref: reference,
            },
            retention,
        )
    }
}

#[test]
fn nearest_shared_region_gets_one_rebuild_copy_with_both_sources() {
    let mut history = History::new();
    let root = Path::empty(history.tree.epoch_id());
    let (enclosing, outer) = history.open(&root);
    let (_, left) = history.open(&outer);
    let (_, right) = history.open(&outer);
    let guide = ObjectRef::of(b"guide");
    let trigger = ObjectRef::of(b"component glob");
    let lifetime = Retention::Rederivable {
        trigger_ref: trigger,
    };
    let left = history.change(&left, guide, CapabilityAction::Add, lifetime);
    let right = history.change(&right, guide, CapabilityAction::Add, lifetime);
    let plan = plan_hoist(&[&left, &left, &right], guide, trigger)
        .unwrap()
        .unwrap();
    assert_eq!(plan.region, Some(enclosing));
    assert_eq!(plan.sources.len(), 2);
    let copied = plan.copy(history.ids.next_id());
    assert_eq!(copied.retention, lifetime);
    assert_eq!(copied.derived_from, plan.sources);
    assert_eq!(
        copied.body,
        EntryBody::Capability {
            action: CapabilityAction::Add,
            capability_ref: guide
        }
    );
    assert!(active(&outer).is_empty());
    assert!(active(&left).contains(&guide));
    assert!(
        plan_hoist(&[&left, &left], guide, trigger)
            .unwrap()
            .is_none()
    );
    let disabled = history.change(&right, guide, CapabilityAction::Remove, lifetime);
    assert!(
        plan_hoist(&[&left, &disabled], guide, trigger)
            .unwrap()
            .is_none()
    );
    let different = history.change(&outer, guide, CapabilityAction::Add, Retention::Region);
    assert!(
        plan_hoist(&[&left, &right, &different], guide, trigger)
            .unwrap()
            .is_none()
    );
}

#[test]
fn index_has_no_bodies_and_rejects_duplicate_or_multiline_entries() {
    let mut index = Index::default();
    let manual = Manual {
        name: "summary".into(),
        description: "Summarize logs.".into(),
        body: "secret detail".into(),
    };
    let digest = ObjectRef::of(b"source");
    index.insert(&manual, digest).unwrap();
    assert_eq!(index.lines(), "summary: Summarize logs.");
    assert!(index.insert(&manual, ObjectRef::of(b"change")).is_err());
    assert_eq!(index.get("summary").unwrap().reference, digest);
    assert!(
        index
            .insert(
                &Manual {
                    description: "multiple\u{2028}lines".into(),
                    ..manual
                },
                digest
            )
            .is_err()
    );
}

proptest! {
    #[test]
    fn selecting_a_prefix_uses_only_its_latest_load_or_removal(ops in prop::collection::vec((0u8..6,any::<bool>()),0..48), cut in any::<usize>()) {
        let mut history = History::new();
        let mut paths = vec![Path::empty(history.tree.epoch_id())];
        for &(key, enabled) in &ops {
            let path = history.change(paths.last().unwrap(),ObjectRef::of(&[key]),if enabled {CapabilityAction::Add} else {CapabilityAction::Remove}, Retention::Region);
            paths.push(path);
        }
        let cut = cut % paths.len();
        let selected = active(&paths[cut]);
        for key in 0u8..6 {
            let expected = ops[..cut].iter().rev().find(|(k,_)| *k == key).is_some_and(|(_,on)|*on);
            prop_assert_eq!(selected.contains(&ObjectRef::of(&[key])),expected);
        }
    }
}
