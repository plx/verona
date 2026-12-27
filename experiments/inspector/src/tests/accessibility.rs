//! Projection, actions and evidence for the local semantic host (#144).
use super::*;
use crate::access::{Action, Adapter, Disconnected, Tree};
use std::{collections::HashMap, path::PathBuf};
use tui_lipan::automation::AutomationStep as Step;

fn validate(a: &Adapter, t: &Tree) {
    let snapshot = a.session.snapshot();
    assert_eq!(t.generation, snapshot.semantics.generation);
    assert_eq!(t.viewport.width, snapshot.frame.width);
    assert_eq!(t.viewport.height, snapshot.frame.height);
    let index: HashMap<_, _> = t
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();
    assert_eq!(index.len(), t.nodes.len(), "duplicate ID");
    assert_eq!(t.nodes.iter().filter(|n| n.focused).count(), 1);
    assert!(t.nodes.iter().any(|n| n.focused && n.enabled && n.visible));
    for node in &t.nodes {
        if let Some(parent) = &node.parent {
            assert!(index[parent.as_str()].children.contains(&node.id));
        } else {
            assert_eq!(node.id, "application")
        }
        for child in &node.children {
            assert_eq!(
                index[child.as_str()].parent.as_deref(),
                Some(node.id.as_str())
            );
        }
        if node.visible {
            let b = node.visible_bounds;
            assert!(b.x >= 0 && b.y >= 0 && b.width > 0 && b.height > 0);
            assert!(
                b.x as u16 + b.width <= t.viewport.width
                    && b.y as u16 + b.height <= t.viewport.height
            );
        }
        if index.contains_key("dialog") && node.modal_owner.is_none() {
            assert!(
                node.actions.is_empty()
                    && node.native_actions.is_empty()
                    && !node.enabled
                    && !node.focused,
                "{node:#?}"
            );
        }
        if let Some(pos) = node.position {
            assert!((1..=node.total.unwrap()).contains(&pos));
        }
    }
    assert!(!serde_json::to_string(t).unwrap().contains("VT_PRIVATE_"));
    assert!(!snapshot.frame.plain_text().contains("VT_PRIVATE_"));
}

fn capture(a: &Adapter, stem: &str, focus: &str, view: &str, n: usize, selected: &str) {
    let tree = a.tree();
    validate(a, &tree);
    assert_eq!(tree.selected.as_deref(), Some(selected));
    assert_eq!((tree.view, tree.at), (view, Some(seq(n))));
    assert_eq!((tree.viewport.width, tree.viewport.height), (96, 28));
    let owner = tree.nodes.iter().find(|n| n.focused).unwrap();
    assert_eq!(owner.id, focus);
    assert_eq!(
        owner.modal_owner.as_deref(),
        (stem == "help").then_some("dialog")
    );
    assert_eq!(
        tree.nodes
            .iter()
            .any(|n| n.id == "dialog" && n.role == "Dialog"),
        stem == "help"
    );
    let item = tree
        .nodes
        .iter()
        .find(|n| n.id == selected)
        .expect("selected in tree");
    assert_eq!(item.selected, Some(true));
    assert!(item.visible);
    save(a, stem, &tree);
}

