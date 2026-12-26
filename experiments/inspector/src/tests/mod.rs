//! In-process mounts using the shipping component and app configuration (#144).
use super::*;
use browser::View;
use fixture::{Seq, decode};
use tui_lipan::{
    TestBackend,
    core::event::{MouseButton, MouseKind},
    prelude::*,
};

mod interaction;

const GATE: &[u8] = include_bytes!("../../../../docs/tui-lipan/inputs/gate.json");
const GAP: &[u8] = include_bytes!("../../../../docs/tui-lipan/inputs/gap.json");
const EMPTY: &[u8] = include_bytes!("../../../../docs/tui-lipan/inputs/empty.json");
const THEMES: &[u8] = include_bytes!("../../../../docs/tui-lipan/inputs/themes.json");

fn test_option(name: &str) -> Option<std::ffi::OsString> {
    #[expect(
        clippy::disallowed_methods,
        reason = "trial-only evidence paths and replay seed, independent of Verona configuration"
    )]
    let value = env::var_os(name);
    value
}

fn inspector(input: &[u8]) -> Inspector {
    let data = decode::<Bundle>("bundle", input)
        .expect("fixture")
        .prepare()
        .expect("consistent");
    Inspector::new(data, decode("palettes", THEMES).expect("themes"), true)
}

fn rect(w: u16, h: u16) -> Rect {
    Rect { x: 0, y: 0, w, h }
}
fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyMods::NONE)
}
fn seq(n: usize) -> Seq {
    Seq::new(n).expect("positive")
}

struct Ui(TestBackend<Inspector>);
impl Ui {
    fn new(input: &[u8]) -> Self {
        Self::mount(inspector(input), 96, 28)
    }
    fn mount(root: Inspector, w: u16, h: u16) -> Self {
        let mut backend = TestBackend::new_with_app_and_viewport(app(), root, (), rect(w, h));
        backend.pump().expect("initial read");
        Self(backend)
    }
    fn key(&mut self, code: KeyCode) {
        self.0.send_key(press(code)).expect("dispatch key");
    }
    fn type_text(&mut self, chars: &str) {
        for c in chars.chars() {
            self.key(KeyCode::Char(c));
        }
    }
    fn enter(&mut self) {
        self.key(KeyCode::Enter)
    }
    fn esc(&mut self) {
        self.key(KeyCode::Esc)
    }
    fn filter(&mut self, query: &str) {
        self.type_text("/");
        self.type_text(query);
        self.enter()
    }
    fn jump(&mut self, n: usize) {
        self.type_text(&format!("g{n}"));
        self.enter();
        self.at(n)
    }
    fn at(&self, n: usize) {
        assert_eq!(self.0.state().at(), Some(seq(n)), "{}", self.text());
    }
    fn resize(&mut self, w: u16, h: u16) {
        self.0.set_viewport(rect(w, h));
        self.0.render();
        self.0.pump().expect("resize");
    }
    fn mouse(&mut self, x: u16, y: u16, kind: MouseKind) {
        self.0
            .send_mouse(MouseEvent {
                x,
                y,
                kind,
                mods: KeyMods::NONE,
            })
            .expect("mouse");
    }
    fn click(&mut self, x: u16, y: u16) {
        self.mouse(x, y, MouseKind::Down(MouseButton::Left));
        self.mouse(x, y, MouseKind::Up(MouseButton::Left));
    }
    fn focus(&self, id: &str) {
        assert_eq!(
            self.0.focused_key(),
            Some(&Key::from(id.to_owned())),
            "{}",
            self.text()
        );
    }
    fn selected(&self) -> Option<String> {
        self.0
            .state()
            .page()
            .selected()
            .map(|r| r.id(&self.0.component().data))
    }
    fn text(&self) -> String {
        // row_runs accounts for continuation cells. plain_text emits a space for each of them.
        let frame = self.0.capture_frame();
        (0..frame.height)
            .map(|y| {
                frame
                    .row_runs(y)
                    .into_iter()
                    .map(|run| run.text)
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
    fn see(&self, values: &[&str]) {
        let screen = self.text();
        for s in values {
            assert!(screen.contains(s), "missing {s:?}\n{screen}")
        }
    }
    fn absent(&self, values: &[&str]) {
        let screen = self.text();
        for s in values {
            assert!(!screen.contains(s), "unexpected {s:?}\n{screen}")
        }
    }
}

mod accessibility;
mod boundary;
mod components;
mod data;
mod generated;
mod load;
