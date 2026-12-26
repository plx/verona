//! Responsive Lipan composition for the Inspector (#144).

use crate::{
    browser::{Row, View, label},
    client::{Inspector, Msg, Prompt, State},
    document,
    theme::{Palette, clip, line, run},
};
use tui_lipan::{
    ListItemLine,
    automation::{SemanticLive, SemanticRole},
    prelude::*,
};

pub struct Geometry {
    pub width: u16,
    pub split: bool,
    pub left: u16,
    pub rows: u16,
    pub slot: u16,
}

impl Geometry {
    pub fn tiny(r: Rect) -> bool {
        r.w < 60 || r.h < 18
    }
    pub fn new(r: Rect, v: View) -> Self {
        let split = r.w >= 88;
        let left = if split {
            match v {
                View::Settings => r.w / 5 * 2 + 1,
                View::Resolved => r.w / 2,
                View::Journal => {
                    if r.w < 120 {
                        r.w / 2
                    } else {
                        r.w / 5 * 3
                    }
                }
            }
        } else {
            r.w
        };
        let rows = r.h.saturating_sub(6);
        let slot = match v {
            View::Resolved => {
                if rows >= 30 {
                    7
                } else if rows >= 18 {
                    5
                } else {
                    4
                }
            }
            View::Journal if r.w < 120 => 2,
            View::Journal | View::Settings => 1,
        };
        Self {
            width: r.w,
            split,
            left,
            rows,
            slot,
        }
    }
    fn list_height(&self, s: &State) -> u16 {
        if s.view() == View::Settings && !s.page().query.is_empty() && !s.page().rows.is_empty() {
            self.rows
                .min(s.page().rows.len().try_into().unwrap_or(u16::MAX))
        } else {
            self.rows
        }
    }
    pub fn section_visible(&self, app: &Inspector, s: &State) -> bool {
        use unicode_width::UnicodeWidthStr;
        if !self.split || self.rows - self.list_height(s) < 9 {
            return false;
        }
        let Some(Row::Key(key)) = s.page().selected() else {
            return false;
        };
        let cfg = &app.data.checkout;
        let group = &cfg.sections[cfg.settings[key].section];
        let available = usize::from(self.left) - 4;
        group.id.text().width() + 16 <= available
            && group.scope.text().width() + 9 <= available
            && group.owner.text().width() + 9 <= available
    }
    pub fn capacity(&self) -> usize {
        usize::from((self.rows / self.slot).max(1))
    }
}

fn nav(ctx: &Context<Inspector>, p: Palette, g: &Geometry) -> Element {
    let view = ctx.state.view();
    let wide = g.width >= 88;
    let brand = if wide {
        "  VERONA   /   INSPECTOR  "
    } else {
        " VERONA  "
    };
    let tabs = Tabs::new()
        .tabs(
            View::ALL
                .into_iter()
                .enumerate()
                .map(|(i, v)| Tab::new(format!("{} {}", i + 1, v.name())).id(v.name())),
        )
        .selected(view as usize)
        .divider(' ')
        .style(p.bar().fg(p.muted))
        .active_style(Style::new().fg(p.background).bg(p.accent).bold())
        .tab_hover_style(p.selected())
        .on_select(
            ctx.link()
                .callback(|e: TabsEvent| Msg::Open(View::ALL[e.index])),
        )
        .height(Length::Px(1))
        .key("nav")
        .automation_id("nav")
        .semantic_name("Views");
    HStack::new()
        .height(Length::Px(1))
        .style(p.bar())
        .child(
            Text::new(brand)
                .style(p.accent())
                .width(Length::Px(brand.len() as u16)),
        )
        .child(tabs)
        .child(
            Text::new(if wide { " Read only  " } else { " ? Help " })
                .style(p.dim())
                .width(Length::Px(if wide { 12 } else { 8 })),
        )
        .into()
}