fn save(a: &Adapter, stem: &str, tree: &Tree) {
    if let Some(dir) = test_option("INSPECTOR_EVIDENCE") {
        let dir = PathBuf::from(dir).join("semantics");
        std::fs::create_dir_all(&dir).unwrap();
        let evidence =
            serde_json::json!({"snapshot":tree,"screen":a.session.snapshot().frame.plain_text()});
        std::fs::write(
            dir.join(format!("{stem}.json")),
            serde_json::to_vec_pretty(&evidence).unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn comparison_toggle_belongs_to_the_committed_dialog() {
    let mut a = Adapter::new(inspector(GATE), 96, 28).unwrap();
    let id = "recorded/changes";
    let check = |a: &Adapter, checked: bool, stem: &str, text: &str, focus: &str| {
        let tree = a.tree();
        validate(a, &tree);
        assert_eq!(tree.at, Some(seq(12)));
        let node = tree.nodes.iter().find(|n| n.id == id).unwrap();
        assert_eq!(node.role, "Checkbox");
        assert_eq!(node.name, "Changes since previous event");
        assert_eq!(node.modal_owner.as_deref(), Some("dialog"));
        assert_eq!(node.checked, Some(checked));
        assert_eq!(node.actions, [Action::Toggle]);
        assert!(tree.nodes.iter().any(|n| n.focused && n.id == focus));
        let screen = a.session.snapshot().frame.plain_text();
        assert!(screen.contains(text), "{screen}");
        let y = usize::try_from(node.visible_bounds.y).unwrap();
        let checkbox = screen.lines().nth(y).unwrap();
        assert!(
            checkbox.contains(if checked { "[x] v" } else { "[ ] v" }),
            "{screen}"
        );
        save(a, stem, &tree);
        tree.generation
    };
    a.step(Step::type_text("2g12")).unwrap();
    a.step(Step::key(press(KeyCode::Enter))).unwrap();
    a.step(Step::type_text("i")).unwrap();
    let off = check(&a, false, "recorded", "Applied layers", "choices");
    a.step(Step::type_text("v")).unwrap();
    let on = check(&a, true, "changes", "default → accept-edits", "notes");
    assert!(!a.request(off, id, Action::Toggle).unwrap());
    assert!(a.request(on, id, Action::Toggle).unwrap());
    let back = check(&a, false, "recorded-back", "Applied layers", "choices");
    assert!(a.request(back, id, Action::Toggle).unwrap());
    check(&a, true, "changes-by-id", "Added #12", "notes");
    a.step(Step::key(press(KeyCode::Esc))).unwrap();
    let closed = a.tree();
    validate(&a, &closed);
    assert!(closed.nodes.iter().any(|n| n.focused && n.id == "list"));
    assert!(!a.request(closed.generation, id, Action::Toggle).unwrap());
}

#[test]
fn six_committed_frames() {
    let mut a = Adapter::new(inspector(GATE), 96, 28).unwrap();
    a.publish(&mut Disconnected);
    let enter = || Step::key(press(KeyCode::Enter));
    let escape = || Step::key(press(KeyCode::Esc));
    a.step(Step::type_text("/budgets.session.tokens")).unwrap();
    a.step(enter()).unwrap();
    a.step(enter()).unwrap();
    capture(&a, "budget", "detail", "Settings", 24, "key/budget");
    a.step(escape()).unwrap();
    a.step(Step::type_text("2")).unwrap();
    capture(&a, "resolved", "list", "Resolved", 24, "card/request");
    a.step(Step::type_text("g15")).unwrap();
    a.step(enter()).unwrap();
    capture(&a, "retry", "list", "Resolved", 15, "card/request");
    let tree = a.tree();
    assert!(tree.nodes.iter().any(|n| n.role == "Status"
        && n.live == "Polite"
        && n.name.contains("Event 15, permission mode plan")));
    a.step(Step::type_text("3")).unwrap();
    capture(&a, "journal", "list", "Journal", 15, "event/15");
    let before = a.session.snapshot().frame.clone();
    a.step(Step::type_text("?")).unwrap();
    capture(&a, "help", "notes", "Journal", 15, "event/15");
    a.step(escape()).unwrap();
    capture(&a, "restored", "list", "Journal", 15, "event/15");
    assert_eq!(a.session.snapshot().frame.plain_text(), before.plain_text());
}

#[test]
fn focus_activate_and_refuse_stale() {
    let mut a = Adapter::new(inspector(GATE), 96, 28).unwrap();
    let initial = a.tree();
    assert!(
        a.request(initial.generation, "detail", Action::Focus)
            .unwrap()
    );
    let tree = a.tree();
    assert!(tree.nodes.iter().any(|n| n.id == "detail" && n.focused));
    assert!(a.request(tree.generation, "list", Action::Focus).unwrap());
    let before = a.tree();
    let id = "key/effort";
    assert!(before.nodes.iter().any(|n| n.id == id));
    a.step(Step::type_text("/session.tokens")).unwrap();
    a.step(Step::key(press(KeyCode::Enter))).unwrap();
    let next = a.tree();
    assert!(!a.request(before.generation, id, Action::Activate).unwrap());
    assert!(!a.request(next.generation, id, Action::Activate).unwrap());
    assert!(
        a.request(next.generation, "key/budget", Action::Activate)
            .unwrap()
    );
    let expanded = a.tree();
    assert!(
        expanded
            .nodes
            .iter()
            .any(|n| n.id == "key/budget" && n.expanded == Some(true))
    );
    assert!(expanded.nodes.iter().any(|n| n.id == "detail" && n.focused));
    assert!(
        a.session
            .snapshot()
            .frame
            .plain_text()
            .contains("host only")
    );
    a.step(Step::type_text("?")).unwrap();
    assert!(
        !a.request(a.tree().generation, "key/budget", Action::Activate)
            .unwrap()
    );
}

#[test]
fn no_future_or_private_nodes() {
    let mut a = Adapter::new(inspector(GATE), 96, 28).unwrap();
    a.step(Step::type_text("2g10")).unwrap();
    a.step(Step::key(press(KeyCode::Enter))).unwrap();
    let t = a.tree();
    validate(&a, &t);
    let tree = serde_json::to_string(&t).unwrap();
    assert!(tree.contains("In progress"));
    for future in [
        "West gate confirmed",
        "West entrance review",
        "The note says north gate",
        "card/read",
        "card/final",
    ] {
        assert!(!tree.contains(future));
        assert!(
            !a.session
                .snapshot()
                .semantics
                .root
                .searchable_text()
                .contains(future)
        );
    }
    a.step(Step::type_text("1/credentials.openai.env")).unwrap();
    a.step(Step::key(press(KeyCode::Enter))).unwrap();
    a.step(Step::key(press(KeyCode::Enter))).unwrap();
    validate(&a, &a.tree());
    assert!(
        serde_json::to_string(&a.tree())
            .unwrap()
            .contains("redacted")
    );
}

#[test]
fn virtual_position_and_id_after_filter() {
    let mut a = Adapter::new(inspector(GATE), 96, 28).unwrap();
    assert!(
        a.request(a.tree().generation, "view/journal", Action::Activate)
            .unwrap()
    );
    let original = a.tree();
    validate(&a, &original);
    let target = original.nodes.iter().find(|n| n.id == "event/14").unwrap();
    assert_eq!((target.position, target.total), (Some(14), Some(24)));
    assert!(
        a.request(original.generation, "event/14", Action::Select)
            .unwrap()
    );
    let selected = a.tree();
    assert_eq!(selected.selected.as_deref(), Some("event/14"));
    assert_eq!(selected.at, Some(seq(24)));
    a.step(Step::type_text("/config.applied")).unwrap();
    assert!(
        !a.request(a.tree().generation, "event/14", Action::Activate)
            .unwrap()
    );
    a.step(Step::key(press(KeyCode::Enter))).unwrap();
    let filtered = a.tree();
    let current = filtered.nodes.iter().find(|n| n.id == target.id).unwrap();
    assert_eq!((current.position, current.total), (Some(4), Some(4)));
    assert_eq!(current.name, target.name);
    assert_ne!(current.bounds, target.bounds);
    assert!(
        !a.request(original.generation, &target.id, Action::Activate)
            .unwrap()
    );
    assert!(
        a.request(filtered.generation, &target.id, Action::Activate)
            .unwrap()
    );
    let applied = a.tree();
    assert_eq!(applied.at, Some(seq(14)));
    assert_eq!(applied.view, "Resolved");
    assert!(a.session.snapshot().frame.plain_text().contains("14/24"));
}
