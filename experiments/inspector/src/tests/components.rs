//! Mount individual production widgets on Lipan's headless backend (#144).
use super::*;
use crate::{
    browser::Anchor,
    client::Msg,
    document::{Document, fold, recorded_changes, setting},
    theme::{Themes, clip},
};
use tui_lipan::capture::CapturedFrame;
use unicode_width::UnicodeWidthStr;

enum Part {
    Key(&'static str),
    Card,
    Event(usize),
    Changes(usize),
    Empty,
}

struct Mount {
    part: Part,
    data: Bundle,
    selected: bool,
    focused: bool,
}

impl Component for Mount {
    type Properties = ();
    type Message = Msg;
    type State = Anchor;
    fn create_state(&self, _: &()) -> Anchor {
        Anchor::default()
    }
    fn init(&mut self, ctx: &mut Context<Self>) -> Update {
        if self.focused {
            ctx.request_focus("part");
        }
        if matches!(self.part, Part::Key(_)) {
            ctx.request_focus("detail");
        }
        Update::render()
    }
    fn update(&mut self, msg: Msg, ctx: &mut Context<Self>) -> Update {
        if let Msg::Scrolled(anchor) = msg {
            ctx.state = anchor
        }
        Update::render()
    }
    fn view(&self, ctx: &Context<Self>) -> Element {
        let p = decode::<Themes>("themes", THEMES).unwrap().dark;
        let r = ctx.viewport();
        let session = self.data.session.as_ref().unwrap();
        let item = match self.part {
            Part::Changes(n) => {
                let at = seq(n);
                let mut doc = Document::default();
                let snapshot = &session.states[session.read(at)];
                recorded_changes(&mut doc, session, at, Some(snapshot), p);
                return doc.scroll((r.w, r.h), ctx.state, p, ctx.link(), true);
            }
            Part::Key(id) => {
                let cfg = &self.data.checkout;
                let k = cfg.settings.iter().find(|k| k.id.text() == id).unwrap();
                let mut doc = Document::default();
                setting(&mut doc, cfg, k, p, true);
                return doc.scroll((r.w, r.h), ctx.state, p, ctx.link(), false);
            }
            Part::Card => {
                let card = session
                    .cards
                    .iter()
                    .find(|c| c.id.text() == "read")
                    .unwrap();
                Some(view::card_item(card, p, usize::from(r.w - 5), r.h))
            }
            Part::Event(n) => Some(view::event_item(session.event(seq(n)), true, p, 2, 2)),
            Part::Empty => None,
        };
        view::collection(p, r.h)
            .items(item)
            .selected(self.selected.then_some(0))
            .empty_text("No matches")
            .key("part")
    }
}

fn mount(part: Part, w: u16, h: u16, selected: bool, focused: bool) -> TestBackend<Mount> {
    let component = Mount {
        part,
        data: inspector(GAP).data,
        selected,
        focused,
    };
    TestBackend::new_with_app_and_viewport(app(), component, (), rect(w, h))
}
fn row(f: &CapturedFrame, y: u16) -> String {
    f.row_runs(y)
        .iter()
        .map(|r| r.text.as_str())
        .collect::<String>()
        .trim_end()
        .to_owned()
}

#[test]
fn comparison_shows_only_changes_in_recorded_fields() {
    for (n, expected) in [
        (1, &["No previous event"][..]),
        (
            2,
            &[
                "Event #1 → #2",
                "Role       not recorded yet → main",
                "Mode       not recorded yet → default",
                "Layers     Added #2",
            ],
        ),
        (
            12,
            &[
                "Event #11 → #12",
                "Mode       default → accept-edits",
                "Layers     Added #12",
            ],
        ),
        (14, &["Event #13 → #14", "Layers     Added #14"]),
        (15, &["Event #14 → #15", "No recorded settings changed"]),
    ] {
        let frame = mount(Part::Changes(n), 54, 10, false, false).capture_frame();
        let lines: Vec<_> = frame
            .plain_text()
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        assert_eq!(lines, expected, "event {n}");
    }
}

#[test]
fn setting_alone_scrolls_and_clamps() {
    let mut backend = mount(Part::Key("budget"), 52, 7, false, true);
    let p = decode::<Themes>("themes", THEMES).unwrap().dark;
    let old = backend.capture_frame();
    assert_eq!(row(&old, 0), "  budgets.session.tokens");
    assert_eq!(row(&old, 3), "  Merged     5");
    assert_eq!(row(&old, 6), "  Applied    50000");
    assert_eq!(old.cell(13, 6).fg, p.accent);
    assert_eq!(old.cell(13, 6).bg, p.surface);
    backend.send_key(press(KeyCode::PageDown)).unwrap();
    assert!(backend.state().line > 0);
    backend.send_key(press(KeyCode::End)).unwrap();
    let frame = backend.capture_frame();
    assert!(
        row(&frame, 6).starts_with("  Scope"),
        "{}",
        frame.plain_text()
    );
    backend.send_key(press(KeyCode::Down)).unwrap();
    assert_eq!(backend.capture_frame().plain_text(), frame.plain_text());
    backend.send_key(press(KeyCode::Home)).unwrap();
    assert_eq!(backend.capture_frame().plain_text(), old.plain_text());
}

#[test]
fn card_width_threshold_and_selection() {
    let p = decode::<Themes>("themes", THEMES).unwrap().dark;
    for (w, title) in [(14, "North ga…"), (15, "North gate"), (16, "North gate")] {
        let frame = mount(Part::Card, w, 5, true, true).capture_frame();
        assert_eq!(
            row(&frame, 1),
            format!("   {title}"),
            "{}",
            frame.plain_text()
        );
    }
    for (selected, focused) in [(true, true), (true, false), (false, false)] {
        let f = mount(Part::Card, 56, 7, selected, focused).capture_frame();
        assert_eq!(f.cell(1, 0).symbol, if selected { "›" } else { " " });
        assert_eq!(
            f.cell(10, 0).bg,
            if selected { p.selection } else { p.background }
        );
        assert_eq!(row(&f, 1), "   North gate");
        assert_eq!(row(&f, 2), "   O1 · Completed. The note says north gate.");
        assert_eq!(row(&f, 3), "");
        assert_eq!(row(&f, 4), "   Monday — Entrance notice");
    }
}

#[test]
fn envelope_variants_and_zero_state() {
    let p = decode::<Themes>("themes", THEMES).unwrap().dark;
    let f = mount(Part::Event(15), 60, 2, true, true).capture_frame();
    assert!(
        row(&f, 0).starts_with(" › ◆ 15  Retry gate check"),
        "{}",
        f.plain_text()
    );
    assert!(row(&f, 1).contains("context.transition_committed"));
    assert!(row(&f, 1).ends_with("internal"));
    assert_eq!(f.cell(3, 0).fg, p.accent);
    let f = mount(Part::Event(25), 60, 2, false, false).capture_frame();
    assert!(row(&f, 1).ends_with("unsupported"), "{}", f.plain_text());
    assert_eq!(f.cell(9, 1).fg, p.warning);
    let f = mount(Part::Empty, 40, 3, false, true).capture_frame();
    assert!(f.plain_text().contains("No matches"));
    assert!(!f.plain_text().contains('›'));
}

#[test]
fn grapheme_boundaries_and_wide_cells() {
    let sample = "a 東門e\u{301}🚲";
    assert_eq!(clip(sample, 8), "a 東門e\u{301}…");
    for width in 2..=12 {
        for text in [sample, " abc東", "  a  bc 🚲🚲", "coffee\u{301}    ", ""] {
            let wrapped = fold(text, width);
            assert_eq!(wrapped.iter().map(|(_, s)| *s).collect::<String>(), text);
            for (index, line) in wrapped {
                assert!(text[index..].starts_with(line));
                assert!(line.width() <= width, "{width} {line}");
                assert!(!line.starts_with('\u{301}'));
            }
        }
    }
    let f = mount(Part::Key("opaque"), 80, 18, false, true).capture_frame();
    let y = 3;
    let x = (0..f.width)
        .find(|&x| f.cell(x, y).symbol == "東")
        .expect("CJK visible");
    assert!(matches!(f.cell(x + 1, y).symbol.as_str(), " " | ""));
    assert_eq!(f.cell(x + 2, y).symbol, "門");
    assert!((0..f.width).any(|x| f.cell(x, y).symbol == "e\u{301}"));
    assert!(row(&f, y).contains("東門"));
}
