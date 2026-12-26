//! Deterministic mixed journeys. The seed and failing operation prefix are sufficient for replay (#144).

use super::*;
use serde::Deserialize;
use std::{
    fs,
    panic::{self, AssertUnwindSafe},
};

#[derive(Deserialize)]
struct Oracle {
    session: Expected,
}

#[derive(Deserialize)]
struct Expected {
    head: usize,
    states: Vec<Prefix>,
}

#[derive(Deserialize)]
struct Prefix {
    from: usize,
    items: Vec<String>,
}

fn invariant(r: &Rig, expected: &Expected) {
    accessibility::verify(r);
    assert!((1..=expected.head).contains(&r.app.n));
    let prefix = expected
        .states
        .iter()
        .rev()
        .find(|s| s.from <= r.app.n)
        .unwrap();
    let session = r.app.data.session.as_ref().unwrap();
    for page in &r.app.nav.pages {
        if page.rows.is_empty() {
            assert_eq!(page.cursor.index, 0);
            assert_eq!(page.focus, Focus::List);
        } else {
            assert!(page.cursor.index < page.rows.len());
        }
        for &item in page.rows.iter() {
            match item {
                Item::Section(i) => assert!(i < r.app.data.checkout.sections.len()),
                Item::Key(i) => assert!(i < r.app.data.checkout.settings.len()),
                Item::Event(n) => assert!((1..=expected.head).contains(&n)),
                Item::Card(i) => {
                    let card = &session.cards[i];
                    assert!(card.sources.iter().all(|&n| n <= r.app.n));
                    assert!(prefix.items.iter().any(|id| id == &*card.id));
                }
            }
        }
    }
    if r.app.nav.view == View::Resolved {
        for n in &r.tree().nodes {
            if let Some(id) =
                n.id.strip_prefix("card/")
                    .or_else(|| n.id.strip_prefix("detail/card/"))
            {
                assert!(prefix.items.iter().any(|item| item == id));
            }
        }
        if r.app.page().query.is_empty() {
            assert_eq!(r.app.page().rows.len(), prefix.items.len());
        }
    }
    if r.app.geometry.tiny {
        r.sees(&["Resize to 60"]);
    }
}

struct Generator(u64);

impl Generator {
    fn pick(&mut self, count: u64) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 32) % count) as usize
    }

    fn operation(&mut self, r: &Rig) -> Vec<Event> {
        use KeyCode::*;
        let key = |code| vec![key_event(code)];
        let input = |s: &str| {
            s.chars()
                .map(|c| key_event(Char(c)))
                .chain([key_event(Enter)])
                .collect()
        };
        if r.app.geometry.tiny {
            let (w, h) = [(60, 18), (96, 28), (140, 42)][self.pick(3)];
            return vec![Event::Resize(w, h)];
        }
        if r.app.edit.is_some() {
            return key([Backspace, Esc, Esc, Enter, Char('2')][self.pick(5)]);
        }
        if r.app.modal.is_some() {
            return key([
                Down,
                Up,
                Home,
                End,
                PageDown,
                Tab,
                BackTab,
                Enter,
                Esc,
                Esc,
                Esc,
                Char('o'),
                Char('3'),
                Char('t'),
                Char('q'),
            ][self.pick(15)]);
        }
        match self.pick(36) {
            0..=4 => key(Char(['1', '2', '3', '2', '3'][self.pick(5)])),
            5..=10 => key([Up, Down, Home, End, PageUp, PageDown, Left, Right][self.pick(8)]),
            11..=13 => key([Tab, BackTab, Enter, Char(' ')][self.pick(4)]),
            14..=16 => key(Char(['?', 'i', 's', 'd', 'o'][self.pick(5)])),
            17..=19 => key(Char(['[', ']', 'h'][self.pick(3)])),
            20..=21 => input(&format!("g{}", self.pick(27))),
            22 => key(Char('t')),
            23..=24 => {
                input(["/note", "/roles", "/config", "/q23", "/true", "/", "/gate"][self.pick(7)])
            }
            25..=26 => vec![
                key_event(Char('/')),
                Event::Paste("a\nq12".into()),
                key_event(Esc),
            ],
            27..=29 => {
                let (w, h) =
                    [(38, 9), (60, 18), (85, 23), (86, 24), (96, 28), (140, 42)][self.pick(6)];
                vec![Event::Resize(w, h)]
            }
            30..=31 => {
                let v = r.tree().viewport;
                let k = [
                    MouseEventKind::ScrollUp,
                    MouseEventKind::ScrollDown,
                    MouseEventKind::Down(MouseButton::Left),
                ][self.pick(3)];
                vec![mouse(
                    k,
                    self.pick(v.width.into()) as u16,
                    self.pick(v.height.into()) as u16,
                )]
            }
            _ => key(Esc),
        }
    }
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test-only deterministic replay selector"
)]
fn generated_interactions() {
    let seeds: Vec<u64> = match std::env::var("INSPECTOR_SEED") {
        Ok(value) => vec![value.parse().expect("numeric seed")],
        Err(std::env::VarError::NotPresent) => (14400..14432).collect(),
        Err(e) => panic!("invalid replay seed: {e}"),
    };
    let expected: Oracle = data::load(&packet().join("gate.json"), "oracle").unwrap();
    let mut report = String::new();
    for seed in seeds {
        let mut r = Rig::new("gate");
        let mut rng = Generator(seed);
        let mut operations = Vec::with_capacity(128);
        let mut frames = 0;
        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            for _ in 0..128 {
                let events = rng.operation(&r);
                operations.push(events.clone());
                for event in events {
                    let recovering = r.app.geometry.tiny;
                    let before = (
                        r.app.n,
                        r.selected().to_owned(),
                        r.app.page().anchor,
                        r.app.page().focus,
                    );
                    assert!(!r.send(event));
                    frames += 1;
                    invariant(&r, &expected.session);
                    if recovering {
                        assert!(!r.app.geometry.tiny);
                        assert_eq!(
                            (
                                r.app.n,
                                r.selected().to_owned(),
                                r.app.page().anchor,
                                r.app.page().focus
                            ),
                            before
                        );
                    }
                }
            }
            r.resize(96, 28);
            invariant(&r, &expected.session);
        }));
        if let Err(payload) = result {
            eprintln!(
                "Replay INSPECTOR_SEED={seed} cargo test generated_interactions -- --nocapture"
            );
            for (i, inputs) in operations.iter().enumerate() {
                eprintln!("{i:03} {inputs:?}");
            }
            panic::resume_unwind(payload);
        }
        report.push_str(&format!(
            "seed {seed}  {} operations  {frames} events  PASS\n",
            operations.len()
        ));
    }
    if let Some(out) = output() {
        fs::write(out.join("generated.txt"), report).unwrap();
    }
}
