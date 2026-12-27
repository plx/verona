// Supplemental tests appended only to a temporary copy of checks/interaction.rs.
#[test]
fn review_pair_diagnostic_return() {
    let mut r = Rig::new("gate");
    r.host.hold = true;
    r.type_text("2");
    r.go(15);
    r.type_text("1d");
    r.key(Enter);
    assert_eq!(r.focus(), "detail/key/typo");
    r.app.deliver(r.host.pending.pop().unwrap());
    r.draw();
    r.key(Esc);
    r.type_text("2");
    r.sees(&["15/24", "R3", "North gate", "Entrance B2"]);
    assert_eq!(r.app.page().rows.len(), 3);
}

#[test]
fn review_pair_recorded_timing() {
    fn follow(open_early: bool) -> (String, String) {
        let mut r = Rig::new("gate");
        r.host.hold = true;
        r.type_text("2");
        r.go(15);
        if open_early {
            r.type_text("i");
        }
        r.app.deliver(r.host.pending.pop().unwrap());
        r.draw();
        if !open_early {
            r.type_text("i");
        }
        r.sees(&["15/24", "plan"]);
        let focus = r.focus().to_owned();
        r.type_text("o");
        assert_eq!(r.app.nav.view, View::Journal);
        assert_eq!(r.app.n, 15);
        (focus, r.selected().to_owned())
    }
    assert_eq!(follow(true), follow(false), "opening before vs after reply");
}

#[test]
fn review_pair_filter_predecessor() {
    let mut r = Rig::new("gate");
    r.type_text("2");
    r.go(11);
    r.key(End);
    assert_eq!(r.selected(), "card/read");
    r.filter("North gate");
    r.type_text("[");
    r.sees(&["10/24", "No matches"]);
    r.key(Esc);
    r.sees(&["Reading note", "Check both entrances"]);
    assert_eq!(r.selected(), "card/plan", "{}", r.screen());
}

#[test]
fn review_pair_resize_click() {
    let mut r = Rig::new("gate");
    r.resize(140, 42);
    r.type_text("3");
    r.key(Home);
    r.key(End);
    r.resize(60, 18);
    let before = r.screen();
    let y = before.lines().position(|line| line.contains("Updated the note")).unwrap();
    assert_eq!(usize::from(r.node("event/19").visible_bounds.y), y);
    r.click(12, y as u16);
    assert_eq!(r.selected(), "event/19");
    assert_eq!(r.app.n, 24);
    let after = r.screen();
    assert_eq!(
        after.lines().position(|line| line.contains("Updated the note")),
        Some(y),
        "click shifted the row\n{before}\n---\n{after}"
    );
}

#[test]
fn review_pair_semantic_row() {
    fn filtered() -> Rig {
        let mut r = Rig::new("gate");
        r.resize(60, 18);
        r.type_text("3");
        r.filter("config.applied");
        r
    }
    let mut a = filtered();
    let node = a.node("event/14");
    assert_eq!((node.position, node.total), (Some(4), Some(4)));
    let y = node.visible_bounds.y;
    let text = a.screen();
    assert!(
        text.lines().nth(usize::from(y)).unwrap().contains("Refresh defaults again"),
        "{text}"
    );

    let mut r = filtered();
    assert!(r.screen().lines().nth(usize::from(y)).unwrap().contains("Refresh defaults again"));
    r.click(12, y);
    assert_eq!(r.selected(), "event/14");
    assert_eq!(r.app.n, 24);
    r.key(Enter);
    assert_eq!(r.app.n, 14);

    let request = ActionRequest {
        generation: a.tree().generation,
        id: "event/14".to_owned(),
        action: Action::Activate,
    };
    assert!(a.app.action(request, &mut a.host));
    a.draw();
    assert_eq!(a.app.n, 14);
    a.sees(&["14/24"]);
}
