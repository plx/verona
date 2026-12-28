//! Persistent terminal journeys on the production draw and input paths (#1635).

use crossterm::event::{KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use proptest::prelude::*;
use ratatui::{backend::TestBackend, buffer::Buffer, style::Color};

use super::*;

pub(super) struct Client {
    pub app: App,
    pub terminal: Terminal<TestBackend>,
    pub captured: Option<Tree>,
}

impl Client {
    pub(super) fn new(width: u16, height: u16) -> Self {
        let mut client = Self {
            app: App::new(None),
            terminal: Terminal::new(TestBackend::new(width, height)).unwrap(),
            captured: None,
        };
        client.app.panel = Panel::Guide;
        client.draw();
        client
    }

    pub(super) fn draw(&mut self) {
        let generation = self.captured.as_ref().map_or(0, |t| t.generation);
        self.app
            .render(&mut self.terminal, &mut self.captured)
            .unwrap();
        let tree = self.tree();
        assert!(tree.generation > generation);
        assert_eq!(tree.nodes.iter().filter(|n| n.focused).count(), 1);
        for (index, node) in tree.nodes.iter().enumerate() {
            assert!(!tree.nodes[..index].iter().any(|n| n.id == node.id));
            assert_eq!(node.name, safe(&node.name));
            if let Some(parent) = &node.parent {
                let parent = tree.node(parent).unwrap();
                assert!(!node.bounds.is_empty());
                assert_eq!(node.bounds, node.bounds.intersection(parent.bounds));
            }
            if let Some((position, count)) = node.position {
                assert!((1..=count).contains(&position));
            }
        }
    }

    pub(super) fn tree(&self) -> &Tree {
        self.captured.as_ref().unwrap()
    }

    pub(super) fn buffer(&self) -> &Buffer {
        self.terminal.backend().buffer()
    }

    pub(super) fn assert_contrast(&self, x: u16, y: u16) {
        let cell = &self.buffer()[(x, y)];
        let (f, b) = (luminance(cell.fg), luminance(cell.bg));
        assert!((f.max(b) + 0.05) / (f.min(b) + 0.05) >= 4.5);
    }

    pub(super) fn line(&self, y: u16) -> String {
        // A wide glyph covers the following cell. A differential backend
        // need not rewrite what was previously in that hidden cell.
        let mut text = String::new();
        let mut x = 0;
        while x < self.buffer().area.width {
            let symbol = self.buffer()[(x, y)].symbol();
            text.push_str(symbol);
            x += u16::try_from(ratatui::text::Span::raw(symbol).width().max(1)).unwrap();
        }
        text
    }

    pub(super) fn event(&mut self, event: &Event) {
        assert_eq!(self.app.input(event), None);
        self.draw();
    }

    pub(super) fn key(&mut self, key: KeyCode) {
        self.event(&press(key));
    }

    pub(super) fn click(&mut self, x: u16, y: u16) {
        self.event(&click(x, y));
    }

    pub(super) fn action(&mut self, id: Id, action: Action) {
        let request = self.tree().request(id, action);
        assert!(self.tree().accepts(&request));
        assert_eq!(self.app.act(&request), None);
        self.draw();
    }

    pub(super) async fn settle(&mut self) {
        while let Some(job) = self.app.jobs.join_next().await {
            self.app.complete(job.unwrap().unwrap());
            self.draw();
        }
    }

    pub(super) fn resize(&mut self, width: u16, height: u16) {
        self.terminal.backend_mut().resize(width, height);
        self.event(&Event::Resize(width, height));
    }

    pub(super) fn focus(&self) -> &Id {
        &self.tree().nodes.iter().find(|n| n.focused).unwrap().id
    }
}

fn press(key: KeyCode) -> Event {
    Event::Key(KeyEvent::new(key, KeyModifiers::NONE))
}

pub(super) fn click(column: u16, row: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column,
        row,
        modifiers: KeyModifiers::NONE,
    })
}

fn topic(key: &'static str) -> Id {
    Id::Row(Item::Guide(key))
}

#[test]
fn keyboard_pointer_and_id_agree_on_cells_focus_and_selection() {
    let mut client = Client::new(60, 18);
    for path in 0..3 {
        client.key(KeyCode::Home);
        match path {
            0 => client.key(KeyCode::Down),
            1 => client.click(4, 6),
            _ => client.action(topic("session"), Action::Focus),
        }
        let node = client.tree().node(&topic("session")).unwrap();
        assert_eq!(node.role, Role::Item);
        assert_eq!(node.name, "Session summary");
        assert_eq!(node.parent, Some(Id::List));
        assert_eq!(node.position, Some((2, 13)));
        assert_eq!(node.bounds, Rect::new(1, 6, 22, 1));
        assert!(node.focused && node.selected == Some(true));
        assert!(client.line(6).starts_with("│› Session summary"));
        assert!(client.line(7).contains("verona sessions show ID"));
        assert_eq!(
            client.app.guide.selected().unwrap().id,
            Item::Guide("session")
        );
    }
}