fn context(app: &Inspector, s: &State, p: Palette, g: &Geometry) -> Element {
    let cfg = &app.data.checkout;
    let (first, mut second) = if s.view() == View::Settings {
        (
            vec![
                run("  Checkout", p.base().bold()),
                run("   /   Profile  ", p.dim()),
                run(label(&cfg.profile, "none"), p.accent()),
                if cfg.trusted {
                    run("    Trusted", p.accent())
                } else {
                    run("    ! Untrusted", p.warn())
                },
            ],
            vec![
                run(
                    format!(
                        "  {} sections    {} keys    ",
                        cfg.sections.len(),
                        cfg.settings.len()
                    ),
                    p.dim(),
                ),
                run(
                    format!("d  Diagnostics ({})", cfg.diagnostics.len()),
                    if cfg.diagnostics.is_empty() {
                        p.dim()
                    } else {
                        p.warn()
                    },
                ),
            ],
        )
    } else if let (Some(session), Some(at)) = (&app.data.session, s.at()) {
        let moment = app.moment(s);
        let historical = at != session.head;
        let mut first = vec![
            run(format!("  {at}/{}", session.head), p.accent()),
            if historical {
                run("  Historical", p.warn())
            } else {
                run("  Head", p.base().bold())
            },
            run(format!("    {}", session.id.text()), p.dim()),
        ];
        if s.view() == View::Journal {
            if let Some(Row::Event(seq)) = s.page().selected() {
                first.push(run(format!("    Highlight #{seq}"), p.base().bold()));
            }
        } else if !historical && g.split {
            first.push(run(format!("  /  {}", session.title), p.base()));
        }
        let second = match moment {
            Some(m) if m.error.is_none() => vec![
                run(
                    format!("  {}   ", label(&m.revision, "No revision")),
                    p.accent(),
                ),
                run(
                    if m.scope.is_empty() {
                        "No open scopes".to_owned()
                    } else {
                        m.scope
                            .iter()
                            .map(|l| l.text())
                            .collect::<Vec<_>>()
                            .join("  /  ")
                    },
                    p.base(),
                ),
                run(format!("    {} active", m.active.len()), p.dim()),
            ],
            Some(m) => vec![run(
                format!("  ! {}", label(&m.error, "Unavailable")),
                Style::new().fg(p.error).bold(),
            )],
            None => vec![run("  Reading history…", p.dim())],
        };
        (first, second)
    } else {
        (
            vec![run("  No session in this bundle", p.warn())],
            vec![run("  Press 1 to inspect the checkout.", p.dim())],
        )
    };
    if g.split
        && s.view() != View::Settings
        && let Some(mode) = app
            .moment(s)
            .and_then(|m| m.recorded.as_ref())
            .and_then(|r| r.mode.as_ref())
    {
        second.push(run("    Mode  ", p.dim()));
        second.push(run(mode, p.accent()));
    }
    VStack::new()
        .height(Length::Px(2))
        .child(
            line(first, p.base())
                .key("position")
                .automation_id("position")
                .semantic_live(SemanticLive::Polite),
        )
        .child(line(second, p.base()).key("scope").automation_id("scope"))
        .into()
}

pub fn screen(app: &Inspector, ctx: &Context<Inspector>) -> Element {
    let rect = ctx.viewport();
    let s = &ctx.state;
    let p = app.palette(s);
    if Geometry::tiny(rect) {
        return ScrollView::new()
            .focusable(true)
            .scroll_keys(ScrollKeymap::NONE)
            .style(p.base())
            .child(Text::new(" Resize to 60 × 18 or larger\n q  Quit").style(p.warn()))
            .key("resize")
            .automation_id("resize")
            .semantic_name("Resize to 60 by 18 or larger");
    }
    let g = Geometry::new(rect, s.view());
    let mut body = HStack::new().height(Length::Px(g.rows + 1));
    if g.split || !s.page().detail {
        body = body.child(list_panel(app, ctx, p, &g).max_width(Length::Px(g.left)))
    }
    if g.split {
        body = body.child(Spacer::new().width(Length::Px(1)))
    }
    if g.split || s.page().detail {
        body = body.child(
            detail_panel(app, ctx, p, &g).min_width(Length::Px(if g.split {
                g.width - g.left - 1
            } else {
                g.width
            })),
        )
    }
    let main = VStack::new()
        .style(p.base())
        .height(Length::Flex(1))
        .width(Length::Flex(1))
        .child(nav(ctx, p, &g))
        .child(context(app, s, p, &g))
        .child(body)
        .child(footer(ctx, p, &g))
        .key("inspector")
        .automation_id("inspector")
        .semantic_name("Verona Inspector");
    let mut root = ZStack::new().child(main);
    if let Some(dialog) = &s.dialog {
        root = root.child(dialog.render(app, ctx, p))
    }
    root.into()
}

