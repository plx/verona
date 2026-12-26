//! Responsive shell and actual component layout (#144).

mod dialog;
pub mod document;
pub mod rows;

use ratatui::{
    Frame,
    layout::{
        Constraint::{Fill, Length, Percentage},
        Layout, Rect,
    },
    style::Style,
    text::{Line, Span},
    widgets::Block,
};
use unicode_width::UnicodeWidthStr;

use crate::{
    app::{App, EditKind, Geometry, ScrollMap},
    browse::{Focus, Item, View},
    semantic::{Action, Node, Role, Sink, Target, Tree},
    theme::Palette,
};
use rows::{Row, RowStyle, clip};

fn inset(area: Rect, x: u16, y: u16) -> Rect {
    Rect::new(
        area.x + x,
        area.y + y,
        area.width.saturating_sub(2 * x),
        area.height.saturating_sub(2 * y),
    )
}

fn paint(f: &mut Frame, area: Rect, style: Style) {
    f.render_widget(Block::new().style(style), area);
}

fn row(a: Rect, y: u16) -> Rect {
    Rect::new(a.x, a.y + y, a.width, u16::from(y < a.height))
}

const SCROLL: &[Action] = &[Action::Focus, Action::ScrollUp, Action::ScrollDown];
const SELECT: &[Action] = &[
    Action::Focus,
    Action::Activate,
    Action::ScrollUp,
    Action::ScrollDown,
];

pub fn draw(f: &mut Frame, app: &mut App, sink: &mut impl Sink) {
    app.generation += 1;
    let head = app.data.session.as_ref().map_or(0, |s| s.head);
    let mut tree = Tree::new(app.nav.view, app.n, head, f.area(), app.generation);
    tree.frame = f.count();
    tree.selection = app
        .page()
        .selected()
        .map(|item| rows::identity(&app.data, item));
    tree.announcement = app.announcement.take();
    layout(f, app, &mut tree);
    sink.publish(&tree);
    app.tree = tree;
}

fn layout(f: &mut Frame, app: &mut App, tree: &mut Tree) {
    let p = app.palette();
    let area = f.area();
    app.geometry = Geometry::default();
    paint(f, area, p.base());
    if area.width < 60 || area.height < 18 {
        app.geometry.tiny = true;
        let y = area.height.saturating_sub(2) / 2;
        f.render_widget(
            Line::styled("Verona · Resize to 60 × 18", p.accent()).centered(),
            row(area, y),
        );
        let hint = if app.modal.is_some() || app.edit.is_some() {
            "Esc Back · q Quit"
        } else {
            "q  Quit"
        };
        f.render_widget(Line::styled(hint, p.muted()).centered(), row(area, y + 1));
        let mut node = Node::new("resize", Role::Status, "Resize to 60 × 18", area);
        node.focused = true;
        tree.add(0, node);
        return;
    }
    let tall = area.height >= 24;
    let [nav, meta, body, footer] = Layout::vertical([
        Length(1),
        Length(if tall { 3 } else { 2 }),
        Fill(1),
        Length(if tall { 2 } else { 1 }),
    ])
    .areas(area);
    tabs(f, app, nav, p, tree);
    context(f, app, meta, p, tree);
    let split = area.width >= 86;
    let body = inset(body, if split { 2 } else { 1 }, 0);
    let (list, detail) = if split {
        let left = if app.nav.view == View::Journal && area.width >= 130 {
            Percentage(55)
        } else {
            Percentage(43)
        };
        let [list, _, detail] = Layout::horizontal([left, Length(2), Fill(1)]).areas(body);
        (Some(list), Some(detail))
    } else if app.page().focus == Focus::Detail {
        (None, Some(body))
    } else {
        (Some(body), None)
    };
    if let Some(area) = list {
        browser(f, app, area, p, tree);
    }
    if let Some(area) = detail {
        inspect(f, app, area, p, tree);
    }
    if app.modal.is_some() {
        dialog::render(f, app, tree);
    } else {
        hints(f, app, footer, p, tree);
    }
}