#[test]
fn old_actions_are_inert_before_and_after_redraw_and_filtered_hits_use_domain_ids() {
    let mut client = Client::new(60, 18);
    let old = client.tree().request(topic("settings"), Action::Focus);
    assert_eq!(client.app.input(&press(KeyCode::Char('/'))), None);
    assert_eq!(client.app.act(&old), None);
    assert_eq!(client.app.guide.focus(), Focus::Filter);
    client.draw();
    client.event(&Event::Paste("conTEXT".into()));
    client.key(KeyCode::Enter);
    assert_eq!(
        client.tree().node(&topic("revision")).unwrap().position,
        Some((2, 2))
    );
    client.click(2, 6);
    assert_eq!(client.focus(), &topic("revision"));
    assert!(client.line(5).contains("Earlier context"));
    client.key(KeyCode::Esc);
    assert_eq!(client.focus(), &topic("revision"));
    assert_eq!(client.app.act(&old), None);
    client.draw();
    assert_eq!(client.focus(), &topic("revision"));
    let wrong_action = client.tree().request(Id::Quit, Action::Down);
    assert!(!client.tree().accepts(&wrong_action));
}

#[test]
fn cancel_and_overlay_restore_the_uncovered_logical_window() {
    let mut client = Client::new(140, 42);
    client.key(KeyCode::End);
    client.resize(60, 18);
    let target = client.tree().node(&topic("events")).unwrap().bounds;
    client.click(target.right() - 1, target.y);
    assert_eq!(client.focus(), &topic("events"));
    assert_eq!(client.tree().node(&topic("events")).unwrap().bounds, target);
    let bookmark = client.buffer().clone();
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste("q\n?\u{1b}".into()));
    assert!(client.line(5).contains("No matches"));
    client.key(KeyCode::Esc);
    assert_eq!(client.buffer(), &bookmark);
    let hidden = client.tree().request(topic("settings"), Action::Focus);
    client.key(KeyCode::Char('?'));
    assert_eq!(client.focus(), &Id::Close);
    assert!(client.tree().node(&Id::List).is_none());
    assert_eq!(client.app.act(&hidden), None);
    let forged = client.tree().request(topic("settings"), Action::Focus);
    assert!(!client.tree().accepts(&forged));
    client.click(1, 5);
    client.key(KeyCode::Down);
    assert_eq!(client.focus(), &Id::Close);
    client.key(KeyCode::Esc);
    assert_eq!(client.buffer(), &bookmark);
    assert_eq!(client.focus(), &topic("events"));
}

#[test]
fn clipping_stops_outside_a_parent_and_outside_the_terminal() {
    let mut tree = Tree::new(4, Rect::new(0, 0, 12, 3));
    tree.add(
        Id::Window,
        Node::new(Id::List, Role::List, "Test", Rect::new(1, 0, 8, 6)),
    );
    tree.add(
        Id::List,
        Node::new(topic("row"), Role::Item, "Label", Rect::new(4, 2, 10, 2))
            .bind(&[Action::Focus], true),
    );
    assert_eq!(
        tree.node(&topic("row")).unwrap().bounds,
        Rect::new(4, 2, 5, 1)
    );
    for (x, y, accepted) in [(4, 2, true), (8, 2, true), (9, 2, false), (4, 3, false)] {
        let Event::Mouse(mouse) = click(x, y) else {
            panic!("mouse event")
        };
        assert_eq!(tree.pointer(mouse).is_some(), accepted);
    }
}

#[test]
fn hostile_wide_and_combining_text_survives_reflow_at_the_size_boundary() {
    let mut client = Client::new(60, 18);
    let mut details: Vec<_> = (0..32).map(|i| format!("Detail {i:02}")).collect();
    details[0] = "x".repeat(31) + "界e\u{301}";
    client.app.guide = Browser::new(
        vec![Row::new(
            Item::Guide("wide"),
            "界e\u{301}\u{1b}\u{202e}\n",
            details,
        )],
        "Empty",
    );
    client.draw();
    let row = client.tree().node(&topic("wide")).unwrap();
    assert_eq!(row.name, "界e\u{301}\\u001B\\u202E\\n");
    assert_eq!(client.buffer()[(3, 5)].symbol(), "界");
    assert_eq!(client.buffer()[(5, 5)].symbol(), "e\u{301}");
    assert_eq!(client.buffer()[(26, 7)].symbol(), "界");
    assert_eq!(client.buffer()[(28, 7)].symbol(), "e\u{301}");
    client.key(KeyCode::Tab);
    client.key(KeyCode::PageDown);
    let first = client.line(5);
    assert!(first.contains("Detail 09"), "{first}");
    for (w, h) in [(59, 18), (60, 17), (2, 1)] {
        client.resize(w, h);
        client.click(0, 0);
        assert_eq!(client.focus(), &Id::Window);
    }
    client.resize(96, 28);
    assert!(client.line(5).contains("Detail 09"));
    client.key(KeyCode::Char('/'));
    client.key(KeyCode::Char('z'));
    client.key(KeyCode::Esc);
    client.resize(60, 18);
    assert_eq!(client.focus(), &Id::Detail);
    assert_eq!(client.line(5), first);
}

