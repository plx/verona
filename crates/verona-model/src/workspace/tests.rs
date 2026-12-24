//! Rewinds, replay and lazy workspace observations (#242).

use std::{cell::Cell, collections::BTreeMap};

use proptest::prelude::*;
use serde_json::json;
use verona_content::block::ContentBlock;

use super::*;
use crate::{
    fold::harness::{Rules, Session, id, obj, ses},
    proposal::ProposalKind,
    revision::TriggerKind,
};

#[derive(Debug, Default)]
struct Evidence {
    files: String,
    captures: u32,
    comparisons: Cell<u32>,
    unavailable: bool,
    skipped: Option<ObjectRef>,
    /// The model may see no path.
    hidden: bool,
}

impl Evidence {
    fn list(&self, paths: &[&str]) -> Option<Vec<String>> {
        let shown = if self.hidden { &[] } else { paths };
        (!self.unavailable).then(|| shown.iter().map(ToString::to_string).collect())
    }
}

impl Workspace for Evidence {
    fn capture(&mut self, at: EventRef) -> Option<WorkspaceRef> {
        self.captures += 1;
        (!self.unavailable).then(|| WorkspaceRef {
            id: id(self.captures.into()),
            kind: "git_tree".into(),
            reference: self.files.clone(),
            skipped_ref: self.skipped,
            taken_at: at,
        })
    }

    fn changed_paths(&self, _: &WorkspaceRef, _: &WorkspaceRef) -> Option<Vec<String>> {
        self.comparisons.set(self.comparisons.get() + 1);
        self.list(&["src/main.rs", "two\nlines"])
    }

    fn skipped_paths(&self, _: &WorkspaceRef) -> Option<Vec<String>> {
        self.list(&["large.bin"])
    }
}

fn cut(s: &Session) -> ContextCheckpoint {
    let entry = s.live_entries().pop().expect("fixture has an entry");
    ContextCheckpoint {
        id: s.ids.next_id(),
        epoch_id: entry.base.epoch_id,
        after: Some(entry.id()),
        label: Some("Before edits".into()),
        defined_by: entry.base.defined_by,
    }
}

fn command(s: &Session, cp: &WorkspaceCheckpoint) -> Rewind {
    Rewind {
        expected_head: s.head(),
        revision_id: s.ids.next_id(),
        after: cp.checkpoint.after,
        checkpoint: Some(cp.checkpoint.id),
        lessons: vec![s.content("retain this lesson")],
        operations: BTreeMap::new(),
        decision: s.accept(ProposalKind::Rewind, s.stack().last().copied()),
        trigger: s.trigger(TriggerKind::Manual),
        cost: None,
        defined_by: s.next_at(),
    }
}

fn message(bytes: &[u8]) -> String {
    let item: Item = serde_json::from_slice(bytes).expect("canonical notice");
    let [ContentBlock::Text(block)] = &item.content[..] else {
        panic!("expected one notice")
    };
    block.text.clone()
}

