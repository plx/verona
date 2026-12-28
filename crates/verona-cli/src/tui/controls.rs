//! Shared filter, list, detail and focus behavior for the inspector (#1635).
//!
//! A panel supplies safe display rows with stable identities. Do the
//! permission check, redaction and expensive reads before constructing rows.
//! Only these projected strings can participate in search.

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Margin, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, BorderType},
};
use verona_types::escape::Escaped;

use super::semantic::{Action, Id, Item, NAVIGATION, Node, Role, Tree};

/// A final safety net for labels, individual detail lines and semantic names.
pub(super) fn safe(text: &str) -> String {
    const LIMIT: usize = 1024;
    let mut shown = Escaped::line(&text[..text.floor_char_boundary(LIMIT)]).to_string();
    if shown.len() > LIMIT || text.len() > LIMIT {
        shown.truncate(shown.floor_char_boundary(LIMIT));
        shown.push('…');
    }
    shown
}

/// Keep the newest input visible without splitting a displayed grapheme.
/// Bound the work before escaping, even for a large paste.
pub(super) fn trailing_text(input: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let start = input.ceil_char_boundary(input.len().saturating_sub(1024));
    let text = Escaped::line(&input[start..]).to_string();
    let span = Span::raw(text.as_str());
    let mut cells = span.width();
    if start == 0 && cells <= width {
        return text;
    }
    let mut tail = text.as_str();
    for glyph in span.styled_graphemes(Style::new()) {
        if cells < width {
            break;
        }
        cells = cells.saturating_sub(Span::raw(glyph.symbol).width());
        tail = &tail[glyph.symbol.len()..];
    }
    format!("…{tail}")
}

#[derive(Clone, Copy)]
pub(super) struct Palette {
    pub body: Style,
    pub bar: Style,
    pub muted: Style,
    pub accent: Style,
    pub selection: Style,
}

impl Palette {
    pub(super) fn new(light: bool) -> Self {
        let (background, panel, text, muted, accent, selection) = if light {
            (
                0xfa_fb_fa, 0xe7_ed_f2, 0x19_28_37, 0x46_5a_6b, 0x00_64_57, 0xc7_e3_f5,
            )
        } else {
            (
                0x10_17_21, 0x1b_29_37, 0xea_f0_f7, 0xa5_b7_c9, 0x7a_e0_cf, 0x24_47_62,
            )
        };
        let body = Style::new()
            .fg(Color::from_u32(text))
            .bg(Color::from_u32(background));
        Self {
            body,
            bar: body.bg(Color::from_u32(panel)),
            muted: body.fg(Color::from_u32(muted)),
            accent: body.fg(Color::from_u32(accent)).bold(),
            selection: body.bg(Color::from_u32(selection)).bold(),
        }
    }
}

pub(super) struct Ui<'a, 'buf> {
    pub frame: &'a mut Frame<'buf>,
    pub tree: &'a mut Tree,
    pub palette: Palette,
}

impl Ui<'_, '_> {
    pub(super) fn text(&mut self, area: Rect, text: &str, style: Style) {
        self.frame
            .render_widget(Line::from(text).style(style), area);
    }

    pub(super) fn button(&mut self, parent: Id, id: Id, label: &str, area: Rect, focused: bool) {
        let style = if focused {
            self.palette.selection
        } else {
            self.palette.bar.bold()
        };
        self.text(area, label, style);
        self.tree.add(
            parent,
            Node::new(id, Role::Button, label, area).bind(&[Action::Activate], focused),
        );
    }

    fn pane(&mut self, area: Rect, title: &str, focused: bool) -> Rect {
        let (style, prefix) = if focused {
            (self.palette.accent, "▸ ")
        } else {
            (self.palette.muted, "")
        };
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .title(format!(" {prefix}{title} "))
            .style(style);
        let inner = block.inner(area);
        self.frame.render_widget(block, area);
        inner
    }
}

#[derive(Clone, Debug)]
pub(super) struct Row {
    pub id: Item,
    pub label: String,
    pub detail: Vec<String>,
}

