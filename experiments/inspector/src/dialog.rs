//! Root-portal dialogs and their focused regions (#144).

use crate::{
    browser::{Anchor, Row, label},
    client::{Inspector, Msg, State},
    document::Document,
    theme::{Palette, clip, line, run},
};
use tui_lipan::prelude::*;

pub const CHANGES_ID: &str = "recorded/changes";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Help,
    Sections,
    Diagnostics,
    Recorded,
}

impl Kind {
    pub fn has_notes(self) -> bool {
        self != Kind::Sections
    }
}

#[derive(Clone)]
pub struct Dialog {
    pub kind: Kind,
    pub cursor: usize,
    pub count: usize,
    pub notes: bool,
    pub anchor: Anchor,
    /// A separate scroll position while comparing. Keep the layer cursor and focus intact.
    pub comparison: Option<Anchor>,
}

impl Dialog {
    pub fn new(kind: Kind, app: &Inspector, s: &State) -> Self {
        let count = match kind {
            Kind::Help => 0,
            Kind::Diagnostics => app.data.checkout.diagnostics.len(),
            Kind::Sections => app.data.checkout.sections.len(),
            Kind::Recorded => app
                .moment(s)
                .and_then(|m| m.recorded.as_ref())
                .map_or(0, |r| r.layers.len()),
        };
        Self {
            kind,
            cursor: 0,
            count,
            notes: count == 0,
            anchor: Anchor::default(),
            comparison: None,
        }
    }

    fn notes_focused(&self) -> bool {
        self.notes || self.comparison.is_some()
    }