fn caption(title: &str, note: &str, focus: bool, p: Palette) -> Element {
    let marker = if focus { " ▸ " } else { "   " };
    let ink = if focus {
        p.accent()
    } else {
        Style::new().fg(p.text).bold()
    };
    let note_width = unicode_width::UnicodeWidthStr::width(note) + 2;
    HStack::new()
        .height(Length::Px(1))
        .width(Length::Flex(1))
        .style(if focus { p.bar() } else { p.bar().fg(p.muted) })
        .child(line([run(format!("{marker}{title}"), ink)], p.bar()))
        .child(
            Text::new(note.to_owned())
                .width(Length::Px(note_width as u16))
                .height(Length::Px(1))
                .style(p.dim()),
        )
        .key("heading")
        .semantic_role(SemanticRole::Heading)
}

pub fn collection(p: Palette, height: u16) -> List {
    List::new()
        .selection_symbol(Some(" › "))
        .unselected_symbol(Some("   "))
        .selection_symbol_style(p.accent())
        .selection_style(p.selected())
        .unfocused_selection_style(p.selected())
        .selection_full_width(true)
        .item_horizontal_padding(0)
        .style(p.base())
        .item_hover_style(p.bar())
        .scroll_wheel(false)
        .scroll_keys(ScrollKeymap::NONE)
        .activate_on_click(false)
        .empty_text_style(p.dim())
        .scrollbar(false)
        .show_scroll_indicators(false)
        .width(Length::Flex(1))
        .height(Length::Px(height))
}

fn list_panel(app: &Inspector, ctx: &Context<Inspector>, p: Palette, g: &Geometry) -> Element {
    let s = &ctx.state;
    let page = s.page();
    let title = match s.view() {
        View::Settings => "Settings",
        View::Resolved => "Resolved",
        View::Journal => "Journal",
    };
    let count = if page.query.is_empty() {
        format!(
            "{} / {}",
            usize::from(!page.rows.is_empty()) + page.cursor,
            page.rows.len()
        )
    } else {
        format!(
            "{} {}",
            page.rows.len(),
            if page.rows.len() == 1 {
                "match"
            } else {
                "matches"
            }
        )
    };
    let first = page.start(g.capacity());
    let shown = page.rows.iter().skip(first).take(g.capacity()).copied();
    let items = shown.map(|row| item(app, s, p, g, row).id(row.id(&app.data)));
    let empty = empty(app, s);
    let rows = page.rows.clone();
    let height = g.list_height(s);
    let list = collection(p, height)
        .items(items)
        .selected(page.selected().map(|_| page.cursor - first))
        .on_item_click(
            ctx.link()
                .callback(move |e: ListEvent| Msg::Select(rows[first + e.index])),
        )
        .on_activate(ctx.link().callback({
            let rows = page.rows.clone();
            move |e: ListEvent| Msg::Activate(rows[first + e.index])
        }))
        .empty_text(empty)
        .key("list")
        .automation_id("list")
        .semantic_name(title);
    let list = if page.rows.len() > g.capacity() {
        // Only mount the visible rows. Lipan projects list semantics from the offset
        // through the end of the supplied slice, even for items below the viewport.
        let slot = usize::from(g.slot);
        let before = first.min(100);
        let after = (page.rows.len() - first - g.capacity()).min(100);
        ScrollView::new()
            .border(false)
            .style(p.base())
            .scrollbar(false)
            .virtualize(false)
            .height(Length::Px(g.rows))
            .width(Length::Px(g.left))
            .scroll_keys(ScrollKeymap::NONE)
            .offset(before * slot)
            .scroll_to_key("list")
            .scroll_wheel_multiplier(if slot > 1 { g.slot } else { 3 })
            .on_scroll_to(
                ctx.link()
                    .callback(move |offset: usize| Msg::Window(first - before + offset / slot)),
            )
            .child(Spacer::new().height(Length::Px((before * slot) as u16)))
            .child(list)
            .child(Spacer::new().height(Length::Px((after * slot) as u16)))
            .key(title)
            .automation_id("window")
    } else {
        list
    };
    let mut panel = VStack::new()
        .width(Length::Px(g.left))
        .height(Length::Px(g.rows + 1))
        .child(caption(title, &count, s.focus(ctx.viewport()) == "list", p))
        .child(list);
    if (g.section_visible(app, s) || !g.split && g.rows - height >= 9)
        && let Some(Row::Key(index)) = page.selected()
    {
        panel = panel.child(section_context(app, index, p, g.left, g.rows - height));
    }
    panel.into()
}