fn tabs(f: &mut Frame, app: &App, area: Rect, p: Palette, tree: &mut Tree) {
    paint(f, area, p.bar());
    let mut x = 1;
    f.render_widget(
        Line::styled(" VERONA ", p.accent()),
        Rect::new(x, area.y, 8, 1),
    );
    x += if area.width >= 86 { 13 } else { 9 };
    for (i, view) in [View::Settings, View::Resolved, View::Journal]
        .iter()
        .enumerate()
    {
        let label = format!(" {} {} ", i + 1, view.name());
        let w = label.len() as u16;
        let style = if app.nav.view == *view {
            p.inverse()
        } else {
            p.muted()
        };
        let rect = Rect::new(x, area.y, w, 1);
        f.render_widget(Line::styled(label, style), rect);
        let mut tab = Node::new(format!("tab/{view:?}"), Role::Tab, view.name(), rect)
            .bind(Target::Tab(*view), &[Action::Activate]);
        tab.selected = Some(*view == app.nav.view);
        tree.add(0, tab);
        x += w + 1;
    }
    if area.width >= 86 {
        f.render_widget(
            Line::styled("READ ONLY  ", p.muted()).right_aligned(),
            Rect::new(x, area.y, area.width - x, 1),
        );
    } else if app.nav.view != View::Settings
        && let Some(session) = &app.data.session
    {
        let room = Rect::new(x, area.y, area.width - x - 1, 1);
        let id = clip(&session.id, room.width.into());
        tree.add(
            0,
            Node::new("session", Role::Status, session.id.to_string(), room),
        );
        f.render_widget(Line::styled(id, p.muted()).right_aligned(), room);
    }
}

fn context(f: &mut Frame, app: &App, area: Rect, p: Palette, tree: &mut Tree) {
    let c = &app.data.checkout;
    let mut parts = Vec::new();
    if app.nav.view == View::Settings {
        parts.push(Span::styled("Checkout", p.strong()));
        parts.push(Span::styled("   Profile  ", p.muted()));
        parts.push(Span::styled(
            c.profile.as_deref().unwrap_or("none"),
            p.accent(),
        ));
        parts.push(if c.trusted {
            Span::styled("   Trusted", p.accent())
        } else {
            Span::styled("   ! Untrusted", p.warning())
        });
        if area.width >= 86 {
            parts.push(Span::styled(
                format!(
                    "   {} sections   {} diagnostics",
                    c.sections.len(),
                    c.diagnostics.len()
                ),
                p.muted(),
            ));
        }
    } else if let Some(s) = &app.data.session {
        let past = app.n < s.head;
        parts.push(Span::styled(format!("{}/{}", app.n, s.head), p.accent()));
        parts.push(if past {
            Span::styled("  Historical", p.warning())
        } else {
            Span::styled("  Head", p.strong())
        });
        if app.nav.view == View::Resolved {
            if let Some(snap) = app.state() {
                if snap.error.is_some() {
                    parts.push(Span::styled("   ! Unavailable", p.warning()));
                } else {
                    let scope = snap
                        .scope
                        .iter()
                        .map(|s| &**s)
                        .collect::<Vec<_>>()
                        .join(" / ");
                    let rev = snap.revision.as_deref().unwrap_or("—");
                    parts.push(Span::styled(format!("   {rev}   "), p.accent()));
                    parts.push(Span::raw(if scope.is_empty() {
                        "No open scopes".into()
                    } else {
                        scope
                    }));
                }
            }
        } else if let Some(Item::Event(n)) = app.page().selected() {
            parts.push(Span::styled(
                format!("   Browsing #{n}   ◆ Pinned #{}", app.n),
                p.muted(),
            ));
        }
        if area.width >= 86 {
            let info = if past {
                format!("   Session {}", s.id)
            } else {
                format!("   {} · {}", s.id, s.title)
            };
            parts.push(Span::styled(info, p.muted()));
        }
    } else {
        parts.push(Span::styled("No session in this bundle", p.muted()));
    }
    let rect = row(inset(area, 2, 0), u16::from(area.height > 2));
    let line = Line::from(parts);
    tree.add(
        0,
        Node::new("context", Role::Status, line.to_string(), rect),
    );
    f.render_widget(line, rect);
}