    pub fn focus(&self) -> &'static str {
        if self.notes_focused() {
            "notes"
        } else {
            "choices"
        }
    }

    pub fn target(&self, app: &Inspector, s: &State) -> Option<Row> {
        match self.kind {
            Kind::Help => None,
            Kind::Diagnostics => Some(Row::Key(
                app.data.checkout.diagnostics.get(self.cursor)?.key,
            )),
            Kind::Sections => (self.cursor < self.count).then_some(Row::Section(self.cursor)),
            Kind::Recorded if self.comparison.is_some() => None,
            Kind::Recorded => Some(Row::Event(
                *app.moment(s)?.recorded.as_ref()?.layers.get(self.cursor)?,
            )),
        }
    }

    fn notes(&self, app: &Inspector, s: &State, p: Palette) -> Document {
        let cfg = &app.data.checkout;
        let normal = Style::new().fg(p.text);
        let mut doc = Document::default();
        match self.kind {
            Kind::Help => {
                for (keys, action) in [
                    ("1  2  3", "Settings  /  Resolved  /  Journal"),
                    ("↑ ↓", "Move one item or scroll the detail"),
                    ("Home End", "First or last · PgUp / PgDn move a page"),
                    ("Tab  ⇧Tab", "Change focus between list and detail"),
                    ("/", "Search · Enter accepts · Esc cancels"),
                    ("Enter", "Inspect an item or apply a journal event"),
                    ("Space", "Inspect a journal event without applying"),
                    ("s  d", "Sections or diagnostics in Settings"),
                    ("g", "Go to an exact event number"),
                    ("[  ]  h", "Previous, next or head, even if filtered"),
                    ("i", "Recorded settings at the chosen event"),
                    ("v", "In Recorded, compare with the previous event"),
                    ("← →  o", "Choose a source, then open its origin"),
                    ("Esc", "Back, dismiss or clear a search"),
                    ("t  ?  q", "Change theme, help or quit"),
                ] {
                    doc.field(keys, action, normal)
                }
                doc.blank();
                doc.prose(
                    "›  Selection    ▸  Focus    ◆  Applied boundary",
                    p.accent(),
                );
                doc.prose("Read only. The checkout stays at its current settings when you move through history.",p.dim());
            }
            Kind::Diagnostics => {
                if let Some(d) = cfg.diagnostics.get(self.cursor) {
                    let key = &cfg.settings[d.key];
                    doc.prose(format!("{}   {}", d.id.text(), key.key), p.warn());
                    doc.prose(label(&key.source, "Source absent"), p.dim());
                    doc.blank();
                    doc.prose(&d.message, normal);
                } else {
                    doc.prose("No diagnostics supplied.", p.dim())
                }
            }
            Kind::Sections => doc.prose("No sections supplied.", p.dim()),
            Kind::Recorded if self.comparison.is_some() => crate::document::recorded_changes(
                &mut doc,
                app.data.session.as_ref().expect("session"),
                s.at().expect("position"),
                app.moment(s),
                p,
            ),
            Kind::Recorded => match app.moment(s) {
                None => doc.prose("Loading recorded settings…", p.dim()),
                Some(state) if state.error.is_some() => {
                    doc.prose("Recorded settings unavailable", p.warn());
                    doc.prose(label(&state.error, "unavailable"), normal);
                }
                Some(state) => {
                    let r = state
                        .recorded
                        .as_ref()
                        .expect("validated recorded settings");
                    crate::document::recorded_fields(&mut doc, r, p);
                    doc.blank();
                    if self.count == 0 {
                        doc.prose("Layers · not recorded yet", p.dim())
                    } else {
                        doc.prose("Applied layers  ·  oldest first", p.dim())
                    }
                }
            },
        }
        doc
    }

    fn choices(&self, app: &Inspector, s: &State, p: Palette, width: usize) -> Vec<ListItem> {
        let cfg = &app.data.checkout;
        match self.kind {
            Kind::Help => vec![],
            Kind::Sections => cfg
                .sections
                .iter()
                .map(|group| {
                    ListItem::new(group.id.to_string())
                        .id(group.id.text())
                        .description(format!("{}   {:>2}", group.owner, group.keys.len()))
                        .description_style(p.dim())
                })
                .collect(),
            Kind::Diagnostics => cfg
                .diagnostics
                .iter()
                .map(|d| {
                    ListItem::from_spans([
                        run(format!("{}   ", d.id.text()), p.warn()),
                        run(
                            clip(cfg.settings[d.key].key.text(), width.saturating_sub(10)),
                            Style::new(),
                        ),
                    ])
                    .id(d.id.text())
                })
                .collect(),
            Kind::Recorded => app
                .moment(s)
                .and_then(|m| m.recorded.as_ref())
                .into_iter()
                .flat_map(|r| r.layers.iter())
                .enumerate()
                .map(|(i, &n)| {
                    let e = app.data.session.as_ref().expect("session").event(n);
                    ListItem::from_spans([
                        run(format!("#{n}   "), p.accent()),
                        run(&e.summary, Style::new()),
                    ])
                    .id(format!("{i}-{n}"))
                })
                .collect(),
        }
    }

    pub fn render(&self, app: &Inspector, ctx: &Context<Inspector>, p: Palette) -> Element {
        let s = &ctx.state;
        let rect = ctx.viewport();
        let width = (rect.w - 4).min(74);
        let height = (rect.h - 4).min(match self.kind {
            Kind::Help => 23,
            Kind::Sections => 25,
            Kind::Recorded | Kind::Diagnostics => 18,
        });
        let w = width - 2;
        let mut h = height - 3;
        let (title, hints) = match self.kind {
            Kind::Help => ("Keyboard help".to_owned(), "↑ ↓ Scroll   Esc Close"),
            Kind::Sections => ("Jump to section".to_owned(), "Enter Jump   Esc Close"),
            Kind::Diagnostics => (
                "Checkout diagnostics".to_owned(),
                "Enter Open key   Tab Details   Esc Close",
            ),
            Kind::Recorded => {
                let head = app.data.session.as_ref().expect("session").head;
                (
                    format!("Recorded settings   {}/{}", s.at().expect("position"), head),
                    "o Open layer   Tab Details   Esc Close",
                )
            }
        };
        let mut content = VStack::new()
            .width(Length::Px(w))
            .height(Length::Px(h + 1))
            .style(p.bar());
        if self.kind == Kind::Recorded {
            h -= 1;
            content = content.child(
                Checkbox::new(self.comparison.is_some())
                    .label("v  Changes since previous event")
                    .padding((0, 2))
                    .height(Length::Px(1))
                    .style(p.bar())
                    .label_style(p.bar())
                    .checked_style(p.accent())
                    .unchecked_style(p.dim())
                    .focusable(false)
                    .on_toggle(ctx.link().callback(|_| Msg::ToggleChanges))
                    .automation_id(CHANGES_ID)
                    .semantic_name("Changes since previous event"),
            );
        }
        let count = if self.comparison.is_some() {
            0
        } else {
            self.count
        };
        let n = if self.kind == Kind::Sections {
            h
        } else {
            (count.min(usize::from(h - 6))) as u16
        };
        if n < h || count == 0 {
            let notes = self.notes(app, s, p);
            content = content.child(notes.scroll(
                (w, if count == 0 { h } else { h - n }),
                self.comparison.unwrap_or(self.anchor),
                p,
                ctx.link(),
                true,
            ));
        }
        if count > 0 {
            let choices = List::new()
                .items(self.choices(app, s, p, usize::from(w)))
                .activate_on_click(false)
                .selected(self.cursor)
                .style(p.bar())
                .width(Length::Px(w))
                .height(Length::Px(n))
                .selection_full_width(true)
                .selection_style(p.selected())
                .selection_symbol(Some("› "))
                .selection_symbol_style(p.accent())
                .item_horizontal_padding((0, 1))
                .show_scroll_indicators(false)
                .scrollbar(false)
                .on_select(
                    ctx.link()
                        .callback(|event: ListEvent| Msg::DialogCursor(event.index)),
                )
                .on_item_click(
                    ctx.link()
                        .callback(|event: ListEvent| Msg::DialogCursor(event.index)),
                )
                .on_activate(
                    ctx.link()
                        .callback(|event: ListEvent| Msg::DialogActivate(event.index)),
                )
                .key("choices")
                .automation_id("choices")
                .semantic_name(title.clone());
            content = content.child(choices);
        }
        let focus = if self.notes_focused() {
            "Details"
        } else {
            "List"
        };
        let hints = if count == 0 {
            "↑ ↓ Scroll   Esc Close"
        } else {
            hints
        };
        content = content.child(line(
            [
                run(format!(" ▸ {focus}   "), p.accent()),
                run(hints, p.dim()),
            ],
            p.base(),
        ));
        let frame = p.bar().fg(p.accent);
        Modal::new()
            .title(title.clone())
            .width(Length::Px(width))
            .height(Length::Px(height))
            .padding(0)
            .border(true)
            .frame_style(frame)
            .focus_style(frame)
            .title_style(p.accent())
            .backdrop_style(p.base().fg(p.muted))
            .dismiss_on_click_outside(false)
            .dismiss_on_escape(false)
            .child(content)
            .key("dialog")
            .automation_id("dialog")
            .semantic_name(title)
    }
}
