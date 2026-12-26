//! The same rows mount in a real frame or an isolated Ratatui buffer (#144).

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    text::{Line, Span},
    widgets::{Block, Widget},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The cursor is at the end of navigation input, so keep that end visible.
pub fn input_tail(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut start = text.len();
    let mut remaining = width - 1;
    for (i, g) in text.grapheme_indices(true).rev() {
        if g.width() > remaining {
            break;
        }
        remaining -= g.width();
        start = i;
    }
    format!("…{}", &text[start..])
}

use crate::{
    browse::Item,
    data::{Bundle, Card, Record},
    theme::Palette,
};

pub fn clip(text: &str, width: usize) -> String {
    let single = text.split('\n').next().unwrap_or_default();
    if single.width() <= width && single == text {
        return single.into();
    }
    if width == 0 {
        return String::new();
    }
    let mut space = width - 1;
    let mut s = String::new();
    for g in single.graphemes(true) {
        if g.width() > space {
            break;
        }
        s.push_str(g);
        space -= g.width();
    }
    s.push('…');
    s
}

#[derive(Clone, Copy)]
pub struct RowStyle {
    pub palette: Palette,
    pub selected: bool,
    pub focused: bool,
}

impl RowStyle {
    fn paint(self, area: Rect, buf: &mut Buffer) -> Rect {
        let p = self.palette;
        let bg = if self.selected {
            p.selection
        } else {
            p.surface
        };
        Block::new().style(p.base().bg(bg)).render(area, buf);
        if self.selected {
            let mark = if self.focused { "▌" } else { "│" };
            for y in area.top()..area.bottom() {
                buf.set_string(
                    area.x,
                    y,
                    mark,
                    if self.focused { p.accent() } else { p.muted() },
                );
            }
        }
        Rect::new(
            area.x + 2,
            area.y,
            area.width.saturating_sub(3),
            area.height,
        )
    }
}

pub struct Row<'a> {
    pub data: &'a Bundle,
    pub item: Item,
    pub style: RowStyle,
    pub n: usize,
    pub filtered: bool,
}

impl Widget for Row<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() {
            return;
        }
        let a = self.style.paint(area, buf);
        let p = self.style.palette;
        let c = &self.data.checkout;
        let w = usize::from(a.width);
        match self.item {
            Item::Section(i) => {
                let s = &c.sections[i];
                let count = if s.keys.is_empty() {
                    "empty".into()
                } else {
                    s.keys.len().to_string()
                };
                let label = clip(&s.id, w.saturating_sub(count.len() + 1));
                let gap = " ".repeat(w.saturating_sub(label.width() + count.len()));
                Line::from(vec![
                    Span::styled(label, p.accent()),
                    Span::raw(gap),
                    Span::styled(count, p.muted()),
                ])
                .render(a, buf);
            }
            Item::Key(i) => {
                let k = &c.settings[i];
                let path = if self.filtered {
                    &k.key[..]
                } else {
                    k.key.get(k.section().len() + 1..).unwrap_or(&k.key)
                };
                let value = clip(k.applied_value(), w / 3);
                let indent = if self.filtered { "" } else { "  " };
                let name = clip(path, w.saturating_sub(value.width() + indent.len() + 2));
                let gap = " ".repeat(w.saturating_sub(name.width() + indent.len() + value.width()));
                let status = if &*k.usage == "active" {
                    p.muted()
                } else {
                    p.warning()
                };
                Line::from(vec![
                    Span::raw(indent),
                    Span::raw(name),
                    Span::raw(gap),
                    Span::styled(value, status),
                ])
                .render(a, buf);
            }
            Item::Card(i) => {
                if let Some(s) = &self.data.session {
                    card(a, buf, &s.cards[i], p);
                }
            }
            Item::Event(n) => {
                if let Some(s) = &self.data.session {
                    journal(a, buf, &s.journal[n - 1], n == self.n, p);
                }
            }
        }
    }
}

fn at(a: Rect, y: u16) -> Rect {
    Rect::new(a.x, a.y + y, a.width, u16::from(y < a.height))
}