fn heading(f: &mut Frame, area: Rect, p: Palette, focus: bool, label: &str, right: &str) {
    let marker = if focus { "▸ " } else { "  " };
    let style = if focus { p.accent() } else { p.muted() };
    let width = area.width as usize;
    let a = clip(label, width.saturating_sub(right.width() + 4));
    let gap = " ".repeat(width.saturating_sub(a.width() + right.width() + 3));
    f.render_widget(
        Line::from(vec![
            Span::styled(marker, style),
            Span::styled(a, style),
            Span::raw(gap),
            Span::styled(right, p.muted()),
        ]),
        row(area, 0),
    );
}

fn browser(f: &mut Frame, app: &mut App, area: Rect, p: Palette, tree: &mut Tree) {
    let view = app.nav.view;
    let h = match view {
        View::Settings => 1,
        View::Resolved => {
            if area.height >= 30 {
                6
            } else if area.height >= 20 {
                5
            } else {
                3
            }
        }
        View::Journal => {
            if area.width >= 68 {
                1
            } else {
                2
            }
        }
    };
    let space =
        u16::from(view == View::Resolved && (area.height >= 16 || app.page().rows.len() <= 3));
    let height = area.height - 1;
    let cap = ((height + space) / (h + space)) as usize;
    app.geometry.capacity = cap;
    let page = app.page();
    let mut window = page.cursor;
    window.reveal(cap, page.rows.len());
    let end = (window.first + cap).min(page.rows.len());
    let title = if !page.query.is_empty() {
        format!("/ {}", page.query)
    } else {
        match view {
            View::Settings => "Sections & keys",
            View::Resolved => "Active entries",
            View::Journal => "All events",
        }
        .into()
    };
    let count = format!(
        "{} / {}",
        if page.rows.is_empty() {
            0
        } else {
            page.cursor.index + 1
        },
        page.rows.len()
    );
    let visible = end - window.first;
    let note = if let Some(Item::Key(k)) = page.selected()
        && cap.saturating_sub(visible) >= 6
    {
        app.data
            .checkout
            .diagnostics
            .iter()
            .find(|d| d.setting == k)
    } else {
        None
    };
    let panel = if view == View::Settings && !page.query.is_empty() && visible > 0 {
        let padding = if note.is_some() { 7 } else { 2 };
        Rect::new(
            area.x,
            area.y,
            area.width,
            area.height.min(visible as u16 + padding),
        )
    } else {
        area
    };
    paint(f, panel, p.bar());
    let focus = page.focus == Focus::List && app.edit.is_none() && app.modal.is_none();
    let mut list =
        Node::new(format!("list/{view:?}"), Role::List, &title, panel).bind(Target::List, SCROLL);
    list.focused = focus && page.rows.is_empty();
    list.total = Some(page.rows.len());
    let parent = tree.add(0, list);
    heading(f, area, p, focus, &title, &count);
    if page.rows.is_empty() {
        let mut d = document::Document::default();
        if !page.query.is_empty() {
            d.text("No matches. Esc clears the filter.", p.strong());
        }
        if view != View::Settings && app.data.session.is_none() {
            d.text("No session supplied.", p.muted());
        } else if view == View::Resolved && app.state().is_none() {
            d.text("Reading history…", p.muted());
        } else if view == View::Resolved
            && let Some(error) = app.state().and_then(|s| s.error.as_deref())
        {
            d.text(error, p.warning());
        } else if page.query.is_empty() {
            d.text(
                if view == View::Resolved {
                    "No entries yet at this event."
                } else {
                    "No rows."
                },
                p.muted(),
            );
        }
        tree.nodes[parent].description = d.describe();
        let a = inset(area, 2, 0);
        for (i, (_, line)) in d
            .reflow(a.width as usize, p)
            .into_iter()
            .take(height.saturating_sub(1) as usize)
            .enumerate()
        {
            f.render_widget(line, row(a, 2 + i as u16));
        }
    }
    for i in window.first..end {
        let y = 1 + ((i - window.first) as u16) * (h + space);
        let rect = Rect::new(area.x, area.y + y, area.width, h);
        let style = RowStyle {
            palette: p,
            selected: i == page.cursor.index,
            focused: focus,
        };
        let widget = Row {
            data: &app.data,
            item: page.rows[i],
            style,
            n: app.n,
            filtered: !page.query.is_empty(),
        };
        let mut node = widget
            .node(rect)
            .item(i, page.rows.len(), style.selected, focus);
        node.expanded = Some(style.selected && page.focus == Focus::Detail);
        tree.add(parent, node);
        f.render_widget(widget, rect);
    }
    if let Some(diag) = note {
        let mut note = document::Document::default();
        note.text(&format!("!  DIAGNOSTIC  {}", diag.id), p.warning());
        note.text(&diag.message, Style::new());
        let a = Rect::new(
            panel.x + 2,
            panel.y + 3 + visible as u16,
            panel.width - 4,
            4,
        );
        let mut node = Node::new(format!("note/{}", diag.id), Role::Status, "Diagnostic", a);
        node.description = note.describe();
        tree.add(0, node);
        for (i, (_, line)) in note
            .reflow(a.width as usize, p)
            .into_iter()
            .take(4)
            .enumerate()
        {
            f.render_widget(line, row(a, i as u16));
        }
    }
}