#[test]
fn rewind_keeps_file_edits_and_replays_a_sourced_notice_in_the_retained_attempt() {
    let mut s = Session::new();
    let attempt = s.enter("check the example");
    s.work(1);
    let mut tracker = Tracker::default();
    let mut workspace = Evidence {
        files: "before".into(),
        skipped: Some(obj("skipped")),
        ..Default::default()
    };
    let saved = tracker.checkpoint(&mut workspace, cut(&s));
    let old = saved.workspace_ref.clone().unwrap();
    let value = serde_json::to_value(&saved).unwrap();
    assert_eq!(
        value["workspace_ref"],
        json!({
            "id":old.id, "kind":"git_tree", "ref":"before",
            "taken_at":saved.checkpoint.defined_by, "skipped_ref":obj("skipped"),
        })
    );
    let saved: WorkspaceCheckpoint = serde_json::from_value(value).unwrap();
    let removed = s.work(1)[0];
    workspace.files = "after".into();
    tracker.files_may_have_changed();
    let now = tracker.observe(&mut workspace, cut(&s).defined_by).unwrap();
    let cmd = command(&s, &saved);
    let lesson = cmd.lessons[0].id;
    let planned = saved
        .rewind(&s.state, cmd, Some(&now), &workspace, &Rules, &s.ids)
        .unwrap();
    let notice = planned.notice.unwrap();
    let text = message(&notice);
    assert!(text.contains("differs") && text.contains("src/main.rs"));
    assert!(text.contains("large.bin") && text.contains("not covered"));
    assert!(text.contains(r"two\nlines"));
    let transition = s.commit_transition(planned.transition);
    assert_eq!(transition.checkpoint, Some(saved.checkpoint.id));
    assert_eq!(transition.entries[0].id(), lesson);
    assert!(!s.live().contains(&removed));
    assert_eq!(s.stack(), [attempt]);
    let EntryBody::Content {
        content_ref,
        source_refs,
        origin_attempt_id,
        ..
    } = &transition.entries[1].body
    else {
        panic!("notice entry")
    };
    assert_eq!(*origin_attempt_id, Some(attempt));
    assert_eq!(*content_ref, ObjectRef::of(&notice));
    assert_eq!(
        *source_refs,
        [
            SourceRef::Event {
                event: old.taken_at
            },
            SourceRef::Object {
                object: obj("skipped")
            },
            SourceRef::Event {
                event: now.taken_at
            },
        ]
    );
    assert_eq!(s.replay(), s.state);
    assert_eq!(workspace.files, "after");
    assert_eq!(workspace.comparisons.get(), 1);
}

#[test]
fn an_unavailable_capture_or_an_unrelated_observation_never_means_no_drift() {
    let mut s = Session::new();
    s.work(1);
    let mut tracker = Tracker::default();
    let mut workspace = Evidence {
        files: "same".into(),
        ..Default::default()
    };
    let cp = tracker.checkpoint(&mut workspace, cut(&s));
    s.work(1);
    let mut now = workspace.capture(cut(&s).defined_by).unwrap();
    assert!(cp.notice(Some(&now), &workspace).unwrap().is_none());
    now.kind = "another_store".into();
    assert!(message(&cp.notice(Some(&now), &workspace).unwrap().unwrap().0).contains("unknown"));
    now.kind = "git_tree".into();
    now.taken_at.session_id = id(900);
    assert!(message(&cp.notice(Some(&now), &workspace).unwrap().unwrap().0).contains("unknown"));
    tracker.files_may_have_changed();
    workspace.unavailable = true;
    let current = tracker.observe(&mut workspace, cut(&s).defined_by);
    assert_eq!(current, None);
    let planned = cp
        .rewind(
            &s.state,
            command(&s, &cp),
            current.as_ref(),
            &workspace,
            &Rules,
            &s.ids,
        )
        .unwrap();
    assert!(message(&planned.notice.unwrap()).contains("unknown"));
    s.commit_transition(planned.transition);
    assert_eq!(s.replay(), s.state);
    assert_eq!(workspace.comparisons.get(), 0);
    let missing = tracker.checkpoint(&mut workspace, cut(&s));
    assert!(
        serde_json::to_value(&missing)
            .unwrap()
            .get("workspace_ref")
            .is_none()
    );
}

#[test]
fn unchanged_and_undiffable_references_take_distinct_rewind_paths() {
    for changed in [false, true] {
        let mut s = Session::new();
        s.work(1);
        let mut workspace = Evidence {
            files: "before".into(),
            ..Default::default()
        };
        let mut tracker = Tracker::default();
        let opened = tracker.observe(&mut workspace, cut(&s).defined_by).unwrap();
        s.work(1);
        let cp = tracker.checkpoint(&mut workspace, cut(&s));
        assert_eq!(cp.workspace_ref.as_ref(), Some(&opened));
        assert_ne!(opened.taken_at, cp.checkpoint.defined_by);
        s.work(1);
        if changed {
            workspace.files = "after".into();
            tracker.files_may_have_changed();
        }
        let latest = tracker.observe(&mut workspace, cut(&s).defined_by).unwrap();
        workspace.unavailable = true;
        let plan = cp
            .rewind(
                &s.state,
                command(&s, &cp),
                Some(&latest),
                &workspace,
                &Rules,
                &s.ids,
            )
            .unwrap();
        assert_eq!(workspace.comparisons.get(), u32::from(changed));
        assert_eq!(plan.transition.entries.len(), if changed { 2 } else { 1 });
        if changed {
            let text = message(&plan.notice.unwrap());
            assert!(text.contains("differs") && text.contains("paths are unavailable"));
            let EntryBody::Content { source_refs, .. } = &plan.transition.entries[1].body else {
                panic!("expected drift notice");
            };
            assert_eq!(
                *source_refs,
                [
                    SourceRef::Event {
                        event: cp.checkpoint.defined_by
                    },
                    SourceRef::Event {
                        event: opened.taken_at
                    },
                    SourceRef::Event {
                        event: latest.taken_at
                    },
                ]
            );
        } else {
            assert_eq!(plan.notice, None);
        }
        s.commit_transition(plan.transition);
        assert_eq!(s.replay(), s.state);
    }
}