fn card(a: Rect, buf: &mut Buffer, card: &Card, p: Palette) {
    let w = usize::from(a.width);
    let source = card
        .sources
        .iter()
        .max()
        .map(|n| format!("#{n}"))
        .unwrap_or_default();
    let role = clip(
        &card.role.to_uppercase(),
        w.saturating_sub(source.len() + 1),
    );
    let gap = " ".repeat(w.saturating_sub(role.width() + source.len()));
    Line::from(vec![
        Span::styled(role, p.accent()),
        Span::raw(gap),
        Span::styled(source, p.muted()),
    ])
    .render(at(a, 0), buf);
    Line::styled(clip(&card.title, w), p.strong()).render(at(a, 1), buf);
    let mut preview = super::document::Document::default();
    preview.text(&card.body, p.muted());
    let body = preview.reflow(w, p);
    let limit = a.height.saturating_sub(2) as usize;
    let more = body.len() > limit;
    for (i, (_, line)) in body.into_iter().take(limit).enumerate() {
        let rect = at(a, i as u16 + 2);
        if more && i + 1 == limit {
            let text = line.to_string();
            Line::styled(clip(&format!("{}…", text.trim_end()), w), p.muted()).render(rect, buf);
        } else {
            line.render(rect, buf);
        }
    }
}

fn journal(a: Rect, buf: &mut Buffer, e: &Record, pinned: bool, p: Palette) {
    let w = usize::from(a.width);
    let number = format!("#{:<4} ", e.seq);
    let pin = if pinned { "◆ " } else { "  " };
    let summary = clip(&e.summary, w.saturating_sub(number.len() + 2));
    let seq_style = if pinned { p.accent() } else { p.muted() };
    let style = if e.version == 1 {
        p.strong()
    } else {
        p.warning()
    };
    if a.height == 1 {
        let kind = clip(&e.kind, 28);
        let gap = " ".repeat(30 - kind.width());
        let compact = clip(&e.summary, w.saturating_sub(number.len() + 32));
        Line::from(vec![
            Span::styled(pin, seq_style),
            Span::styled(number, seq_style),
            Span::styled(kind, p.muted()),
            Span::raw(gap),
            Span::styled(compact, style),
        ])
        .render(a, buf);
    } else {
        let indent = if w >= 36 { "        " } else { "  " };
        Line::from(vec![
            Span::styled(pin, seq_style),
            Span::styled(&number, seq_style),
            Span::styled(summary, style),
        ])
        .render(at(a, 0), buf);
        let kind = clip(&e.kind, w.saturating_sub(indent.len()));
        Line::from(vec![Span::raw(indent), Span::styled(kind, p.muted())]).render(at(a, 1), buf);
    }
}

pub fn identity(data: &Bundle, item: Item) -> String {
    match item {
        Item::Section(i) => format!("section/{}", data.checkout.sections[i].id),
        Item::Key(i) => format!("key/{}", data.checkout.settings[i].id),
        Item::Card(i) => format!(
            "card/{}",
            data.session
                .as_ref()
                .expect("card belongs to session")
                .cards[i]
                .id
        ),
        Item::Event(n) => format!("event/{n}"),
    }
}

impl Row<'_> {
    pub fn node(&self, area: Rect) -> crate::semantic::Node {
        use crate::semantic::{Node, Role, Target};
        let c = &self.data.checkout;
        let (name, description) = match self.item {
            Item::Section(i) => {
                let s = &c.sections[i];
                (
                    s.id.to_string(),
                    format!("{} · {} · {} values", s.owner, s.scope, s.keys.len()),
                )
            }
            Item::Key(i) => {
                let k = &c.settings[i];
                (
                    k.key.to_string(),
                    format!("{} · {} · {}", k.kind, k.applied_value(), k.usage),
                )
            }
            Item::Card(i) => {
                let card = &self
                    .data
                    .session
                    .as_ref()
                    .expect("card belongs to session")
                    .cards[i];
                (
                    card.title.to_string(),
                    format!("{} · {}", card.role, card.body),
                )
            }
            Item::Event(n) => {
                let e = &self
                    .data
                    .session
                    .as_ref()
                    .expect("event belongs to session")
                    .journal[n - 1];
                let pin = if n == self.n { " · pinned" } else { "" };
                (
                    format!("#{n} {}", e.summary),
                    format!("{} · v{}{pin}", e.kind, e.version),
                )
            }
        };
        let mut node = Node::new(identity(self.data, self.item), Role::ListItem, name, area)
            .bind(Target::Row(self.item), super::SELECT);
        node.description = description;
        node
    }
}