fn inspect(f: &mut Frame, app: &mut App, area: Rect, p: Palette, tree: &mut Tree) {
    let page = app.page();
    let Some(item) = page.selected() else {
        return;
    };
    let title = match item {
        Item::Section(_) => "Section",
        Item::Key(_) => "Key detail",
        Item::Card(_) => "Entry detail",
        Item::Event(_) => "Event detail",
    };
    let mut d = document::detail(&app.data, item, app.state(), p);
    let origins = app.origins();
    if let Some(target) = origins.get(page.link) {
        let link = match target {
            Item::Event(n) => format!("Journal #{n}"),
            Item::Card(i) => app
                .data
                .session
                .as_ref()
                .map(|s| s.cards[*i].title.to_string())
                .unwrap_or_default(),
            Item::Key(_) | Item::Section(_) => unreachable!("origins are cards or events"),
        };
        let hint = if page.focus == Focus::Detail {
            "o  Open"
        } else {
            "Origin"
        };
        d.field(hint, &link, p.accent());
    }
    if matches!(item, Item::Card(_))
        && let (Some(s), Some(state)) = (&app.data.session, app.state())
    {
        d.space();
        d.text(&format!("CONTEXT AT #{}", app.n), p.muted());
        d.field("Session", &s.id, Style::new());
        d.field(
            "Revision",
            state.revision.as_deref().unwrap_or("not recorded yet"),
            Style::new(),
        );
        if !state.scope.is_empty() {
            let path = state
                .scope
                .iter()
                .map(|s| &**s)
                .collect::<Vec<_>>()
                .join(" / ");
            d.field("Scopes", &path, Style::new());
        }
        if let Some(r) = &state.recorded {
            d.field(
                "Mode",
                r.mode.as_deref().unwrap_or("not recorded yet"),
                p.strong(),
            );
            d.field(
                "Role",
                r.role.as_deref().unwrap_or("not recorded yet"),
                Style::new(),
            );
        }
    }
    let inner = inset(area, 2, 0);
    let lines = d.reflow(inner.width as usize, p);
    let h = usize::from(area.height - 2);
    let map = ScrollMap::new(lines.iter().map(|(a, _)| *a).collect(), page.anchor, h);
    let focused = page.focus == Focus::Detail && app.edit.is_none() && app.modal.is_none();
    let mut status = map.range();
    if focused
        && origins.len() > 1
        && let Some(origin) = origins.get(page.link)
    {
        let source = match origin {
            Item::Event(n) => format!("#{n}"),
            Item::Card(_) => format!("{} / {}", page.link + 1, origins.len()),
            Item::Key(_) | Item::Section(_) => unreachable!("only session origins have links"),
        };
        status = format!("← {source} →   {status}");
    }
    heading(f, area, p, focused, title, &status);
    let actions = if origins.is_empty() { SCROLL } else { SELECT };
    let mut node = Node::new(
        format!("detail/{}", rows::identity(&app.data, item)),
        Role::Document,
        title,
        area,
    )
    .bind(Target::Detail, actions);
    node.description = d.describe();
    node.focused = focused;
    node.expanded = Some(page.focus == Focus::Detail);
    tree.add(0, node);
    for (i, (_, line)) in lines.into_iter().skip(map.first).take(h).enumerate() {
        f.render_widget(line, row(inner, i as u16 + 2));
    }
    app.geometry.text = map;
}

