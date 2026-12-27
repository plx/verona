//! View-local navigation over immutable presentation rows (#144).

use crate::fixture::{Bundle, Label, Seq, Snapshot};
use std::rc::Rc;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum View {
    Settings,
    Resolved,
    Journal,
}

impl View {
    pub const ALL: [Self; 3] = [Self::Settings, Self::Resolved, Self::Journal];
    pub fn name(self) -> &'static str {
        match self {
            Self::Settings => "Settings",
            Self::Resolved => "Resolved",
            Self::Journal => "Journal",
        }
    }
}

/// Each index addresses the immutable bundle, never a filtered or sorted display position.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Row {
    Section(usize),
    Key(usize),
    Card(usize),
    Event(Seq),
}

impl Row {
    pub fn id(self, data: &Bundle) -> String {
        match self {
            Row::Section(i) => format!("section/{}", data.checkout.sections[i].id),
            Row::Key(i) => format!("key/{}", data.checkout.settings[i].id.text()),
            Row::Card(i) => format!(
                "card/{}",
                data.session.as_ref().expect("card session").cards[i]
                    .id
                    .text()
            ),
            Row::Event(n) => format!("event/{n}"),
        }
    }
}

fn contains(fields: &[&str], query: &str) -> bool {
    query.is_empty() || fields.iter().any(|s| s.to_lowercase().contains(query))
}

pub fn label(value: &Option<Label>, missing: &str) -> String {
    value
        .as_ref()
        .map_or_else(|| missing.to_owned(), Label::to_string)
}

fn rows(data: &Bundle, view: View, state: Option<&Snapshot>, query: &str) -> Vec<Row> {
    let q = query.to_lowercase();
    let mut out = vec![];
    let checkout = &data.checkout;
    match view {
        View::Settings => {
            for (i, section) in checkout.sections.iter().enumerate() {
                if q.is_empty() || (section.keys.is_empty() && contains(&[section.id.text()], &q)) {
                    out.push(Row::Section(i));
                }
                for &key in &section.keys {
                    let k = &checkout.settings[key];
                    if q.is_empty()
                        || contains(&[k.key.text(), section.id.text(), k.usage.text()], &q)
                        || [&k.merged, &k.applied, &k.source, &k.applied_source]
                            .into_iter()
                            .flatten()
                            .chain(&k.overridden)
                            .any(|s| contains(&[s.text()], &q))
                    {
                        out.push(Row::Key(key));
                    }
                }
            }
        }
        View::Resolved => {
            if let (Some(session), Some(state)) = (&data.session, state) {
                for &i in &state.active {
                    let c = &session.cards[i];
                    if contains(&[c.title.text(), c.role.text(), c.body.text()], &q)
                        || c.status.as_ref().is_some_and(|s| contains(&[s.text()], &q))
                    {
                        out.push(Row::Card(i));
                    }
                }
            }
        }
        View::Journal => {
            if let Some(session) = &data.session {
                for e in &session.journal {
                    if contains(&[e.kind.text(), e.summary.text(), e.at.text()], &q)
                        || [&e.detail, &e.client]
                            .into_iter()
                            .flatten()
                            .any(|s| contains(&[s.text()], &q))
                        || format!("#{}", e.seq).contains(&q)
                    {
                        out.push(Row::Event(e.seq));
                    }
                }
            }
        }
    }
    out
}

#[derive(Clone, Default, Debug, Eq, PartialEq)]
pub struct Place {
    pub item: Option<Row>,
    pub top: Option<Row>,
    pub anchor: Anchor,
    pub reference: usize,
}

/// A byte in an unwrapped source line. A resize only changes how we locate it.
#[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Anchor {
    pub line: usize,
    pub byte: usize,
}

#[derive(Clone, Default)]
pub struct Page {
    pub rows: Rc<[Row]>,
    pub cursor: usize,
    pub top: usize,
    pub detail: bool,
    pub anchor: Anchor,
    pub query: String,
    // The first search saves the unfiltered order (shared rows) as well as the cursor.
    restore: Option<Box<Page>>,
    pub reference: usize,
}

