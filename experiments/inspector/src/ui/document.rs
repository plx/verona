//! Detail content in source lines. Reflow carries a source offset, never a terminal y (#144).

use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    browse::{Anchor, Item},
    data::{Bundle, Card, Checkout, Record, Recorded, Setting, Snapshot},
    theme::Palette,
};

#[derive(Default)]
pub struct Document {
    lines: Vec<SourceLine>,
}

struct SourceLine {
    label: String,
    text: String,
    style: Style,
}

impl Document {
    pub fn text(&mut self, text: &str, style: Style) {
        self.field("", text, style);
    }

    pub fn space(&mut self) {
        self.text("", Style::new());
    }

    pub fn field(&mut self, label: &str, text: &str, style: Style) {
        for (i, line) in text.split('\n').enumerate() {
            self.lines.push(SourceLine {
                label: if i > 0 && !label.is_empty() {
                    " ".into()
                } else {
                    label.into()
                },
                text: line.into(),
                style,
            });
        }
    }

    pub fn describe(&self) -> String {
        self.lines
            .iter()
            .map(|l| {
                if l.label.trim().is_empty() {
                    l.text.clone()
                } else {
                    format!("{}  {}", l.label, l.text)
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn reflow(&self, width: usize, p: Palette) -> Vec<(Anchor, Line<'_>)> {
        let mut output = Vec::new();
        for (line, source) in self.lines.iter().enumerate() {
            let indent = if source.label.is_empty() {
                0
            } else {
                12.min(width / 2)
            };
            let mut byte = 0;
            loop {
                let left = &source.text[byte..];
                let take = wrap_at(left, width.saturating_sub(indent));
                let label = if byte == 0 { source.label.as_str() } else { "" };
                output.push((
                    Anchor { line, byte },
                    Line::from(vec![
                        Span::styled(format!("{label:indent$}"), p.muted()),
                        Span::styled(&left[..take], source.style),
                    ]),
                ));
                byte += take;
                if byte == source.text.len() || take == 0 {
                    break;
                }
            }
        }
        output
    }
}

/// Prefer a word boundary. The next row starts at the exact next grapheme,
/// including spaces in literal code and diff bodies.
fn wrap_at(text: &str, width: usize) -> usize {
    let (mut used, mut word) = (0, 0);
    for (i, g) in text.grapheme_indices(true) {
        used += g.width();
        if used > width {
            return if word > 0 { word } else { i };
        }
        if g == " " {
            word = i + 1;
        }
    }
    text.len()
}

pub fn detail(data: &Bundle, item: Item, state: Option<&Snapshot>, p: Palette) -> Document {
    let c = &data.checkout;
    let mut d = Document::default();
    match item {
        Item::Section(i) => {
            let s = &c.sections[i];
            d.text(&s.id, p.accent());
            d.space();
            d.field("Owner", &s.owner, p.strong());
            d.field("Scope", &s.scope, Style::new());
            d.space();
            if s.keys.is_empty() {
                d.text("No values supplied for this section.", p.muted());
            } else {
                d.text("SUPPLIED KEYS", p.muted());
                for &k in &s.keys {
                    d.text(&c.settings[k].key, Style::new());
                }
            }
        }
        Item::Key(i) => return setting(&c.settings[i], c, p),
        Item::Card(i) => {
            if let Some(s) = &data.session {
                return card(&s.cards[i], p);
            }
        }
        Item::Event(n) => {
            if let Some(s) = &data.session {
                d = record(&s.journal[n - 1], p);
                if let Some(state) = state {
                    for card in state
                        .active
                        .iter()
                        .map(|&i| &s.cards[i])
                        .filter(|c| c.sources.contains(&n))
                    {
                        d.space();
                        d.field("Active", &card.title, p.accent());
                    }
                }
            }
        }
    }
    d
}

pub fn setting(key: &Setting, c: &Checkout, p: Palette) -> Document {
    let mut d = Document::default();
    d.text(&key.key, p.accent());
    d.text(&key.kind, p.muted());
    d.space();
    d.field("Merged", key.merged_value(), p.strong());
    d.field(
        "From",
        key.source.as_deref().unwrap_or("absent"),
        Style::new(),
    );
    d.space();
    d.field("Applied", key.applied_value(), p.accent());
    d.field(
        "Authority",
        key.applied_source.as_deref().unwrap_or("none"),
        Style::new(),
    );
    if &*key.usage == "active" {
        d.field("Use", &key.usage, Style::new());
    } else {
        d.space();
        let reason = match &*key.usage {
            "host only" => "Checkout values cannot override the host.",
            "untrusted checkout" => "Blocked. The checkout command cannot run.",
            "redacted" => "Value withheld.",
            "unknown key" | "unknown section" => "No applied value was recorded.",
            _ => "",
        };
        d.text(&format!("! {}", key.usage), p.warning());
        if !reason.is_empty() {
            d.text(reason, Style::new());
        }
    }
    d.space();
    d.text(
        &format!("EARLIER SOURCES  {}", key.overridden.len()),
        p.muted(),
    );
    for (i, earlier) in key.overridden.iter().enumerate() {
        d.text(&format!("{}  {earlier}", i + 1), Style::new());
    }
    if let Some(s) = c.sections.iter().find(|s| &*s.id == key.section()) {
        d.space();
        d.field("Section", &s.id, p.strong());
        d.field("Owner", &s.owner, Style::new());
        d.field("Scope", &s.scope, Style::new());
    }
    d
}

/// Keep layer order, including replacements and reordering in other bundles.
pub fn changes(before: &Recorded, after: &Recorded, p: Palette) -> Document {
    let mut d = Document::default();
    for (field, old, new) in [
        ("Role", &before.role, &after.role),
        ("Mode", &before.mode, &after.mode),
        ("Override", &before.model_override, &after.model_override),
    ] {
        if old != new {
            let old = old.as_deref().unwrap_or("not recorded yet");
            let new = new.as_deref().unwrap_or("not recorded yet");
            d.field(field, &format!("{old} → {new}"), p.strong());
        }
    }
    if before.layers != after.layers {
        let refs = |layers: &[usize]| {
            layers
                .iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let layers = if let Some(added) = after.layers.strip_prefix(before.layers.as_slice()) {
            format!("Added {}", refs(added))
        } else if let Some(removed) = before.layers.strip_prefix(after.layers.as_slice()) {
            format!("Removed {}", refs(removed))
        } else {
            format!("{} → {}", refs(&before.layers), refs(&after.layers))
        };
        d.field("Layers", &layers, p.accent());
    }
    if d.lines.is_empty() {
        d.text("No recorded settings changed.", p.muted());
    }
    d
}

pub fn card(c: &Card, p: Palette) -> Document {
    let mut d = Document::default();
    d.text(&c.title, p.accent());
    d.text(&c.role, p.muted());
    d.space();
    d.text(&c.body, Style::new());
    d.space();
    let sources = c
        .sources
        .iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join("  ");
    d.field("Events", &sources, p.strong());

    d
}

pub fn record(e: &Record, p: Palette) -> Document {
    let mut d = Document::default();
    d.text(&e.summary, p.accent());
    d.text(&e.kind, p.strong());
    d.space();
    d.field("Event", &format!("#{}", e.seq), p.strong());
    d.field("Time", &e.at, Style::new());
    d.field("Schema", &format!("v{}", e.version), Style::new());
    if e.version == 1 {
        d.field(
            "Client",
            e.client.as_deref().unwrap_or("none · internal"),
            Style::new(),
        );
        d.space();
        d.text(
            e.detail.as_deref().unwrap_or("No additional body."),
            Style::new(),
        );
    } else {
        d.space();
        d.text(
            &format!("! Unsupported version {}. Payload withheld.", e.version),
            p.warning(),
        );
    }
    d
}