#[test]
fn the_same_passage_and_the_end_survive_a_temporary_change_in_wrapping() {
    let mut client = Client::new(60, 18);
    client.app.guide = Browser::new(
        vec![Row::new(
            Item::Guide("long"),
            "Long details",
            (0..25).map(|i| format!("Line {i:02} {} end {i:02}", "x".repeat(46))),
        )],
        "Empty",
    );
    client.draw();
    client.key(KeyCode::Tab);
    client.key(KeyCode::PageDown);
    client.key(KeyCode::PageDown);
    let first = client.line(5);
    client.resize(140, 42);
    client.resize(60, 18);
    assert_eq!(client.line(5), first);
    client.key(KeyCode::End);
    for (width, height) in [(60, 18), (96, 28), (60, 18)] {
        client.resize(width, height);
        let detail = client.tree().node(&Id::Detail).unwrap().bounds;
        assert!(client.line(detail.bottom() - 1).contains("end 24"));
    }
}

#[test]
fn a_long_filter_keeps_the_last_edit_and_caret_visible_after_resize() {
    let mut client = Client::new(96, 28);
    let query = "e\u{301}".repeat(40) + &"界".repeat(10);
    client.app.guide = Browser::new(
        vec![Row::new(Item::Guide("long"), &query, ["Matched"])],
        "Empty",
    );
    client.draw();
    client.key(KeyCode::Char('/'));
    client.event(&Event::Paste(query.clone()));
    let y = client.tree().node(&Id::Filter).unwrap().bounds.y;
    assert!(client.line(y).contains(&format!("{query}▏")));
    client.resize(60, 18);
    let tail = "e\u{301}".repeat(27) + &"界".repeat(10);
    assert_eq!(client.line(y), format!(" / Filter  …{tail}▏"));
    assert!(client.tree().node(&topic("long")).is_some());
    client.key(KeyCode::Char('z'));
    assert!(client.line(y).ends_with("界z▏"));
    assert!(client.tree().node(&topic("long")).is_none());
    assert_eq!(client.focus(), &Id::Filter);
    client.resize(96, 28);
    assert!(client.line(y).contains(&format!("{query}z▏")));
    client.key(KeyCode::Esc);
    assert_eq!(client.focus(), &topic("long"));
}

fn luminance(color: Color) -> f64 {
    let Color::Rgb(r, g, b) = color else {
        panic!("RGB palette")
    };
    let linear = |channel| {
        let value = f64::from(channel) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    linear(r) * 0.2126 + linear(g) * 0.7152 + linear(b) * 0.0722
}

#[test]
fn cues_have_text_and_contrast_in_both_palettes() {
    let mut client = Client::new(96, 28);
    for _ in 0..2 {
        let tab = client.tree().node(&Id::Tab(Panel::Guide)).unwrap();
        assert_eq!(tab.selected, Some(true));
        assert!(client.line(2)[usize::from(tab.bounds.x)..].starts_with("[Guide]"));
        assert!(client.line(4).contains("▸ Guide"));
        for &(x, y) in &[(tab.bounds.x + 1, 2), (3, 5), (3, 6), (4, 3)] {
            client.assert_contrast(x, y);
        }
        client.key(KeyCode::Char('t'));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(20))]
    #[test]
    fn replay_input_steps(steps in prop::collection::vec(0_u8..12, 1..36)) {
        let mut client = Client::new(60, 18);
        for step in steps {
            match step {
                0 => client.key(KeyCode::Char('/')),
                1 => client.key(KeyCode::Char('e')),
                2 => client.key(KeyCode::Esc),
                3 => client.key(KeyCode::Enter),
                4 => client.key(KeyCode::Down),
                5 => client.key(KeyCode::Tab),
                6 => client.key(KeyCode::End),
                7 => client.key(KeyCode::Char('?')),
                8 => client.click(2, 7),
                9 => client.resize(59, 17),
                10 => client.resize(60, 18),
                _ => client.resize(96, 28),
            }
            if let Id::Row(item) = client.focus() {
                prop_assert_eq!(&client.app.guide.selected().unwrap().id, item);
                let y = client.tree().node(client.focus()).unwrap().bounds.y;
                prop_assert_eq!(client.buffer()[(1, y)].symbol(), "›");
            }
        }
    }
}
