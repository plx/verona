//! Deterministic stateful walks with a replayable trace on failure (#144).

use super::*;
use crate::{browser::Row, view::Geometry};
use std::panic::{AssertUnwindSafe, catch_unwind};

struct Random(u64);
impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn one<T: Copy>(&mut self, values: &[T]) -> T {
        values[self.next() as usize % values.len()]
    }
}

#[derive(Debug, Clone, Copy)]
enum Op {
    Key(KeyCode),
    Resize(u16, u16),
    Type(&'static str),
    Paste,
    Search(&'static str),
    Jump(&'static str),
}

impl Op {
    fn draw(ui: &Ui, r: &mut Random) -> Op {
        use KeyCode::*;
        use Op::*;
        let s = ui.0.state();
        if Geometry::tiny(ui.0.viewport()) {
            return r.one(&[Resize(96, 28), Resize(60, 18), Resize(140, 42)]);
        }
        if r.next().is_multiple_of(9) {
            return r.one(&[
                Resize(38, 9),
                Resize(60, 18),
                Resize(87, 24),
                Resize(88, 24),
                Resize(96, 28),
                Resize(140, 42),
            ]);
        }
        if s.dialog.is_some() {
            return Key(r.one(&[
                Down,
                Up,
                End,
                PageDown,
                Tab,
                BackTab,
                Char('1'),
                Char('o'),
                Enter,
                Esc,
                Esc,
                Esc,
            ]));
        }
        if s.edit.is_some() {
            return r.one(&[
                Type("qty[?123]"),
                Key(Backspace),
                Key(Esc),
                Key(Esc),
                Key(Enter),
                Paste,
            ]);
        }
        match r.next() % 20 {
            0..=3 => Key(Char(r.one(&['1', '2', '3']))),
            4 => Key(Char(r.one(&['?', 'd', 's', 'i', 'i']))),
            5 | 6 => Search(r.one(&[
                "gate", "tools", "budget", "no-such", "config", "a", "Review", "e", "",
            ])),
            7 | 8 if s.view() != View::Settings => {
                Jump(r.one(&["1", "0", "25", "11", "14", "15", "19", "20", "24"]))
            }
            9 => Key(Char('t')),
            10 => Key(Char('/')),
            11 | 12 => Key(Char(r.one(&['[', ']', 'h', 'o', ' ']))),
            13 => Key(Enter),
            14 | 15 => Key(Esc),
            _ => Key(r.one(&[
                Right, Left, Up, Down, End, Home, PageUp, PageDown, Tab, BackTab,
            ])),
        }
    }
    fn apply(self, ui: &mut Ui) {
        match self {
            Self::Key(k) => ui.key(k),
            Self::Resize(w, h) => ui.resize(w, h),
            Self::Type(s) => ui.type_text(s),
            Self::Paste => {
                ui.0.send_paste("t\nq 12 東").unwrap();
                ui.focus("input");
            }
            Self::Search(q) => ui.filter(q),
            Self::Jump(q) => {
                ui.type_text("g");
                ui.type_text(q);
                ui.enter();
            }
        }
    }
}

fn verify(ui: &Ui) {
    let s = ui.0.state();
    let rect = ui.0.viewport();
    let data = &ui.0.component().data;
    let session = data.session.as_ref().unwrap();
    let n = s.at().unwrap();
    assert!((seq(1)..=session.head).contains(&n));
    let moment = session.states.iter().rev().find(|m| m.from <= n).unwrap();
    assert_eq!(ui.0.component().moment(s).unwrap().from, moment.from);
    ui.focus(s.focus(rect));
    if let Some(dialog) = &s.dialog {
        assert!(s.edit.is_none());
        assert!(dialog.count == 0 || dialog.cursor < dialog.count);
    }
    for v in View::ALL {
        let page = &s.browser.pages[v as usize];
        if page.rows.is_empty() {
            assert!(page.selected().is_none());
            assert!(!page.detail);
        } else {
            assert!(page.selected().is_some());
            let capacity = Geometry::new(rect, v).capacity();
            assert!((page.start(capacity)..page.start(capacity) + capacity).contains(&page.cursor));
        }
        if v == View::Resolved {
            let mut ordered = moment.active.iter();
            for row in &page.rows[..] {
                let Row::Card(i) = row else {
                    panic!("unexpected {row:?}")
                };
                assert!(ordered.any(|k| k == i));
                assert!(session.cards[*i].sources.iter().all(|&source| source <= n));
            }
            if page.query.is_empty() {
                assert_eq!(page.rows.len(), moment.active.len())
            }
        }
    }
    let text = ui.text();
    assert!(!text.contains("VT_PRIVATE_"));
    if Geometry::tiny(rect) {
        assert!(text.contains("Resize"));
        return;
    }
    if s.view() == View::Resolved {
        if n < seq(23) {
            assert!(!text.contains("West gate confirmed"))
        }
        if n < seq(20) {
            assert!(!text.contains("Entrance review complete"))
        }
        if n < seq(11) {
            assert!(!text.contains("O1 · Completed"))
        }
    }
    if s.dialog.is_none() && s.edit.is_none() {
        assert!(
            text.lines().nth(3).unwrap().contains('▸'),
            "no region marker\n{text}"
        );
    }
}

#[test]
fn stateful_walks() {
    let seeds: Vec<u64> = test_option("INSPECTOR_SEED").map_or_else(
        || (1..=32).collect(),
        |s| vec![s.to_str().unwrap().parse().unwrap()],
    );
    for seed in seeds {
        let mut trace = Vec::new();
        let mut ui = Ui::new(GATE);
        let mut r = Random(seed);
        let result = catch_unwind(AssertUnwindSafe(|| {
            for _ in 0..128 {
                let op = Op::draw(&ui, &mut r);
                trace.push(op);
                op.apply(&mut ui);
                verify(&ui);
            }
            let selected = ui.selected();
            let at = ui.0.state().at();
            for (w, h) in [(38, 9), (96, 28)] {
                ui.resize(w, h);
                verify(&ui);
            }
            assert_eq!(selected, ui.selected());
            assert_eq!(at, ui.0.state().at());
        }));
        if let Err(panic) = result {
            eprintln!(
                "INSPECTOR_SEED={seed} cargo test --locked stateful_walks -- --nocapture\n{trace:?}\n{}",
                ui.text()
            );
            std::panic::resume_unwind(panic);
        }
    }
}
