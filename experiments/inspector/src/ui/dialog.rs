//! Modal composition. Background controls are absent from this frame's action tree (#144).

use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::Line,
    widgets::{Block, BorderType, Clear},
};

use super::{
    SCROLL, SELECT,
    document::{self, Document},
    heading, inset, paint, row,
    rows::clip,
};
use crate::{
    app::{App, Comparison, Dialog, Modal, ScrollMap},
    browse::Focus,
    semantic::{Action, Node, Role, Target, Tree},
    theme::Palette,
};

pub fn render(f: &mut Frame, app: &mut App, tree: &mut Tree) {
    let Some(m) = &app.modal else {
        return;
    };
    let p = app.palette();
    let kind = m.kind;
    let view = f.area();
    let width = (view.width - 4).min(78);
    let height = (view.height - 2).min(match kind {
        Dialog::Recorded if m.comparing() => 9,
        Dialog::Recorded | Dialog::Diagnostics => 19,
        Dialog::Sections | Dialog::Help => 27,
    });
    let area = Rect::new(
        (view.width - width) / 2,
        (view.height - height) / 2,
        width,
        height,
    );
    let title = if kind == Dialog::Recorded {
        let status = if app.n < tree.head {
            "Historical"
        } else {
            "Head"
        };
        format!("{}   {}/{}  {status}", kind.title(), app.n, tree.head)
    } else {
        kind.title().to_owned()
    };
    let parent = tree.isolate(&format!("dialog/{kind:?}"), &title, area);
    f.render_widget(Clear, area);
    f.render_widget(
        Block::bordered()
            .border_type(BorderType::Rounded)
            .style(p.bar())
            .border_style(p.accent())
            .title(format!(" {title} ")),
        area,
    );
    let inner = inset(area, 2, 1);
    let bottom = row(inner, inner.height - 1);
    let close = Rect::new(bottom.right() - 10, bottom.y, 10, 1);
    f.render_widget(Line::styled("Esc Close", p.accent()).right_aligned(), close);
    tree.add(
        parent,
        Node::new("dismiss", Role::Button, "Close", close).bind(Target::Close, &[Action::Dismiss]),
    );
    let count = app.choices(m);
    let mut hints = Rect::new(bottom.x, bottom.y, bottom.width - close.width, 1);
    if kind == Dialog::Recorded {
        let button = Rect::new(hints.x, hints.y, 11, 1);
        let (label, style) = if m.comparing() {
            (" v Values  ", p.inverse())
        } else {
            (" v Changes ", p.accent())
        };
        f.render_widget(Line::styled(label, style), button);
        let mut node = Node::new(
            "compare",
            Role::Button,
            "Compare with preceding event",
            button,
        )
        .bind(Target::Compare, &[Action::Activate]);
        node.pressed = Some(m.comparing());
        tree.add(parent, node);
        hints.x += button.width + 1;
        hints.width -= button.width + 1;
    }
    let hint = match kind {
        Dialog::Help => "↑↓ Scroll    PgUp / PgDn",
        Dialog::Sections => "↑↓ Select    Enter Jump",
        Dialog::Diagnostics if count > 0 => "↑↓ Select    Enter Key    Tab Focus",
        Dialog::Recorded if count > 0 => "↑↓ Layer  o Journal  Tab Focus",
        Dialog::Recorded | Dialog::Diagnostics => "↑↓ Scroll",
    };
    f.render_widget(Line::styled(hint, p.muted()), hints);
    let body = Rect::new(inner.x, inner.y, inner.width, inner.height - 2);
    let list_h = match kind {
        Dialog::Sections => body.height,
        Dialog::Diagnostics | Dialog::Recorded if count > 0 => (body.height - 6).min(7),
        Dialog::Help | Dialog::Diagnostics | Dialog::Recorded => 0,
    };
    let (list, text) = if kind == Dialog::Recorded {
        (
            Rect::new(body.x, body.bottom() - list_h, body.width, list_h),
            Rect::new(body.x, body.y, body.width, body.height - list_h),
        )
    } else {
        (
            Rect::new(body.x, body.y, body.width, list_h),
            Rect::new(body.x, body.y + list_h, body.width, body.height - list_h),
        )
    };
    if list_h > 0 {
        choices(f, app, m, tree, parent, list, count);
    }
    let map = if !text.is_empty() {
        Some(narrative(f, app, m, tree, parent, text))
    } else {
        None
    };
    app.geometry.modal_capacity = list_h.saturating_sub(1) as usize;
    if let Some(map) = map {
        app.geometry.dialog_text = map;
    }
}