fn section_context(app: &Inspector, index: usize, p: Palette, width: u16, height: u16) -> Element {
    let cfg = &app.data.checkout;
    let k = &cfg.settings[index];
    let group = &cfg.sections[k.section];
    let mut info = VStack::new()
        .height(Length::Px(height))
        .padding((1, 2))
        .child(line([run("SECTION", p.dim())], p.base()))
        .child(line(
            [
                run(&group.id, p.accent()),
                run(format!("   ·   {} keys", group.keys.len()), p.dim()),
            ],
            p.base(),
        ))
        .child(line(
            [run("Owner    ", p.dim()), run(&group.owner, p.base())],
            p.base(),
        ))
        .child(line(
            [run("Scope    ", p.dim()), run(&group.scope, p.base())],
            p.base(),
        ));
    if let Some(d) = cfg.diagnostics.iter().find(|d| d.key == index) {
        let heading = format!("! {}  ·  Diagnostic", d.id.text());
        info = info
            .child(Spacer::new().height(Length::Px(1)))
            .child(line([run(heading, p.warn())], p.base()))
            .child(
                Text::new(d.message.to_string())
                    .overflow(Overflow::Wrap)
                    .width(Length::Px(width - 4))
                    .style(p.base()),
            );
    }
    info.key("section-info")
        .automation_id("section-info")
        .semantic_name("Selected section")
}

fn empty(app: &Inspector, s: &State) -> String {
    if s.view() != View::Settings && app.data.session.is_none() {
        return "No session".to_owned();
    }
    if s.view() == View::Resolved {
        match app.moment(s) {
            None => return "Loading…".to_owned(),
            Some(m) if m.error.is_some() => return "State unavailable".to_owned(),
            Some(m) if m.active.is_empty() => return "No entries yet at this event.".to_owned(),
            _ => {}
        }
    }
    "No matches · Esc clears search".to_owned()
}

fn item(app: &Inspector, s: &State, p: Palette, g: &Geometry, row: Row) -> ListItem {
    let cfg = &app.data.checkout;
    let width = usize::from(g.left.saturating_sub(5));
    match row {
        Row::Section(i) => {
            let section = &cfg.sections[i];
            ListItem::from_spans([run(&section.id, p.accent())])
                .description(if section.keys.is_empty() {
                    "empty".to_owned()
                } else {
                    section.keys.len().to_string()
                })
                .description_style(p.dim())
        }
        Row::Key(i) => {
            let k = &cfg.settings[i];
            let key = if s.page().query.is_empty() {
                k.key
                    .text()
                    .strip_prefix(cfg.sections[k.section].id.text())
                    .and_then(|s| s.strip_prefix('.'))
                    .unwrap_or(k.key.text())
            } else {
                k.key.text()
            };
            let mark = if k.usage.text() == "active" {
                "  "
            } else {
                "! "
            };
            ListItem::from_spans([run(mark, p.warn()), run(clip(key, width - 3), Style::new())])
                .description(format!(
                    " {} ",
                    clip(&label(&k.applied, k.usage.text()), 12)
                ))
                .description_style(p.dim())
        }
        Row::Card(i) => {
            let card = &app.data.session.as_ref().expect("session").cards[i];
            card_item(card, p, width, g.slot)
        }
        Row::Event(n) => {
            let session = app.data.session.as_ref().expect("session");
            event_item(
                session.event(n),
                s.at() == Some(n),
                p,
                g.slot,
                session.head.get().to_string().len(),
            )
        }
    }
}

