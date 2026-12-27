// Supplemental tests appended only to a temporary copy of src/tests/boundary.rs.
#[test]
fn review_pair_diagnostic_return() {
    let (mut ui, reader) = Reader::setup();
    ui.type_text("2");
    ui.jump(15);
    ui.type_text("1d");
    ui.enter();
    ui.focus("detail");
    assert_eq!(ui.selected().as_deref(), Some("key/typo"));
    reader.deliver(&mut ui, 0);
    ui.esc();
    ui.type_text("2");
    ui.at(15);
    ui.see(&["15/24", "R3", "North gate", "Entrance B2"]);
    assert_eq!(ui.0.state().page().rows.len(), 3);
}

#[test]
fn review_pair_recorded_timing() {
    fn follow(open_early: bool) -> (String, String) {
        let (mut ui, reader) = Reader::setup();
        ui.type_text("2");
        ui.jump(15);
        if open_early {
            ui.type_text("i");
        }
        reader.deliver(&mut ui, 0);
        if !open_early {
            ui.type_text("i");
        }
        ui.see(&["15/24", "plan"]);
        let focus = format!("{:?}", ui.0.focused_key());
        ui.type_text("o");
        assert_eq!(ui.0.state().view(), View::Journal);
        ui.at(15);
        (focus, ui.selected().unwrap())
    }
    assert_eq!(follow(true), follow(false), "opening before vs after reply");
}

#[test]
fn review_pair_filter_predecessor() {
    let mut ui = Ui::new(GATE);
    ui.type_text("2");
    ui.jump(11);
    ui.key(KeyCode::End);
    assert_eq!(ui.selected().as_deref(), Some("card/read"));
    ui.filter("North gate");
    ui.type_text("[");
    ui.see(&["10/24", "No matches"]);
    ui.esc();
    ui.see(&["Reading note", "Check both entrances"]);
    assert_eq!(ui.selected().as_deref(), Some("card/plan"), "{}", ui.text());
}

#[test]
fn review_pair_resize_click() {
    let mut ui = Ui::new(GATE);
    ui.resize(140, 42);
    ui.type_text("3");
    ui.key(KeyCode::Home);
    ui.key(KeyCode::End);
    ui.resize(60, 18);
    let before = ui.text();
    let y = before.lines().position(|line| line.contains("Updated the note")).unwrap();
    ui.click(12, y as u16);
    assert_eq!(ui.selected().as_deref(), Some("event/19"));
    ui.at(24);
    let after = ui.text();
    assert_eq!(
        after.lines().position(|line| line.contains("Updated the note")),
        Some(y),
        "click shifted the row\n{before}\n---\n{after}"
    );
}

#[test]
fn review_pair_semantic_row() {
    use crate::access::{Action as HostAction, Adapter};
    use tui_lipan::automation::AutomationStep as Step;

    let mut a = Adapter::new(inspector(GATE), 60, 18).unwrap();
    a.step(Step::type_text("3/config.applied")).unwrap();
    a.step(Step::key(press(KeyCode::Enter))).unwrap();
    let tree = a.tree();
    let node = tree.nodes.iter().find(|n| n.id == "event/14").unwrap();
    assert_eq!((node.position, node.total), (Some(4), Some(4)));
    let y = u16::try_from(node.visible_bounds.y).unwrap();
    let text = a.session.snapshot().frame.plain_text();
    assert!(
        text.lines().nth(usize::from(y)).unwrap().contains("Refresh defaults again"),
        "{text}"
    );

    // Reproduce the same state on the real mouse driver at the reported screen row.
    let mut ui = Ui::mount(inspector(GATE), 60, 18);
    ui.type_text("3");
    ui.filter("config.applied");
    assert!(ui.text().lines().nth(usize::from(y)).unwrap().contains("Refresh defaults again"));
    ui.click(12, y);
    assert_eq!(ui.selected().as_deref(), Some("event/14"));
    ui.at(24);
    ui.enter();
    ui.at(14);

    assert!(a.request(tree.generation, "event/14", HostAction::Activate).unwrap());
    assert_eq!(a.tree().at, Some(seq(14)));
    assert!(a.session.snapshot().frame.plain_text().contains("14/24"));
}