fn choices(
    f: &mut Frame,
    app: &App,
    m: &Modal,
    tree: &mut Tree,
    parent: usize,
    area: Rect,
    count: usize,
) {
    let p = app.palette();
    let title = match m.kind {
        Dialog::Sections => "Sections",
        Dialog::Diagnostics => "Diagnostics",
        Dialog::Recorded => "Applied layers",
        Dialog::Help => return,
    };
    let focused = m.focus == Focus::List;
    let mut list = Node::new("choices", Role::List, title, area).bind(Target::DialogList, SCROLL);
    list.total = Some(count);
    list.focused = count == 0;
    let list_id = tree.add(parent, list);
    let mut cursor = m.cursor;
    let capacity = (area.height - 1) as usize;
    cursor.reveal(capacity, count);
    if count == 0 {
        heading(f, area, p, true, "No sections supplied", "");
        return;
    }
    heading(
        f,
        area,
        p,
        focused,
        title,
        &format!("{} / {count}", cursor.index + 1),
    );
    for i in cursor.first..(cursor.first + capacity).min(count) {
        let rect = row(area, 1 + (i - cursor.first) as u16);
        let (id, label) = choice(app, m.kind, i);
        let selected = i == cursor.index;
        let marker = if selected && focused {
            "▌ "
        } else if selected {
            "│ "
        } else {
            "  "
        };
        if selected {
            paint(f, rect, p.base().bg(p.selection));
        }
        let line = format!("{marker}{}", clip(&label, (area.width - 2) as usize));
        f.render_widget(
            Line::styled(line, if selected { p.strong() } else { Style::new() }),
            rect,
        );
        let node = Node::new(id, Role::ListItem, label, rect)
            .bind(Target::Choice(i), SELECT)
            .item(i, count, selected, focused);
        tree.add(list_id, node);
    }
}

fn choice(app: &App, kind: Dialog, i: usize) -> (String, String) {
    let checkout = &app.data.checkout;
    match kind {
        Dialog::Sections => {
            let section = &checkout.sections[i];
            (
                format!("jump/{}", section.id),
                format!(
                    "{:<23}  {}  ·  {}",
                    &*section.id, section.owner, section.scope
                ),
            )
        }
        Dialog::Diagnostics => {
            let d = &checkout.diagnostics[i];
            (
                format!("diagnostic/{}", d.id),
                format!("{}   {}", d.id, checkout.settings[d.setting].key),
            )
        }
        Dialog::Recorded => {
            let r = app
                .state()
                .and_then(|s| s.recorded.as_ref())
                .expect("validated layer");
            let n = r.layers[i];
            let journal = &app
                .data
                .session
                .as_ref()
                .expect("layer belongs to session")
                .journal;
            let e = &journal[n - 1];
            (
                format!("layer/{n}"),
                format!("#{n:<4}  {}", e.detail.as_deref().unwrap_or(&e.summary)),
            )
        }
        Dialog::Help => unreachable!("help has no choices"),
    }
}

