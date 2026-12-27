//! Styled, scrollable source lines with logical anchors (#144).

use crate::{
    browser::{Anchor, Row, label},
    client::{Inspector, Msg, State},
    fixture::{Checkout, Recorded, Seq, Session, Setting, Snapshot},
    theme::{Palette, line, run},
};
use tui_lipan::prelude::*;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

struct SourceLine {
    tag: &'static str,
    text: String,
    style: Style,
}

#[derive(Default)]
pub struct Document(Vec<SourceLine>);

/// Byte ranges in one logical line. Keep whitespace, preferring word breaks.
pub fn fold(text: &str, width: usize) -> Vec<(usize, &str)> {
    let mut result = vec![];
    let mut start = 0;
    let mut last_space = 0;
    let mut used = 0;
    for (index, g) in text.grapheme_indices(true) {
        let w = g.width();
        while used + w > width && index > start {
            let end = if last_space > start {
                last_space
            } else {
                index
            };
            result.push((start, &text[start..end]));
            start = end;
            used = text[start..index].width();
        }
        if g.chars().all(char::is_whitespace) {
            last_space = index + g.len()
        }
        used += w;
    }
    result.push((start, &text[start..]));
    result
}

impl Document {
    pub fn field(&mut self, tag: &'static str, value: impl ToString, style: Style) {
        for text in value.to_string().split('\n') {
            self.0.push(SourceLine {
                tag,
                text: text.to_owned(),
                style,
            });
        }
    }
    pub fn prose(&mut self, value: impl ToString, style: Style) {
        self.field("", value, style)
    }
    pub fn blank(&mut self) {
        self.prose("", Style::new())
    }

    pub fn scroll(
        self,
        size: (u16, u16),
        anchor: Anchor,
        p: Palette,
        link: &Link<Msg>,
        dialog: bool,
    ) -> Element {
        let (width, height) = size;
        let base = p.bar();
        let mut anchors = vec![];
        let mut lines = vec![];
        for (n, source) in self.0.into_iter().enumerate() {
            let tag_width = if source.tag.is_empty() { 0 } else { 11 };
            let available = usize::from(width).saturating_sub(tag_width + 4).max(2);
            for (byte, part) in fold(&source.text, available) {
                let tag = if byte == 0 { source.tag } else { "" };
                let text = line(
                    [
                        run(format!("  {tag:<tag_width$}"), p.dim()),
                        run(part, source.style),
                    ],
                    base,
                );
                anchors.push(Anchor { line: n, byte });
                lines.push(text.key(format!("source-{width}-{n}-{byte}")));
            }
        }
        let offset = anchors
            .partition_point(|item| *item <= anchor)
            .saturating_sub(1)
            .min(anchors.len().saturating_sub(usize::from(height)));
        // A controlled offset alone can be treated as an acknowledgement of
        // Lipan's current resize anchor. Re-resolve our source position on reflow.
        let target = anchors.get(offset).copied().unwrap_or_default();
        let key = if dialog { "notes" } else { "detail" };
        let area = ScrollView::new()
            .border(false)
            .children(lines)
            .width(Length::Px(width))
            .height(Length::Px(height))
            .scrollbar(false)
            .show_scroll_indicators(false)
            .smooth_wheel_scroll(false)
            .offset(offset)
            .scroll_to_key(format!("source-{width}-{}-{}", target.line, target.byte))
            .on_scroll_to(link.callback(move |index: usize| {
                let anchor = anchors.get(index).copied().unwrap_or_default();
                if dialog {
                    Msg::DialogScroll(anchor)
                } else {
                    Msg::Scrolled(anchor)
                }
            }))
            .scroll_keys(ScrollKeymap::ARROWS | ScrollKeymap::HOME_END)
            .style(base)
            .focusable(true)
            .key(key)
            .automation_id(key)
            .semantic_name(if dialog { "Information" } else { "Detail" });
        if dialog {
            area
        } else {
            MouseRegion::new()
                .bubble_mouse_down(true)
                .on_mouse_down(link.callback(|_| Msg::Focus(true)))
                .child(area)
                .into()
        }
    }
}

