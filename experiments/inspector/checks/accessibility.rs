//! Inspect live semantic frames and dispatch actions by ID (#144).

use serde_json::{Value, json};
use std::{collections::HashSet, fs};

use super::*;

pub(super) fn verify(r: &Rig) {
    let t = r.tree();
    assert_eq!(t.generation, r.app.generation);
    assert_eq!(t.viewport.rect(), r.buffer().area);
    assert_eq!((t.n, t.view), (r.app.n, r.app.nav.view));
    let ids: HashSet<_> = t.nodes.iter().map(|n| &n.id).collect();
    assert_eq!(ids.len(), t.nodes.len(), "duplicate node IDs");
    assert_eq!(t.nodes[0].role, Role::Window);
    assert!(t.nodes[0].parent.is_none());
    let focus = r.focus();
    for n in &t.nodes {
        assert!(
            t.viewport
                .rect()
                .contains(n.visible_bounds.rect().as_position())
        );
        if n.focused {
            assert!(n.enabled && !n.visible_bounds.rect().is_empty());
        }
        for child in &n.children {
            assert_eq!(r.node(child).parent.as_ref(), Some(&n.id));
        }
        if n.id != "window" {
            let parent = r.node(n.parent.as_ref().unwrap());
            assert!(parent.children.contains(&n.id));
            assert_eq!(
                n.visible_bounds.rect(),
                parent.visible_bounds.rect().intersection(n.bounds.rect())
            );
        }
        if n.role == Role::ListItem {
            assert!((1..=n.total.unwrap()).contains(&n.position.unwrap()));
            assert_eq!(n.total, r.node(n.parent.as_ref().unwrap()).total);
        }
        if let Some(modal) = &t.modal
            && (n.focused || !n.actions.is_empty())
        {
            assert_eq!(
                n.modal.as_ref(),
                Some(modal),
                "actionable background {}",
                n.id
            );
        }
    }
    if r.app.geometry.tiny {
        assert_eq!(focus, "resize");
    } else if r.app.edit.is_some() {
        assert_eq!(focus, "edit");
    } else if r.app.modal.is_some() {
        assert!(t.modal.is_some());
    } else if r.app.page().focus == Focus::Detail {
        assert_eq!(focus, format!("detail/{}", r.selected()));
    } else if r.app.page().selected().is_some() {
        assert_eq!(focus, r.selected());
    } else {
        assert_eq!(r.node(focus).role, Role::List);
    }
}

fn save(r: &Rig, name: &str, view: View, n: usize, selected: &str, focus: &str) {
    // Use the exact frame that handled the final input, including one-shot announcements.
    let t = r.tree();
    let painted = lines(r.buffer());
    assert_eq!((t.view, t.n), (view, n));
    assert_eq!(t.selection.as_deref(), Some(selected));
    assert_eq!(r.focus(), focus);
    assert_eq!((t.viewport.width, t.viewport.height), (96, 28));
    verify(r);
    let document = json!({"scene":name,"tree":t,"screen":painted});
    let serialized = serde_json::to_string_pretty(&document).unwrap();
    assert!(!serialized.contains("VT_PRIVATE_"));
    if let Some(out) = super::output() {
        fs::write(out.join(format!("{name}.json")), serialized).unwrap();
    }
}

#[test]
fn six_semantic_states_from_gallery_actions() {
    let mut r = Rig::new("gate");
    let plan: Value = data::load(&packet().join("gallery.json"), "plan").unwrap();
    let expected = [
        (
            "budget",
            View::Settings,
            24,
            "key/budget",
            "detail/key/budget",
        ),
        ("resolved", View::Resolved, 24, "card/final", "card/final"),
        ("retry", View::Resolved, 15, "card/request", "card/request"),
        ("journal", View::Journal, 15, "event/15", "event/15"),
    ];
    let scenes = plan["scenes"].as_array().unwrap();
    assert_eq!(scenes.len(), expected.len());
    for (scene, (name, view, n, item, focus)) in scenes.iter().zip(expected) {
        assert_eq!(scene["id"], name);
        for step in scene["steps"].as_array().unwrap() {
            match (step[0].as_str().unwrap(), step[1].as_str().unwrap()) {
                ("type", s) => r.type_text(s),
                ("key", "Escape") => r.key(KeyCode::Esc),
                ("key", "Enter") => r.key(KeyCode::Enter),
                other => panic!("unknown step {other:?}"),
            }
        }
        for label in scene["see"].as_array().unwrap() {
            r.sees(&[label.as_str().unwrap()]);
        }
        if name == "retry" {
            let message = r.tree().announcement.as_deref().unwrap();
            assert_eq!(message, "Event 15 of 24. Permission mode plan.");
            if let Some(out) = super::output() {
                fs::write(out.join("announcement.txt"), message).unwrap();
            }
        }
        save(&r, name, view, n, item, focus);
    }
    let prior = r.screen();
    r.type_text("?");
    save(&r, "help", View::Journal, 15, "event/15", "text/Help");
    assert!(!r.tree().nodes.iter().any(|n| n.id == "event/15"));
    r.key(KeyCode::Esc);
    save(&r, "restored", View::Journal, 15, "event/15", "event/15");
    assert_eq!(r.screen(), prior);
}

