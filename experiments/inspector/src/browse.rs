//! Stable identities, filtering and list and detail bookmarks (#144).

use crate::data::{Bundle, Snapshot};
use serde::Serialize;
use std::rc::Rc;

/// Indices into immutable, validated tables. Never an offset in a filtered list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Item {
    Section(usize),
    Key(usize),
    Card(usize),
    Event(usize),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub enum View {
    #[default]
    Settings,
    Resolved,
    Journal,
}

impl View {
    pub fn name(self) -> &'static str {
        match self {
            Self::Settings => "Settings",
            Self::Resolved => "Resolved",
            Self::Journal => "Journal",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Focus {
    #[default]
    List,
    Detail,
}

#[derive(Default, Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub struct Anchor {
    pub line: usize,
    pub byte: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Motion {
    Start,
    End,
    Up,
    Down,
    WheelUp,
    WheelDown,
    PageUp,
    PageDown,
}

impl Motion {
    pub fn apply(self, index: usize, count: usize, page: usize) -> usize {
        let last = count.saturating_sub(1);
        match self {
            Self::Start => 0,
            Self::End => last,
            Self::Up | Self::WheelUp => index.saturating_sub(1),
            Self::Down | Self::WheelDown => (index + 1).min(last),
            Self::PageUp => index.saturating_sub(page),
            Self::PageDown => (index + page).min(last),
        }
    }
}

#[derive(Default, Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cursor {
    pub index: usize,
    pub first: usize,
}

impl Cursor {
    pub fn reveal(&mut self, capacity: usize, total: usize) {
        let capacity = capacity.max(1);
        self.first = self
            .first
            .min(self.index)
            .min(total.saturating_sub(capacity))
            .max((self.index + 1).saturating_sub(capacity));
    }

    pub fn step(&mut self, motion: Motion, count: usize, capacity: usize) {
        let capacity = capacity.max(1);
        if matches!(motion, Motion::WheelUp | Motion::WheelDown) {
            // Wheel the viewport immediately, keeping the selected row at the
            // same height until the window reaches an end. Arrows only reveal.
            self.reveal(capacity, count);
            self.first = motion.apply(self.first, count.saturating_sub(capacity) + 1, capacity);
        }
        self.index = motion.apply(self.index, count, capacity);
        self.reveal(capacity, count);
    }
}

#[derive(Clone, Debug)]
struct Bookmark {
    selected: Option<Item>,
    first: usize,
    anchor: Anchor,
    link: usize,
}

#[derive(Clone, Default, Debug)]
pub struct Page {
    // Links retain the old window and filter without copying a full journal.
    pub rows: Rc<[Item]>,
    pub cursor: Cursor,
    pub query: String,
    restore: Option<Bookmark>,
    pub focus: Focus,
    pub anchor: Anchor,
    pub link: usize,
}

impl Page {
    pub fn selected(&self) -> Option<Item> {
        self.rows.get(self.cursor.index).copied()
    }

    pub fn select(&mut self, index: usize) {
        if self.cursor.index != index {
            self.reset_detail();
        }
        self.cursor.index = index.min(self.rows.len().saturating_sub(1));
    }

    pub fn reset_detail(&mut self) {
        self.anchor = Anchor::default();
        self.link = 0;
    }

    pub fn filter(&mut self, query: String, data: &Bundle, view: View, state: Option<&Snapshot>) {
        if !query.is_empty() && self.restore.is_none() {
            self.restore = Some(Bookmark {
                selected: self.selected(),
                first: self.cursor.first,
                anchor: self.anchor,
                link: self.link,
            });
        }
        self.query = query;
        self.rows = matches(data, view, &self.query, state);
        self.cursor = Cursor::default();
        self.focus = Focus::List;
        self.reset_detail();
        if self.query.is_empty()
            && let Some(saved) = self.restore.take()
        {
            self.cursor.index = self
                .rows
                .iter()
                .position(|&i| Some(i) == saved.selected)
                .unwrap_or(0);
            self.cursor.first = saved.first;
            if self.selected() == saved.selected {
                self.anchor = saved.anchor;
                self.link = saved.link;
            }
        }
    }

    pub fn locate(&mut self, item: Item, data: &Bundle, view: View, state: Option<&Snapshot>) {
        if !self.rows.contains(&item) {
            self.filter(String::new(), data, view, state);
        }
        if let Some(index) = self.rows.iter().position(|&i| i == item) {
            self.select(index);
            self.cursor.first = index.saturating_sub(3);
        }
    }

    /// Project the current selection and the saved unfiltered selection onto the new prefix.
    pub fn reconstruct(&mut self, data: &Bundle, previous: Option<&Snapshot>, state: &Snapshot) {
        let rows = matches(data, View::Resolved, &self.query, Some(state));
        let old = self.selected();
        let mut index = preceding(&self.rows, old, &rows);
        if previous.is_none() {
            index = rows.len().saturating_sub(1);
        }
        self.rows = rows;
        self.cursor.index = index;
        if self.selected() != old {
            self.reset_detail();
        }
        if self.rows.is_empty() {
            self.focus = Focus::List;
        }
        if let Some(saved) = &mut self.restore
            && let Some(prev) = previous
        {
            let before: Vec<_> = prev.active.iter().copied().map(Item::Card).collect();
            let now: Vec<_> = state.active.iter().copied().map(Item::Card).collect();
            let next = now.get(preceding(&before, saved.selected, &now)).copied();
            if saved.selected != next {
                saved.selected = next;
                saved.anchor = Anchor::default();
                saved.link = 0;
            }
        }
    }
}

fn preceding(before: &[Item], old: Option<Item>, now: &[Item]) -> usize {
    let Some(i) = before.iter().position(|&v| Some(v) == old) else {
        return 0;
    };
    before[..=i]
        .iter()
        .rev()
        .find_map(|v| now.iter().position(|n| n == v))
        .unwrap_or(0)
}

fn matches(data: &Bundle, view: View, query: &str, state: Option<&Snapshot>) -> Rc<[Item]> {
    let q = query.to_lowercase();
    let hit = |v: &str| q.is_empty() || v.to_lowercase().contains(&q);
    let mut rows = Vec::new();
    match view {
        View::Settings => {
            let c = &data.checkout;
            for (i, section) in c.sections.iter().enumerate() {
                if q.is_empty() || (section.keys.is_empty() && hit(&section.id)) {
                    rows.push(Item::Section(i));
                }
                for &k in &section.keys {
                    let s = &c.settings[k];
                    if hit(&s.key) || hit(s.merged_value()) || hit(s.applied_value()) {
                        rows.push(Item::Key(k));
                    }
                }
            }
        }
        View::Resolved => {
            if let (Some(s), Some(state)) = (&data.session, state) {
                for &i in &state.active {
                    let card = &s.cards[i];
                    if hit(&card.title) || hit(&card.body) || hit(&card.role) {
                        rows.push(Item::Card(i));
                    }
                }
            }
        }
        View::Journal => {
            if let Some(s) = &data.session {
                for e in &s.journal {
                    if hit(&e.kind)
                        || hit(&e.summary)
                        || hit(&e.at)
                        || e.client.as_deref().is_some_and(hit)
                        || e.detail.as_deref().is_some_and(hit)
                        || hit(&format!("#{}", e.seq))
                    {
                        rows.push(Item::Event(e.seq));
                    }
                }
            }
        }
    }
    rows.into()
}