pub fn card_item(card: &crate::fixture::Card, p: Palette, width: usize, height: u16) -> ListItem {
    let sources = card
        .sources
        .iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join("  ");
    let mut heading = vec![run(card.role.text().to_uppercase(), p.accent())];
    if let Some(status) = &card.status {
        heading.push(run(format!("   {status}"), p.dim()))
    }
    let mut item = ListItem::from_spans(heading)
        .description(format!("{sources}  "))
        .description_style(p.dim())
        .line(ListItemLine::from_spans([run(
            clip(card.title.text(), width),
            Style::new().bold(),
        )]));
    let count = usize::from(height - 3);
    let lines = card
        .body
        .text()
        .split('\n')
        .flat_map(|text| document::fold(text, width))
        .take(count + 1)
        .collect::<Vec<_>>();
    for row in 0..count {
        let mut part = lines.get(row).map_or("", |(_, text)| *text).to_owned();
        if row + 1 == count && lines.len() > count {
            part = clip(&format!("{part}…"), width);
        }
        item = item.line(ListItemLine::from_spans([run(part, p.dim())]));
    }
    item.line(ListItemLine::new(""))
}

pub fn event_item(
    e: &crate::fixture::Envelope,
    applied: bool,
    p: Palette,
    height: u16,
    digits: usize,
) -> ListItem {
    let digits = digits.max(2);
    let marker = if applied { "◆" } else { " " };
    let number = run(
        format!("{marker} {:>digits$}  ", e.seq.get()),
        if applied { p.accent() } else { p.dim() },
    );
    let kind = if e.version != 1 {
        p.warn()
    } else if e.client.is_some() {
        p.accent()
    } else {
        p.dim()
    };
    if height > 1 {
        let indent = " ".repeat(digits + 4);
        let class = if e.version != 1 {
            "unsupported"
        } else if e.client.is_some() {
            "client"
        } else {
            "internal"
        };
        ListItem::from_spans([number, run(&e.summary, Style::new().bold())])
            .description(format!(" {}  ", e.at))
            .description_style(p.dim())
            .line(
                ListItemLine::from_spans([run(format!("{indent}{}", e.kind), kind)])
                    .description(format!(" {class}  "))
                    .description_style(p.dim()),
            )
    } else {
        ListItem::from_spans([
            number,
            run(format!("{}   ", e.at), p.dim()),
            run(format!("{:<30}", clip(e.kind.text(), 28)), kind),
            run(&e.summary, Style::new()),
        ])
    }
}

fn detail_panel(app: &Inspector, ctx: &Context<Inspector>, p: Palette, g: &Geometry) -> Element {
    let s = &ctx.state;
    let (title, doc) = document::detail(app, s, p, &empty(app, s), g);
    let width = if g.split {
        g.width - g.left - 1
    } else {
        g.width
    };
    let heading = if g.split {
        title.to_owned()
    } else {
        format!("{}   /   {title}", s.view().name())
    };
    let note = if s.page().detail {
        "Esc Back"
    } else if s.page().selected().is_some() {
        "Tab Focus"
    } else {
        ""
    };
    let inset = u16::from(g.split && g.rows >= 18);
    let panel = doc.scroll(
        (width, g.rows - inset),
        s.page().anchor,
        p,
        ctx.link(),
        false,
    );
    let mut stack = VStack::new()
        .width(Length::Px(width))
        .height(Length::Px(g.rows + 1))
        .style(p.bar())
        .child(caption(
            &heading,
            note,
            s.focus(ctx.viewport()) == "detail",
            p,
        ));
    if inset != 0 {
        stack = stack.child(Spacer::new().height(Length::Px(inset)));
    }
    stack.child(panel).into()
}