fn narrative(
    f: &mut Frame,
    app: &App,
    m: &Modal,
    tree: &mut Tree,
    parent: usize,
    area: Rect,
) -> ScrollMap {
    let p = app.palette();
    let mut d = Document::default();
    let c = &app.data.checkout;
    let comparison;
    let name = match m.kind {
        Dialog::Help => {
            help(&mut d, p);
            "Navigation"
        }
        Dialog::Diagnostics => {
            if let Some(diag) = c.diagnostics.get(m.cursor.index) {
                let key = &c.settings[diag.setting];
                d.text(&diag.message, p.warning());
                d.field("Key", &key.key, p.strong());
                d.field(
                    "Source",
                    key.source.as_deref().unwrap_or("absent"),
                    Style::new(),
                );
            } else {
                d.text("No diagnostics supplied.", p.muted());
            }
            "Reason"
        }
        Dialog::Recorded if m.comparing() => {
            comparison = if app.n > 1 {
                format!("Changes   #{} → #{}", app.n - 1, app.n)
            } else {
                format!("Changes   #{}", app.n)
            };
            match app.comparison() {
                Comparison::Reading => d.text("Reading history…", p.muted()),
                Comparison::NoPrevious => d.text("No previous event.", p.muted()),
                Comparison::Unavailable(n) => {
                    d.text(&format!("History unavailable at #{n}."), p.warning());
                }
                Comparison::Ready(before, after) => {
                    d = document::changes(before, after, p);
                }
            }
            &comparison
        }
        Dialog::Recorded => {
            match app.state() {
                None => d.text("Reading history…", p.muted()),
                Some(s) => {
                    if let Some(r) = &s.recorded {
                        let missing = "not recorded yet";
                        d.field("Role", r.role.as_deref().unwrap_or(missing), p.strong());
                        d.field("Mode", r.mode.as_deref().unwrap_or(missing), p.accent());
                        d.field(
                            "Override",
                            r.model_override.as_deref().unwrap_or(missing),
                            Style::new(),
                        );
                        if r.layers.is_empty() {
                            d.field("Layers", missing, p.muted());
                        }
                    } else {
                        d.text("! Recorded settings unavailable", p.warning());
                        if let Some(reason) = &s.error {
                            d.text(reason, Style::new());
                        }
                    }
                }
            }
            "Session values"
        }
        Dialog::Sections => unreachable!("section picker has one list"),
    };
    let inner = inset(area, 2, 0);
    let lines = d.reflow(inner.width as usize, p);
    let map = ScrollMap::new(
        lines.iter().map(|(a, _)| *a).collect(),
        m.anchor,
        (area.height - 1) as usize,
    );
    let focus = m.focus == Focus::Detail;
    let mut node = Node::new(format!("text/{:?}", m.kind), Role::Document, name, area)
        .bind(Target::DialogText, SCROLL);
    node.focused = focus;
    node.description = d.describe();
    tree.add(parent, node);
    heading(f, area, p, focus, name, &map.range());
    for (i, (_, line)) in lines
        .into_iter()
        .skip(map.first)
        .take(map.height)
        .enumerate()
    {
        f.render_widget(line, row(inner, i as u16 + 1));
    }
    map
}

fn help(d: &mut Document, p: Palette) {
    for (label, text) in [
        ("1  2  3", "Settings, Resolved, Journal"),
        ("↑ ↓", "Move selection or scroll focused text"),
        ("Home End", "Jump to the first or last item"),
        ("PgUp PgDn", "Move by a page"),
        ("Tab ⇧Tab", "Switch list and detail focus"),
        ("/", "Search this view. Enter selects the first match."),
        ("Esc", "Cancel, close, go back or clear the filter"),
        ("t", "Switch between dark and light themes"),
        ("q", "Quit from a main view"),
        ("", "CHECKOUT"),
        ("s", "Jump to a section, including empty ones"),
        ("d", "Browse diagnostics. Enter follows the key."),
        ("Enter", "Inspect a setting or section"),
        ("", "SESSION"),
        ("g", "Enter an event number, then press Enter"),
        ("[ ]  h", "Previous event, next event, head"),
        ("i", "Recorded settings. Choose a layer and press o."),
        (
            "v",
            "In Recorded settings, compare with the previous event.",
        ),
        ("Enter", "Inspect a card or apply a journal event"),
        ("Space", "Inspect a journal row without applying it"),
        ("← →  o", "Choose an origin and follow it from detail"),
        ("◆", "Pinned event. Browsing leaves it in place."),
        ("", "POINTER"),
        ("Click", "Select a row, focus a pane or change tabs"),
        ("Wheel", "Scroll the region under the pointer"),
    ] {
        if label.is_empty() {
            d.space();
            d.text(text, p.accent());
        } else {
            d.field(label, text, Style::new());
        }
    }
}