fn hints(f: &mut Frame, app: &App, area: Rect, p: Palette, tree: &mut Tree) {
    let line = row(area, area.height - 1);
    paint(f, line, p.bar());
    if let Some(edit) = &app.edit {
        let label = match edit.kind {
            EditKind::Search => "Filter",
            EditKind::Go => "Event",
        };
        let error = if edit.invalid {
            format!(
                "! Enter 1–{}",
                app.data.session.as_ref().map_or(0, |s| s.head)
            )
        } else {
            "Esc cancel".into()
        };
        let input = rows::input_tail(
            &edit.text,
            (line.width as usize).saturating_sub(label.len() + error.width() + 9),
        );
        let parent = tree.isolate("input", label, line);
        let mut node = Node::new("edit", Role::TextInput, label, line);
        node.focused = true;
        node.description = if edit.invalid {
            format!("{}  {error}", edit.text)
        } else {
            edit.text.clone()
        };
        tree.add(parent, node);
        let x = 4 + (label.width() + input.width()) as u16;
        f.render_widget(
            Line::from(vec![
                Span::styled(format!("  {label}  "), p.accent()),
                Span::raw(input),
            ]),
            line,
        );
        f.set_cursor_position((x, line.y));
        let style = if edit.invalid {
            p.strong().fg(p.error)
        } else {
            p.muted()
        };
        f.render_widget(
            Line::styled(format!("{error}  "), style).right_aligned(),
            Rect::new(x + 1, line.y, line.width - x - 1, 1),
        );
        return;
    }
    let roomy = area.width >= 86;
    let mut keys = Vec::new();
    if app.page().focus == Focus::Detail {
        keys.extend([("Esc", "Back"), ("↑↓", "Scroll")]);
        let origins = app.origins();
        if origins.len() > 1 {
            keys.push(("←→", "Source"));
        }
        if !origins.is_empty() {
            keys.push(("o", "Open"));
        }
        if roomy || origins.is_empty() {
            keys.push(("Tab", "Focus"));
        }
    } else {
        if app.has_return() {
            keys.push(("Esc", "Back"));
        } else if !app.page().query.is_empty() {
            keys.push(("Esc", "Clear"));
        } else {
            keys.push(("/", "Find"));
        }
        match app.nav.view {
            View::Settings => {
                keys.extend([("Enter", "Inspect"), ("d", "Issues"), ("s", "Sections")])
            }
            View::Resolved => keys.extend([
                ("g", "Go"),
                ("[]", "Step"),
                ("i", "Settings"),
                ("Enter", "Inspect"),
            ]),
            View::Journal => keys.extend([
                ("g", "Go"),
                ("[]", "Step"),
                ("Space", "Inspect"),
                ("Enter", "Apply"),
            ]),
        }
        if roomy && app.nav.view == View::Journal {
            keys.push(("i", "Settings"));
        }
    }
    keys.push(("?", "Help"));
    if roomy {
        keys.extend([("t", "Theme"), ("q", "Quit")]);
    }
    let required: usize = keys.iter().map(|(k, v)| k.width() + 1 + v.width()).sum();
    let gap = ((area.width as usize).saturating_sub(required + 2) / (keys.len() - 1)).min(4);
    let mut text = vec![Span::raw(if roomy { "  " } else { " " })];
    for (key, label) in keys {
        text.push(Span::styled(key, p.accent()));
        text.push(Span::raw(format!(" {label}{}", " ".repeat(gap))));
    }
    f.render_widget(Line::from(text), line);
}