/// An empty list would say that something hidden changed or was skipped (#1374).
#[test]
fn a_notice_says_nothing_of_paths_that_the_model_may_not_see() {
    let mut s = Session::new();
    s.work(1);
    let mut workspace = Evidence {
        files: "before".into(),
        skipped: Some(obj("skipped")),
        ..Default::default()
    };
    let cp = Tracker::default().checkpoint(&mut workspace, cut(&s));
    workspace.files = "after".into();
    let now = workspace.capture(cp.checkpoint.defined_by).unwrap();
    let notice = |workspace: &Evidence, now: &WorkspaceRef| {
        let notice = cp.notice(Some(now), workspace).unwrap();
        notice.map(|(bytes, sources)| (message(&bytes), sources))
    };
    let skipped = SourceRef::Object {
        object: obj("skipped"),
    };

    workspace.hidden = true;
    assert_eq!(notice(&workspace, &now), None);
    // The rewind still says that drift is unknown, and not that files were
    // skipped.
    let mut incomparable = now.clone();
    incomparable.kind = "another_store".into();
    let (text, sources) = notice(&workspace, &incomparable).unwrap();
    assert!(text.contains("drift is unknown"), "{text}");
    assert!(!text.contains("skipped"), "{text}");
    assert!(!sources.contains(&skipped));

    workspace.unavailable = true;
    let (text, sources) = notice(&workspace, &now).unwrap();
    assert!(
        text.contains("The changed paths are unavailable."),
        "{text}"
    );
    assert!(
        text.contains("The skipped paths are unavailable."),
        "{text}"
    );
    assert!(sources.contains(&skipped));
}

#[test]
fn the_selected_checkpoint_must_match_the_session_epoch_and_cut() {
    let mut s = Session::new();
    s.work(1);
    let mut workspace = Evidence::default();
    let cp = Tracker::default().checkpoint(&mut workspace, cut(&s));
    s.work(1);
    let input = command(&s, &cp);
    for mismatch in ["id", "session", "epoch", "after"] {
        let mut other = cp.clone();
        match mismatch {
            "id" => other.checkpoint.id = s.ids.next_id(),
            "session" => other.checkpoint.defined_by.session_id = id(900),
            "epoch" => other.checkpoint.epoch_id = s.ids.next_id(),
            _ => other.checkpoint.after = None,
        }
        assert!(
            other
                .rewind(&s.state, input.clone(), None, &workspace, &Rules, &s.ids)
                .is_err()
        );
    }
}

proptest! {
    #[test]
    fn capture_only_at_the_first_boundary_after_a_possible_change(
        changes in prop::collection::vec(any::<bool>(), 1..80)
    ) {
        let mut workspace = Evidence { files: "fixed".into(), ..Default::default() };
        let mut tracker = Tracker::default();
        let mut expected = 0_u32;
        for (i, changed) in changes.iter().enumerate() {
            if *changed {
                tracker.files_may_have_changed();
                tracker.files_may_have_changed();
            }
            prop_assert_eq!(workspace.captures, expected);
            if i == 0 || *changed {
                expected += 1;
            }
            let at = EventRef { session_id: ses(), event_id: id((i+1) as u128) };
            let reference = tracker.observe(&mut workspace, at).unwrap();
            prop_assert_eq!(reference.id, id(expected.into()));
            prop_assert_eq!(workspace.captures, expected);
        }
    }
}