impl Row {
    pub(super) fn new(
        id: Item,
        label: &str,
        detail: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Self {
        Self {
            id,
            label: safe(label),
            detail: detail
                .into_iter()
                .take(256)
                .map(|line| safe(line.as_ref()))
                .collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum Focus {
    #[default]
    List,
    Detail,
    Filter,
}

/// A bookmark in the source text. End follows the last page as it changes.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Anchor {
    #[default]
    Start,
    Text {
        line: usize,
        byte: usize,
    },
    End,
}

/// Map a bookmark to the current wrapping. Only navigation changes it.
#[derive(Clone, Debug, Default)]
pub(super) struct Viewport {
    rows: Vec<Anchor>,
    page: usize,
}

impl Viewport {
    /// Supply the source line and byte of each display row in order.
    pub(super) fn reflow(
        &mut self,
        anchor: Anchor,
        height: u16,
        starts: impl Iterator<Item = (usize, usize)>,
    ) -> usize {
        self.page = usize::from(height).max(1);
        self.rows.clear();
        self.rows
            .extend(starts.map(|(line, byte)| Anchor::Text { line, byte }));
        self.top(anchor)
    }

    fn top(&self, anchor: Anchor) -> usize {
        self.rows
            .partition_point(|&row| row <= anchor)
            .saturating_sub(1)
            .min(self.rows.len().saturating_sub(self.page))
    }

    pub(super) fn scroll(&self, anchor: &mut Anchor, action: Action) {
        let last = self.rows.len().saturating_sub(self.page);
        let top = self.top(*anchor);
        let next = moved(top, action, self.page, last + 1);
        if action == Action::Home {
            *anchor = Anchor::Start;
        } else if action == Action::End || (next != top && next == last) {
            *anchor = Anchor::End;
        } else if next != top {
            *anchor = self.rows[next];
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Cursor {
    index: usize,
    first: usize,
    detail: Anchor,
    focus: Focus,
    // A source link can outlive the filter that matched its row. Store
    // this on the cursor so Esc can restore it during a pending read.
    prefer_target: bool,
}

#[derive(Clone, Debug)]
pub(super) struct Browser {
    rows: Vec<Row>,
    visible: Vec<usize>,
    empty: String,
    cursor: Cursor,
    query: String,
    editing: Option<(String, Cursor)>,
    capacity: usize,
    viewport: Viewport,
}

impl Browser {
    pub(super) fn new(rows: Vec<Row>, empty: &str) -> Self {
        Self {
            visible: (0..rows.len()).collect(),
            rows,
            empty: safe(empty),
            cursor: Cursor::default(),
            query: String::new(),
            editing: None,
            capacity: 1,
            viewport: Viewport::default(),
        }
    }

    pub(super) fn selected(&self) -> Option<&Row> {
        self.visible.get(self.cursor.index).map(|&i| &self.rows[i])
    }

    /// Walk the old path before a fold removes entries. The live filter
    /// and its Esc target can have different surviving predecessors.
    pub(super) fn retain_predecessors(&mut self, survives: impl Fn(&Item) -> bool) {
        let retain = |cursor: &mut Cursor, visible: &[usize]| {
            let prior = visible
                .iter()
                .take(cursor.index + 1)
                .rposition(|&i| survives(&self.rows[i].id));
            if prior != Some(cursor.index) {
                cursor.index = prior.unwrap_or(0);
                cursor.detail = Anchor::default();
                if cursor.focus == Focus::Detail {
                    cursor.focus = Focus::List;
                }
            }
        };
        if let Some((query, mut cursor)) = self.editing.take() {
            let visible: Vec<_> = self.matching_rows(&query).collect();
            retain(&mut cursor, &visible);
            self.editing = Some((query, cursor));
        }
        retain(&mut self.cursor, &self.visible);
    }

    pub(super) fn detail(&mut self, item: &Item, lines: Vec<String>) {
        if let Some(row) = self.rows.iter_mut().find(|r| &r.id == item) {
            row.detail = lines
                .into_iter()
                .take(256)
                .map(|line| safe(&line))
                .collect();
            if self.selected().is_some_and(|r| &r.id == item) {
                self.cursor.detail = Anchor::default();
            }
        }
    }

    /// Keep both the current selection and the one Esc can restore by ID.
    /// A refresh may reorder or remove rows during a filter edit.
    pub(super) fn replace(&mut self, rows: Vec<Row>, empty: &str) {
        self.replace_at(rows, empty, None);
    }

    /// A page read can pass through an empty loading view. Use its target
    /// for the selection and for Esc when no row survived that view.
    pub(super) fn replace_at(&mut self, rows: Vec<Row>, empty: &str, target: Option<&Item>) {
        let selected = self.selected().map(|r| r.id.clone());
        let current = self.cursor.clone();
        let query = self.query.clone();
        let saved = self.filter_anchor().cloned();
        self.rows = rows;
        self.empty = safe(empty);
        if let Some((before, cursor)) = self.editing.take() {
            self.restore(&before, cursor, saved.as_ref().or(target));
            self.editing = Some((before, self.cursor.clone()));
        }
        self.restore(&query, current, selected.as_ref().or(target));
    }

    pub(super) fn filter_anchor(&self) -> Option<&Item> {
        let (query, cursor) = self.editing.as_ref()?;
        let index = self.matching_rows(query).nth(cursor.index)?;
        Some(&self.rows[index].id)
    }

    fn restore(&mut self, query: &str, mut cursor: Cursor, id: Option<&Item>) {
        self.visible.clear();
        query.clone_into(&mut self.query);
        self.filter();
        if let Some(index) = self
            .visible
            .iter()
            .position(|&i| Some(&self.rows[i].id) == id)
        {
            // A new page can start at a different event. Keep a scrolled
            // selection on its previous screen row whenever space permits.
            if cursor.first > 0 {
                cursor.first = index.saturating_sub(cursor.index.saturating_sub(cursor.first));
            }
            cursor.index = index;
        } else {
            cursor.index = 0;
            cursor.detail = Anchor::default();
        }
        self.cursor = cursor;
        self.reveal();
    }

    /// A link may lead to a row hidden by this browser's current filter.
    pub(super) fn row(&self, item: &Item) -> Option<&Row> {
        self.rows.iter().find(|row| &row.id == item)
    }

    pub(super) fn focus(&self) -> Focus {
        self.cursor.focus
    }

    pub(super) fn page_size(&self) -> u64 {
        // The viewport comes from a u16 terminal height.
        u64::try_from(self.capacity).unwrap_or(u64::from(u16::MAX))
    }

    pub(super) fn filtered(&self) -> bool {
        !self.query.is_empty()
    }

    pub(super) fn clear_filter(&mut self) {
        self.query.clear();
        self.filter();
    }

    /// On return from a source, keep the linked row if its label changed.
    pub(super) fn prefer_target(&mut self) {
        if let Some((_, cursor)) = &mut self.editing {
            cursor.prefer_target = true;
        } else {
            self.cursor.prefer_target = true;
        }
    }

    fn cancel_filter(&mut self) {
        if let Some((query, cursor)) = self.editing.take() {
            self.query = query;
            self.filter();
            self.cursor = cursor;
            self.reveal();
        }
    }

    /// Transfer the filter to or from a loading view. Reapply the text
    /// against this list so Esc restores a real row, never a placeholder.
    pub(super) fn inherit_filter(&mut self, other: &Self) {
        self.cancel_filter();
        if let Some((query, cursor)) = &other.editing {
            self.inherit_query(query, cursor);
            self.editing = Some((self.query.clone(), self.cursor.clone()));
        }
        self.inherit_query(&other.query, &other.cursor);
    }

    fn inherit_query(&mut self, query: &str, cursor: &Cursor) {
        // An empty loading view can itself be replaced by another one.
        // Apply the preference only once the target is available.
        let target = self.visible.get(self.cursor.index).copied();
        self.cursor.prefer_target = cursor.prefer_target && target.is_none();
        if cursor.prefer_target
            && let Some(target) = target
            && !self.matching_rows(query).any(|index| index == target)
        {
            self.query.clear();
        } else {
            query.clone_into(&mut self.query);
        }
        self.filter();
        self.cursor.focus = cursor.focus;
    }

    fn matching_rows(&self, query: &str) -> impl Iterator<Item = usize> {
        let needle = query.to_lowercase();
        self.rows
            .iter()
            .enumerate()
            .filter(move |(_, row)| needle.is_empty() || row.label.to_lowercase().contains(&needle))
            .map(|(i, _)| i)
    }

    fn filter(&mut self) {
        let before = self.visible.get(self.cursor.index).copied();
        self.visible = self.matching_rows(&self.query).collect();
        let new = before.map_or(0, |prior| {
            self.visible
                .partition_point(|&i| i <= prior)
                .saturating_sub(1)
        });
        if self.visible.get(new).copied() != before {
            self.cursor.detail = Anchor::default();
        }
        self.cursor.index = new;
        self.reveal();
    }

    /// Treat paste as a literal, bounded edit. No character is a command.
    pub(super) fn edit(&mut self, event: &Event) {
        const LIMIT: usize = 96;
        match event {
            Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                KeyCode::Esc => {
                    self.cancel_filter();
                    return;
                }
                KeyCode::Enter => {
                    self.editing = None;
                    self.cursor.focus = Focus::List;
                    return;
                }
                KeyCode::Backspace => {
                    self.query.pop();
                }
                KeyCode::Char(c)
                    if !k
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && self.query.chars().count() < LIMIT =>
                {
                    self.query.push(c);
                }
                _ => return,
            },
            Event::Paste(value) => {
                let space = LIMIT.saturating_sub(self.query.chars().count());
                self.query.extend(value.chars().take(space));
            }
            _ => return,
        }
        self.filter();
    }

    pub(super) fn act(&mut self, id: &Id, action: Action) {
        match id {
            Id::Filter => {
                if self.editing.is_none() {
                    self.editing = Some((self.query.clone(), self.cursor.clone()));
                    self.cursor.focus = Focus::Filter;
                    self.cursor.prefer_target = false;
                }
            }
            Id::Row(item) => {
                if let Some(index) = self.visible.iter().position(|&i| self.rows[i].id == *item) {
                    self.select(index);
                    if action == Action::Activate {
                        self.cursor.focus = Focus::Detail;
                    }
                }
            }
            Id::List => {
                let index = moved(self.cursor.index, action, self.capacity, self.visible.len());
                self.select(index);
            }
            Id::Detail => {
                self.editing = None;
                self.cursor.focus = Focus::Detail;
                self.viewport.scroll(&mut self.cursor.detail, action);
            }
            Id::Window
            | Id::Diagnostics
            | Id::CheckoutInfo
            | Id::CheckoutBack
            | Id::OpenSetting(_)
            | Id::Tab(_)
            | Id::Theme
            | Id::Help
            | Id::Quit
            | Id::Open
            | Id::Refresh
            | Id::Journal(_)
            | Id::Host(_)
            | Id::Live(_)
            | Id::Decision(..)
            | Id::Resolved(_)
            | Id::Invocation(_)
            | Id::Recorded(_)
            | Id::Back
            | Id::Dialog
            | Id::Close
            | Id::Draft(_)
            | Id::Status
            | Id::Project => {}
        }
    }

    fn select(&mut self, index: usize) {
        self.editing = None;
        self.cursor.focus = Focus::List;
        if self.cursor.index != index {
            self.cursor.index = index;
            self.cursor.detail = Anchor::default();
        }
        self.reveal();
    }

    /// Clamp both ends after resize, before publishing click targets. Selecting
    /// any row already in the window leaves that window exactly where it was.
    fn reveal(&mut self) {
        let capacity = self.capacity.max(1);
        self.cursor.first = self
            .cursor
            .first
            .min(self.cursor.index)
            .min(self.visible.len().saturating_sub(capacity))
            .max((self.cursor.index + 1).saturating_sub(capacity));
    }

    pub(super) fn draw(&mut self, ui: &mut Ui<'_, '_>, area: Rect, title: &str) {
        let [filter, content] =
            Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
        self.draw_filter(ui, filter);
        let [left, right] = Layout::horizontal([
            Constraint::Length((content.width / 5 * 2).clamp(24, 52)),
            Constraint::Fill(1),
        ])
        .areas(content);
        self.draw_list(ui, left, title);
        self.draw_detail(ui, right);
    }

    fn draw_filter(&self, ui: &mut Ui<'_, '_>, area: Rect) {
        const PROMPT: &str = " / Filter  ";
        let focused = self.focus() == Focus::Filter;
        let label = if focused || self.filtered() {
            let width = usize::from(area.width).saturating_sub(PROMPT.len() + usize::from(focused));
            let text = trailing_text(&self.query, width);
            let caret = if focused { "▏" } else { "" };
            format!("{PROMPT}{text}{caret}")
        } else {
            format!("{PROMPT}All")
        };
        ui.text(
            area,
            &label,
            if focused {
                ui.palette.selection
            } else {
                ui.palette.muted
            },
        );
        ui.tree.add(
            ui.tree.surface(),
            Node::new(Id::Filter, Role::TextInput, &label, area)
                .bind(&[Action::Focus, Action::Activate], focused),
        );
    }

    fn draw_list(&mut self, ui: &mut Ui<'_, '_>, area: Rect, title: &str) {
        let focused = self.focus() == Focus::List;
        let count = self.visible.len();
        let heading = format!("{title} · {count}");
        let inner = ui.pane(area, &heading, focused);
        self.capacity = usize::from(inner.height);
        self.reveal();
        ui.tree.add(
            ui.tree.surface(),
            Node::new(Id::List, Role::List, &heading, inner)
                .bind(NAVIGATION, focused && count == 0),
        );
        for (index, line) in (self.cursor.first..count).zip(inner.rows()) {
            let row = &self.rows[self.visible[index]];
            let selected = index == self.cursor.index;
            let style = if selected {
                ui.palette.selection
            } else {
                ui.palette.body
            };
            let marker = if selected { "› " } else { "  " };
            ui.text(line, &format!("{marker}{}", row.label), style);
            let mut node = Node::new(Id::Row(row.id.clone()), Role::Item, &row.label, line)
                .selected(selected)
                .bind(&[Action::Focus, Action::Activate], focused && selected);
            node.position = Some((index + 1, count));
            ui.tree.add(Id::List, node);
        }
        if count == 0 {
            let text = if self.filtered() {
                "No matches"
            } else {
                &self.empty
            };
            ui.text(inner, text, ui.palette.muted);
        }
    }

    fn draw_detail(&mut self, ui: &mut Ui<'_, '_>, area: Rect) {
        let focused = self.focus() == Focus::Detail;
        let inner = ui.pane(area, "Details", focused).inner(Margin::new(1, 0));
        let selected = self.visible.get(self.cursor.index).map(|&i| &self.rows[i]);
        let name = selected.map_or("No selection", |r| r.label.as_str());
        ui.tree.add(
            ui.tree.surface(),
            Node::new(Id::Detail, Role::Document, name, inner).bind(NAVIGATION, focused),
        );
        let Some(row) = selected else {
            self.viewport = Viewport::default();
            ui.text(inner, name, ui.palette.muted);
            return;
        };
        let mut lines = Vec::new();
        for (line, text) in std::iter::once(&row.label).chain(&row.detail).enumerate() {
            for (byte, part) in wrap(text, inner.width) {
                lines.push(((line, byte), part));
            }
        }
        let top = self.viewport.reflow(
            self.cursor.detail,
            inner.height,
            lines.iter().map(|&(start, _)| start),
        );
        for (((line, _), part), rect) in lines.into_iter().skip(top).zip(inner.rows()) {
            ui.text(
                rect,
                part,
                if line == 0 {
                    ui.palette.accent
                } else {
                    ui.palette.body
                },
            );
        }
    }
}

pub(super) fn moved(index: usize, action: Action, page: usize, len: usize) -> usize {
    let last = len.saturating_sub(1);
    match action {
        Action::Home => 0,
        Action::End => last,
        Action::Up => index.saturating_sub(1),
        Action::Down => (index + 1).min(last),
        Action::PageUp => index.saturating_sub(page),
        Action::PageDown => (index + page).min(last),
        Action::Focus | Action::Activate | Action::Toggle => index,
    }
}

/// Wrap words when possible, long words at grapheme boundaries. Keep
/// byte offsets in the source line so a resize preserves the bookmark.
pub(super) fn wrap(text: &str, width: u16) -> Vec<(usize, &str)> {
    let mut fragments = Vec::new();
    let mut start = 0;
    loop {
        let span = Span::raw(&text[start..]);
        let (mut end, mut used, mut split) = (start, 0, None);
        for glyph in span.styled_graphemes(Style::new()) {
            let cells = Span::raw(glyph.symbol).width();
            if used + cells > usize::from(width) && end > start {
                end = split.unwrap_or(end);
                break;
            }
            end += glyph.symbol.len();
            used += cells;
            if glyph.symbol == " " {
                split = Some(end);
            }
        }
        fragments.push((start, &text[start..end]));
        if end == text.len() {
            return fragments;
        }
        start = end;
    }
}
