//! Persistent headless driver. Each input goes through the real client and completes a frame (#144).

use crate::{
    app::{App, Dialog, Effect, Host, Local, Reply},
    browse::{Focus, Item, View},
    data::{self, Bundle, Session},
    semantic::{Action, ActionRequest, Node, Noop, Role, Tree},
    theme::Themes,
    ui,
};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};
use std::path::{Path, PathBuf};

mod accessibility;
mod components;
mod contract;
mod generated;
mod interaction;
mod stress;

fn packet() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/ratatui/inputs")
}

fn fixture(name: &str) -> Bundle {
    Bundle::read(&packet().join(format!("{name}.json"))).unwrap()
}

fn themes() -> Themes {
    data::load(&packet().join("themes.json"), "themes").unwrap()
}

#[derive(Default)]
struct Observer {
    effects: Vec<Effect>,
    hold: bool,
    pending: Vec<Reply>,
}

impl Host for Observer {
    fn effect(&mut self, effect: Effect, session: Option<&Session>) -> Option<Reply> {
        self.effects.push(effect);
        let reply = Local.effect(effect, session)?;
        if self.hold {
            self.pending.push(reply);
            None
        } else {
            Some(reply)
        }
    }
}

struct Rig {
    app: App,
    terminal: Terminal<TestBackend>,
    host: Observer,
    captured: Vec<Tree>,
}

fn key_event(key: KeyCode) -> Event {
    Event::Key(KeyEvent::new(key, KeyModifiers::NONE))
}

fn mouse(kind: MouseEventKind, x: u16, y: u16) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    })
}

fn lines(buf: &Buffer) -> Vec<String> {
    buf.content
        .chunks(usize::from(buf.area.width))
        .map(|cells| {
            // Terminal diffs omit the covered columns of wide graphemes. TestBackend
            // leaves their previous storage intact. Compare only visible symbols.
            use unicode_width::UnicodeWidthStr;
            let mut line = String::new();
            let mut x = 0;
            while x < cells.len() {
                let glyph = cells[x].symbol();
                line.push_str(glyph);
                x += glyph.width().max(1);
            }
            line.trim_end().into()
        })
        .collect()
}

impl Rig {
    fn new(name: &str) -> Self {
        Self::mount(fixture(name), 96, 28)
    }

    fn mount(data: Bundle, w: u16, h: u16) -> Self {
        let mut rig = Self {
            app: App::new(data, themes(), false),
            terminal: Terminal::new(TestBackend::new(w, h)).unwrap(),
            host: Observer::default(),
            captured: Vec::new(),
        };
        rig.draw();
        rig
    }

    fn draw(&mut self) {
        self.captured.clear();
        let frame = self
            .terminal
            .draw(|f| ui::draw(f, &mut self.app, &mut self.captured))
            .unwrap();
        assert_eq!(self.captured.len(), 1);
        assert_eq!(self.captured[0].frame, frame.count);
        assert_eq!(self.captured[0].generation, self.app.generation);
    }

    fn send(&mut self, event: Event) -> bool {
        if let Event::Resize(w, h) = event {
            self.terminal.backend_mut().resize(w, h);
        }
        let quit = self.app.handle(event, &mut self.host);
        if !quit {
            self.draw();
        }
        quit
    }

    fn key(&mut self, key: KeyCode) {
        assert!(!self.send(key_event(key)), "unexpected quit on {key:?}");
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.key(KeyCode::Char(c));
        }
    }

    fn submit(&mut self, text: &str) {
        self.type_text(text);
        self.key(KeyCode::Enter);
    }

    fn filter(&mut self, text: &str) {
        self.submit(&format!("/{text}"));
    }

    fn go(&mut self, n: usize) {
        self.submit(&format!("g{n}"));
    }

    fn resize(&mut self, w: u16, h: u16) {
        assert!(!self.send(Event::Resize(w, h)));
    }

    fn click(&mut self, x: u16, y: u16) {
        assert!(!self.send(mouse(MouseEventKind::Down(MouseButton::Left), x, y)));
    }

    fn screen(&self) -> String {
        lines(self.buffer()).join("\n")
    }

    fn buffer(&self) -> &Buffer {
        self.terminal.backend().buffer()
    }

    fn sees(&self, labels: &[&str]) {
        let screen = self.screen();
        for label in labels {
            assert!(screen.contains(label), "missing {label:?}\n{screen}");
        }
    }

    fn lacks(&self, labels: &[&str]) {
        let screen = self.screen();
        for label in labels {
            assert!(!screen.contains(label), "unexpected {label:?}\n{screen}");
        }
    }

    fn tree(&self) -> &Tree {
        &self.captured[0]
    }

    fn node(&self, id: &str) -> &Node {
        self.tree()
            .nodes
            .iter()
            .find(|n| n.id == id)
            .unwrap_or_else(|| panic!("no {id}\n{}", self.screen()))
    }

    fn focus(&self) -> &str {
        let focused: Vec<_> = self.tree().nodes.iter().filter(|n| n.focused).collect();
        assert_eq!(focused.len(), 1, "{focused:#?}\n{}", self.screen());
        &focused[0].id
    }

    fn selected(&self) -> &str {
        self.tree().selection.as_deref().unwrap_or("none")
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "test-only opt-in directory for semantic and measurement evidence"
)]
fn output() -> Option<PathBuf> {
    std::env::var_os("INSPECTOR_EVIDENCE").map(PathBuf::from)
}