impl Page {
    pub fn selected(&self) -> Option<Row> {
        self.rows.get(self.cursor).copied()
    }
    pub fn place(&self) -> Place {
        Place {
            item: self.selected(),
            top: self.rows.get(self.top).copied(),
            anchor: self.anchor,
            reference: self.reference,
        }
    }
    pub fn position(&self, row: Row) -> Option<usize> {
        self.rows.iter().position(|&r| r == row)
    }
    pub fn start(&self, capacity: usize) -> usize {
        let first = self.cursor.saturating_add(1).saturating_sub(capacity);
        self.top
            .clamp(first, self.cursor)
            .min(self.rows.len().saturating_sub(capacity))
    }
    pub fn select(&mut self, index: usize, capacity: usize) {
        let index = index.min(self.rows.len().saturating_sub(1));
        if self.cursor != index {
            self.reset_detail();
        }
        self.cursor = index;
        self.top = self.start(capacity);
    }
    pub fn reset_detail(&mut self) {
        self.anchor = Anchor::default();
        self.reference = 0;
    }
    pub fn seek(&mut self, row: Row, capacity: usize) {
        if let Some(index) = self.position(row) {
            self.top = index.saturating_sub(capacity / 2);
            self.select(index, capacity);
        }
    }
    pub fn filter(&mut self, data: &Bundle, view: View, state: Option<&Snapshot>, query: String) {
        if self.query.is_empty() && !query.is_empty() {
            self.restore = Some(Box::new(std::mem::take(self)));
        } else if query.is_empty()
            && let Some(original) = self.restore.take()
        {
            *self = *original;
            self.detail = false;
            if view == View::Resolved
                && let Some(state) = state
            {
                self.reconstruct(data, state);
            }
            return;
        }
        self.rows = rows(data, view, state, &query).into();
        self.query = query;
        self.top = 0;
        self.cursor = 0;
        self.detail = false;
        self.reset_detail();
    }
    pub fn links(&self, data: &Bundle, state: Option<&Snapshot>) -> Vec<Row> {
        let Some(session) = data.session.as_ref() else {
            return vec![];
        };
        match self.selected() {
            Some(Row::Card(i)) => {
                let mut sources = session.cards[i].sources.clone();
                sources.sort_unstable_by(|a, b| b.cmp(a));
                sources.dedup();
                sources.into_iter().map(Row::Event).collect()
            }
            Some(Row::Event(n)) if session.event(n).version == 1 => state
                .into_iter()
                .flat_map(|state| state.active.iter().copied())
                .filter(|&i| session.cards[i].sources.contains(&n))
                .map(Row::Card)
                .collect(),
            _ => vec![],
        }
    }

    pub fn reconstruct(&mut self, data: &Bundle, state: &Snapshot) {
        let place = self.place();
        let next = rows(data, View::Resolved, Some(state), &self.query);
        // Follow the surviving identity, then the closest predecessor in the old ordering.
        let cursor = place
            .item
            .and_then(|r| next.iter().position(|key| *key == r))
            .unwrap_or_else(|| {
                let positions: std::collections::HashMap<_, _> =
                    next.iter().enumerate().map(|(n, &r)| (r, n)).collect();
                self.rows
                    .iter()
                    .take(self.cursor)
                    .rev()
                    .find_map(|r| positions.get(r).copied())
                    .unwrap_or(0)
            });
        self.rows = next.into();
        self.cursor = cursor;
        self.top = place
            .top
            .and_then(|r| self.position(r))
            .unwrap_or(0)
            .min(cursor);
        if self.selected() != place.item {
            self.reset_detail();
        }
        if self.rows.is_empty() {
            self.detail = false;
        }
    }
}

pub struct Browser {
    pub view: View,
    pub pages: [Page; 3],
}

impl Browser {
    pub fn new(data: &Bundle) -> Self {
        let mut browser = Self {
            view: View::Settings,
            pages: Default::default(),
        };
        for view in [View::Settings, View::Journal] {
            browser.pages[view as usize].filter(data, view, None, String::new());
        }
        browser
    }
    pub fn page(&self) -> &Page {
        &self.pages[self.view as usize]
    }
    pub fn page_mut(&mut self) -> &mut Page {
        &mut self.pages[self.view as usize]
    }
}