#[test]
fn compare_button_matches_the_painted_frame_and_rejects_stale_activation() {
    let mut r = Rig::new("gate");
    r.type_text("2");
    r.go(12);
    r.type_text("i");
    save(&r, "values", View::Resolved, 12, "card/request", "layer/12");
    let button = r.node("compare");
    assert_eq!(button.role, Role::Button);
    assert_eq!(button.name, "Compare with preceding event");
    assert_eq!(button.actions, [Action::Activate]);
    assert_eq!(button.pressed, Some(false));
    r.sees(&["v Changes", "Mode        accept-edits"]);
    let generation = r.tree().generation;
    let activate = || ActionRequest {
        generation,
        id: "compare".into(),
        action: Action::Activate,
    };
    assert!(r.app.action(activate(), &mut r.host));
    r.draw();
    save(
        &r,
        "changes",
        View::Resolved,
        12,
        "card/request",
        "text/Recorded",
    );
    assert!(!r.app.action(activate(), &mut r.host));
    assert_eq!(r.node("compare").pressed, Some(true));
    assert!(!r.tree().nodes.iter().any(|n| n.id.starts_with("layer/")));
    assert_eq!(
        r.node("text/Recorded").description,
        "Mode  default → accept-edits\nLayers  Added #12"
    );
    r.sees(&["v Values", "default → accept-edits", "Added #12"]);
    let compared = r.screen();
    let hit = r.node("compare").visible_bounds;
    r.click(hit.x + 1, hit.y);
    assert_eq!(r.node("compare").pressed, Some(false));
    assert_eq!(r.focus(), "layer/12");
    r.type_text("v");
    assert_eq!(r.screen(), compared);
}

#[test]
fn focus_activate_and_stale_target() {
    let mut r = Rig::new("gate");
    r.type_text("3");
    let id = "event/16".to_owned();
    let generation = r.tree().generation;
    let req = |generation, action| ActionRequest {
        generation,
        id: id.clone(),
        action,
    };
    assert!(r.app.action(req(generation, Action::Focus), &mut r.host));
    assert!(!r.app.action(req(generation, Action::Activate), &mut r.host));
    r.draw();
    assert_eq!(r.focus(), "event/16");
    r.sees(&["Browsing #16", "24/24"]);
    let browsed = r.tree().generation;
    r.filter("config.applied");
    assert!(!r.app.action(req(browsed, Action::Activate), &mut r.host));
    assert!(
        !r.app
            .action(req(r.tree().generation, Action::Activate), &mut r.host)
    );
    assert_eq!(r.selected(), "event/2");
    assert_eq!(r.host.effects, [Effect::Open(View::Journal)]);
    let activate = ActionRequest {
        generation: r.tree().generation,
        id: "event/12".into(),
        action: Action::Activate,
    };
    assert!(r.app.action(activate, &mut r.host));
    r.draw();
    assert_eq!(r.app.nav.view, View::Resolved);
    assert!(
        matches!(&r.host.effects[1..],[Effect::Apply(12),Effect::Read(req),Effect::Open(View::Resolved)] if req.n==12)
    );
    r.sees(&["12/24", "Historical", "North gate"]);
    assert_eq!(
        r.tree().announcement.as_deref(),
        Some("Event 12 of 24. Permission mode accept-edits.")
    );
    r.type_text("i");
    assert_eq!(r.app.modal.as_ref().unwrap().kind, Dialog::Recorded);
    verify(&r);
    assert!(!r.app.action(
        ActionRequest {
            generation: r.tree().generation,
            id: "tab/Settings".into(),
            action: Action::Activate
        },
        &mut r.host
    ));
}

#[test]
fn labels_are_safe_and_identity_survives_filter_resize_and_theme() {
    let mut r = Rig::new("gate");
    r.filter("credentials");
    let description = &r.node("key/credential").description;
    assert!(description.contains("redacted"));
    assert!(
        !serde_json::to_string(r.tree())
            .unwrap()
            .contains("VT_PRIVATE_")
    );
    r.key(KeyCode::Enter);
    r.sees(&["redacted"]);
    r.key(KeyCode::Esc);
    r.type_text("t");
    r.resize(60, 18);
    verify(&r);
    assert_eq!(r.focus(), "key/credential");
    r.resize(140, 42);
    r.filter("release.notes");
    r.key(KeyCode::Enter);
    let detail = &r.node("detail/key/opaque").description;
    assert!(detail.contains("東門 · e\u{301} · 🚲 \\u{001B}[35mReview\\u{202E}"));
    assert!(!detail.contains(['\u{001b}', '\u{202e}']));
}