pub fn setting(doc: &mut Document, cfg: &Checkout, k: &Setting, p: Palette, show_section: bool) {
    let plain = Style::new().fg(p.text);
    let usage = k.usage.text();
    let merged = if usage == "redacted" {
        "redacted"
    } else {
        "absent"
    };
    let applied = match usage {
        "redacted" => "redacted",
        "unknown section" | "unknown key" => "unknown",
        "untrusted checkout" | "host only" => "disallowed",
        _ => "absent",
    };
    doc.prose(&k.key, plain.bold());
    doc.field("Type", &k.kind, p.dim());
    doc.blank();
    doc.field("Merged", label(&k.merged, merged), plain.bold());
    doc.field("Winner", label(&k.source, "absent"), plain);
    doc.blank();
    doc.field("Applied", label(&k.applied, applied), p.accent());
    doc.field("Authority", label(&k.applied_source, "absent"), plain);
    doc.blank();
    let rule = match usage {
        "host only" => "! host only · Checkout values cannot override a host setting.".to_owned(),
        "untrusted checkout" => "! untrusted checkout · Blocked. Never run.".to_owned(),
        "unknown key" => "! unknown key · No applied value is known.".to_owned(),
        "unknown section" => "! unknown section · No registered owner.".to_owned(),
        "redacted" => "! redacted · Values are withheld.".to_owned(),
        other => other.to_owned(),
    };
    doc.prose(
        rule,
        if usage == "active" {
            p.accent()
        } else {
            p.warn()
        },
    );
    doc.blank();
    doc.prose(
        format!("Earlier sources  ·  {}", k.overridden.len()),
        plain.bold(),
    );
    for (index, source) in k.overridden.iter().enumerate() {
        doc.prose(format!("{:>2}   {source}", index + 1), p.dim());
    }
    if !show_section {
        return;
    }
    let section = &cfg.sections[k.section];
    doc.blank();
    doc.field("Section", section.id.to_string(), plain);
    doc.field("Owner", section.owner.to_string(), plain);
    doc.field("Scope", section.scope.to_string(), plain);
}

pub fn recorded_fields(doc: &mut Document, r: &Recorded, p: Palette) {
    let normal = Style::new().fg(p.text);
    doc.field("Role", label(&r.role, "not recorded yet"), normal);
    doc.field(
        "Override",
        label(&r.model_override, "not recorded yet"),
        normal,
    );
    doc.field("Mode", label(&r.mode, "not recorded yet"), p.accent());
}