fn footer(ctx: &Context<Inspector>, p: Palette, g: &Geometry) -> Element {
    let s = &ctx.state;
    let mut footer = VStack::new().height(Length::Px(2));
    if let Some(edit) = &s.edit {
        let title = if edit.prompt == Prompt::Jump {
            "Go to event"
        } else {
            "Filter"
        };
        let input = Input::bound(&edit.input)
            .prefix(format!("  {title}   "))
            .prefix_style(p.accent())
            .focus_prefix_style(p.accent())
            .focus_style(p.bar())
            .focus_content_style(p.bar())
            .style(p.bar())
            .height(Length::Px(1))
            .border(false)
            .caret_blinking(false)
            .on_change(ctx.link().callback(Msg::Edit))
            .on_submit(ctx.link().callback(Msg::Submit))
            .key("input")
            .automation_id("input")
            .semantic_name(title);
        footer = footer.child(input).child(line(
            [run(
                edit.error
                    .as_deref()
                    .unwrap_or("  Enter  Accept     Esc  Cancel"),
                if edit.error.is_some() {
                    p.warn()
                } else {
                    p.dim()
                },
            )],
            p.base(),
        ));
    } else {
        let hints = if s.page().detail {
            match s.view() {
                View::Settings => "↑↓ Scroll   Esc Back   d Diagnostics   / Search",
                View::Resolved => "↑↓ Scroll   ← → Source   o Origin   i Recorded   Esc Back",
                View::Journal => "↑↓ Scroll   Enter Apply   o Entry   i Recorded   Esc Back",
            }
        } else {
            match s.view() {
                View::Settings => "Enter Inspect   / Search   s Sections   d Diagnostics",
                View::Resolved => "Enter Inspect   / Search   g Go   [ ] Step   i Recorded",
                View::Journal => "Enter Apply   Space Inspect   / Search   g Go   i Recorded",
            }
        };
        let mut spans = vec![];
        for pair in hints.split("   ") {
            if let Some((key, action)) = pair.split_once(' ') {
                spans.push(run(format!("  {key} "), p.accent()));
                spans.push(run(action, Style::new().fg(p.text)));
            }
        }
        let mut status = vec![];
        if s.linked() {
            status.push(run("  Esc Return  ", p.accent()));
        }
        if !s.page().query.is_empty() {
            status.push(run("  Filter   ", p.dim()));
            status.push(run(&s.page().query, p.accent()));
            if !s.page().detail && !s.linked() {
                status.push(run("    Esc Clear", p.dim()))
            }
        } else {
            if s.view() == View::Journal {
                status.push(run("  ◆ Applied   [ ] Step   h Head", p.dim()))
            }
            if s.view() == View::Resolved {
                status.push(run("  h Head   Tab Focus", p.dim()))
            }
            if s.view() == View::Settings {
                status.push(run("  ↑↓ Move   Tab Focus", p.dim()))
            }
        }
        let tail = if g.split || (s.page().query.is_empty() && !s.linked()) {
            "t Theme   ? Help   q Quit  "
        } else {
            ""
        };
        let strip = HStack::new()
            .height(Length::Px(1))
            .style(p.bar())
            .child(line(spans, p.bar()));
        footer = footer.child(strip).child(
            HStack::new()
                .height(Length::Px(1))
                .child(line(status, p.base()))
                .child(
                    Text::new(tail)
                        .style(p.dim())
                        .width(Length::Px(tail.len() as u16)),
                ),
        );
    }
    footer.into()
}
