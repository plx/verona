//! Isolated production widgets, native buffer cells and interactive scroll model (#144).

use super::*;
use crate::{
    app::ScrollMap,
    browse::{Anchor, Motion},
    ui::{
        document::{self, Document},
        rows::{Row, RowStyle, clip},
    },
};
use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    widgets::Widget,
};
use unicode_width::UnicodeWidthStr;

fn render(doc: &Document, width: u16, height: u16, anchor: Anchor) -> (Buffer, ScrollMap) {
    let p = themes().dark;
    let rect = Rect::new(0, 0, width, height);
    let mut buffer = Buffer::empty(rect);
    buffer.set_style(rect, p.base());
    let rows = doc.reflow(width.into(), p);
    let map = ScrollMap::new(
        rows.iter().map(|(a, _)| *a).collect(),
        anchor,
        height.into(),
    );
    for (i, (_, line)) in rows
        .into_iter()
        .skip(map.first)
        .take(map.height)
        .enumerate()
    {
        line.render(Rect::new(0, i as u16, width, 1), &mut buffer);
    }
    (buffer, map)
}

#[test]
fn recorded_changes_compose_absence_override_and_ordered_layers() {
    let before = serde_json::from_str(
        r#"{"role":null,"mode":"default","model_override":"local","layers":[2,3]}"#,
    )
    .unwrap();
    let after = serde_json::from_str(
        r#"{"role":"main","mode":"default","model_override":null,"layers":[3,2]}"#,
    )
    .unwrap();
    let doc = document::changes(&before, &after, themes().dark);
    let (buf, _) = render(&doc, 48, 3, Anchor::default());
    assert_eq!(
        lines(&buf),
        [
            "Role        not recorded yet → main",
            "Override    local → not recorded yet",
            "Layers      #2, #3 → #3, #2",
        ]
    );
    assert_eq!(buf[(12, 2)].fg, themes().dark.accent);
    let empty = serde_json::from_str(r#"{"layers":[]}"#).unwrap();
    let removed = document::changes(&after, &empty, themes().dark);
    assert!(removed.describe().contains("Removed #3, #2"));
}

#[test]
fn setting_provenance_at_wrap_threshold_and_scroll() {
    let data = fixture("gate");
    let p = themes().dark;
    let budget = data
        .checkout
        .settings
        .iter()
        .find(|s| &*s.id == "budget")
        .unwrap();
    let doc = document::setting(budget, &data.checkout, p);
    let width = budget.key.width() as u16;
    for w in [width - 1, width, width + 1] {
        let (buf, map) = render(&doc, w, 5, Anchor::default());
        let text = lines(&buf);
        if w < width {
            assert_eq!(&text[..3], ["budgets.session.token", "s", "integer"]);
        } else {
            assert_eq!(&text[..2], ["budgets.session.tokens", "integer"]);
        }
        assert_eq!(buf[(0, 0)].fg, p.accent);
        assert!(buf[(0, 0)].modifier.contains(Modifier::BOLD));
        let page = map.step(Motion::PageDown);
        let (_, next) = render(&doc, w, 5, page);
        assert_eq!(next.first, 4);
        let (end, scrolled) = render(&doc, w, 5, next.step(Motion::End));
        assert_eq!(
            lines(&end).last().unwrap(),
            &format!(
                "{:<padding$}Host only",
                "Scope",
                padding = usize::from(w / 2)
            )
        );
        assert_eq!(scrolled.step(Motion::Start), Anchor::default());
    }
    let empty = document::detail(&data, Item::Section(0), None, p);
    let (buf, _) = render(&empty, 50, 8, Anchor::default());
    assert!(lines(&buf).contains(&"No values supplied for this section.".to_string()));
}

#[test]
fn literal_unicode_boundaries_preserve_spaces_and_empty_lines() {
    let p = themes().light;
    let mut d = Document::default();
    d.text("e\u{301}東門🚲\n\n  +  two  spaces\n", p.accent());
    for width in [6, 7, 8] {
        let rows = d.reflow(width, p);
        let glyphs: Vec<_> = rows
            .iter()
            .filter(|(a, _)| a.line == 0)
            .map(|(_, l)| l.to_string())
            .collect();
        if width < 7 {
            assert_eq!(glyphs, ["e\u{301}東門", "🚲"]);
        } else {
            assert_eq!(glyphs, ["e\u{301}東門🚲"]);
        }
        let spaces = rows
            .iter()
            .filter(|(a, _)| a.line == 2)
            .map(|(_, l)| l.to_string())
            .collect::<String>();
        assert_eq!(spaces, "  +  two  spaces");
        assert_eq!(rows.iter().filter(|(_, l)| l.width() == 0).count(), 2);
        assert!(rows.iter().all(|(_, l)| l.width() <= width));
    }
    assert_eq!(clip("e\u{301}🚲x", 3), "e\u{301}…");
    let (buf, _) = render(&d, 7, 1, Anchor::default());
    assert_eq!(buf[(0, 0)].symbol(), "e\u{301}");
    assert_eq!(buf[(1, 0)].symbol(), "東");
    assert_eq!(buf[(2, 0)].symbol(), " ");
    assert_eq!(buf[(3, 0)].symbol(), "門");
    assert_eq!(buf[(5, 0)].symbol(), "🚲");
    let empty = Document::default();
    let (buf, map) = render(&empty, 10, 2, Anchor::default());
    assert_eq!(lines(&buf), ["", ""]);
    assert_eq!(map.step(Motion::Down), Anchor::default());
}

#[test]
fn transcript_card_clips_in_its_own_rectangle_and_keeps_tool_status() {
    let data = fixture("gate");
    let p = themes().dark;
    let session = data.session.as_ref().unwrap();
    let index = session.cards.iter().position(|c| &*c.id == "read").unwrap();
    let mut buf = Buffer::empty(Rect::new(0, 0, 58, 7));
    buf.set_string(0, 0, "outside", Style::new());
    for (selected, focused, mark, bg) in [
        (false, false, " ", p.surface),
        (true, true, "▌", p.selection),
        (true, false, "│", p.selection),
    ] {
        Row {
            data: &data,
            item: Item::Card(index),
            n: 11,
            filtered: false,
            style: RowStyle {
                palette: p,
                selected,
                focused,
            },
        }
        .render(Rect::new(3, 1, 51, 3), &mut buf);
        assert_eq!(buf[(3, 1)].symbol(), mark);
        assert_eq!(buf[(4, 1)].bg, bg);
        assert_eq!(buf[(5, 1)].fg, p.accent);
        assert_eq!(lines(&buf)[0], "outside");
        assert_eq!(&lines(&buf)[2][5 + mark.len() - 1..], "North gate");
        assert!(lines(&buf)[3].contains("O1 · Completed."));
        assert_eq!(buf[(54, 3)].symbol(), " ");
        assert_eq!(lines(&buf)[4], "");
    }
    let doc = document::card(&session.cards[index], p);
    let (buf, _) = render(&doc, 76, 15, Anchor::default());
    let screen = lines(&buf);
    assert_eq!(
        &screen[3..6],
        [
            "O1 · Completed. The note says north gate.",
            "",
            "Monday — Entrance notice"
        ]
    );
    assert!(screen.contains(&"Café • 東門 • e\u{301} • 🚲".to_string()));
}

#[test]
fn journal_boundary_unsupported_and_exact_selection_cells() {
    let data = fixture("gap");
    let p = themes().light;
    let session = data.session.as_ref().unwrap();
    let mut buf = Buffer::empty(Rect::new(0, 0, 50, 2));
    let row = Row {
        data: &data,
        item: Item::Event(15),
        n: 15,
        filtered: false,
        style: RowStyle {
            palette: p,
            selected: true,
            focused: true,
        },
    };
    row.render(buf.area, &mut buf);
    assert_eq!(
        lines(&buf),
        [
            "▌ ◆ #15   Retry gate check",
            "▌         context.transition_committed"
        ]
    );
    assert_eq!(buf[(0, 0)].fg, p.accent);
    assert_eq!(buf[(2, 0)].symbol(), "◆");
    assert_eq!(buf[(10, 1)].fg, p.muted);
    assert_eq!(buf[(10, 0)].bg, p.selection);
    let unsupported = document::record(&session.journal[24], p);
    let (raw, _) = render(&unsupported, 54, 9, Anchor::default());
    assert_eq!(
        lines(&raw)[7],
        "! Unsupported version 99. Payload withheld."
    );
    assert_eq!(raw[(0, 7)].fg, p.warning);
    assert!(!unsupported.describe().contains("Client"));
}