/// Use the accepted reply for N. Its predecessor is a lookup in the same immutable bundle.
pub fn recorded_changes(
    doc: &mut Document,
    session: &Session,
    at: Seq,
    current: Option<&Snapshot>,
    p: Palette,
) {
    let Some(previous) = Seq::new(at.get() - 1) else {
        doc.prose("No previous event", p.dim());
        return;
    };
    doc.prose(format!("Event #{previous} → #{at}"), p.accent());
    doc.blank();
    let Some(current) = current else {
        doc.prose("Loading recorded settings…", p.dim());
        return;
    };
    let Some(after) = &current.recorded else {
        doc.prose(format!("Recorded settings unavailable at #{at}"), p.warn());
        return;
    };
    let Some(before) = &session.states[session.read(previous)].recorded else {
        doc.prose(
            format!("Recorded settings unavailable at #{previous}"),
            p.warn(),
        );
        return;
    };
    let mut changed = false;
    for (field, old, new) in [
        ("Role", &before.role, &after.role),
        ("Mode", &before.mode, &after.mode),
        ("Override", &before.model_override, &after.model_override),
    ] {
        if old != new {
            let old = label(old, "not recorded yet");
            let new = label(new, "not recorded yet");
            doc.field(field, format!("{old} → {new}"), Style::new().fg(p.text));
            changed = true;
        }
    }
    if before.layers != after.layers {
        let refs = |layers: &[Seq]| {
            layers
                .iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let change = if let Some(added) = after.layers.strip_prefix(&before.layers[..]) {
            format!("Added {}", refs(added))
        } else if let Some(removed) = before.layers.strip_prefix(&after.layers[..]) {
            format!("Removed {}", refs(removed))
        } else {
            format!("{} → {}", refs(&before.layers), refs(&after.layers))
        };
        doc.field("Layers", change, Style::new().fg(p.text));
    } else if !changed {
        doc.prose("No recorded settings changed", p.dim());
    }
}

pub fn detail(
    app: &Inspector,
    s: &State,
    p: Palette,
    empty: &str,
    g: &crate::view::Geometry,
) -> (&'static str, Document) {
    let cfg = &app.data.checkout;
    let mut doc = Document::default();
    let plain = Style::new().fg(p.text);
    let title = match s.page().selected() {
        Some(Row::Section(i)) => {
            let section = &cfg.sections[i];
            doc.prose(&section.id, plain.bold());
            doc.blank();
            doc.field("Owner", &section.owner, plain);
            doc.field("Scope", &section.scope, plain);
            doc.blank();
            if section.keys.is_empty() {
                doc.prose("No values supplied.", p.dim());
            } else {
                doc.prose("Keys in this section", p.accent());
                for &key in &section.keys {
                    doc.prose(&cfg.settings[key].key, plain)
                }
            }
            doc.blank();
            doc.prose(
                "Scope describes the section. Each key has its own rule.",
                p.dim(),
            );
            "Section"
        }
        Some(Row::Key(i)) => {
            setting(
                &mut doc,
                cfg,
                &cfg.settings[i],
                p,
                !g.section_visible(app, s),
            );
            "Key detail"
        }
        Some(Row::Card(i)) => {
            let session = app.data.session.as_ref().expect("session");
            let c = &session.cards[i];
            doc.prose(&c.title, plain.bold());
            doc.field("Role", &c.role, p.accent());
            if let Some(status) = &c.status {
                doc.field("Status", status, plain)
            }
            doc.blank();
            doc.prose(&c.body, plain);
            doc.blank();
            doc.prose("Source events", p.accent());
            let chosen = s
                .page()
                .links(&app.data, app.moment(s))
                .get(s.page().reference)
                .copied();
            for &seq in &c.sources {
                let selected = chosen == Some(Row::Event(seq));
                let event = session.event(seq);
                doc.prose(
                    format!(
                        "{} #{seq}   {}",
                        if selected { "›" } else { " " },
                        event.summary
                    ),
                    if selected { plain.bold() } else { p.dim() },
                );
            }
            if !c.sources.is_empty() {
                doc.blank();
                doc.prose("o  Open in Journal", p.accent())
            }
            "Entry"
        }
        Some(Row::Event(n)) => {
            let session = app.data.session.as_ref().expect("session");
            let e = session.event(n);
            doc.prose(format!("#{n}   {}", e.summary), plain.bold());
            doc.blank();
            doc.prose(&e.kind, p.accent());
            doc.field("Time", &e.at, plain);
            doc.field("Schema", format!("v{}", e.version), plain);
            doc.blank();
            if e.version == 1 {
                doc.prose("Client projection", p.dim());
                doc.prose(label(&e.client, "No client projection"), plain);
                doc.blank();
                doc.prose("Recorded detail", p.dim());
                doc.prose(label(&e.detail, "No body supplied."), plain);
                let links = s.page().links(&app.data, app.moment(s));
                if !links.is_empty() {
                    doc.blank();
                    doc.prose(format!("Active at #{}", s.at().expect("position")), p.dim());
                    for (i, row) in links.iter().enumerate() {
                        if let Row::Card(index) = row {
                            let mark = if i == s.page().reference { "›" } else { " " };
                            doc.prose(
                                format!("{mark} {}", session.cards[*index].title),
                                plain.bold(),
                            );
                        }
                    }
                    doc.blank();
                    doc.prose("o  Open in Resolved", p.accent());
                }
            } else {
                doc.prose(
                    format!("! Unsupported version {}. Payload hidden.", e.version),
                    p.warn(),
                );
            }
            "Envelope"
        }
        None => {
            doc.prose(empty, p.dim());
            "Detail"
        }
    };
    if g.width >= 120
        && g.rows >= 30
        && matches!(s.page().selected(), Some(Row::Card(_) | Row::Event(_)))
        && let Some(r) = app.moment(s).and_then(|m| m.recorded.as_ref())
    {
        let session = app.data.session.as_ref().expect("session");
        doc.blank();
        doc.blank();
        doc.prose(
            format!("Recorded settings   ·   #{}", s.at().expect("position")),
            p.accent(),
        );
        doc.blank();
        recorded_fields(&mut doc, r, p);
        doc.blank();
        if r.layers.is_empty() {
            doc.prose("Layers · not recorded yet", p.dim())
        } else {
            doc.prose("Applied layers  ·  oldest first", p.dim());
            for &layer in &r.layers {
                let event = session.event(layer);
                doc.prose(format!("  #{:<6}   {}", layer.get(), event.summary), plain);
            }
            doc.blank();
            doc.prose("i  Inspect layers", p.accent());
        }
    }
    (title, doc)
}
