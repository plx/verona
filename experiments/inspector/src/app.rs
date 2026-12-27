//! One event path for the terminal and headless clients. Effects cross the host boundary (#144).

mod input;

use crossterm::event::KeyCode;
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    browse::{Anchor, Cursor, Focus, Item, Motion, Page, View},
    data::{Bundle, Recorded, Session, Snapshot, escape},
    semantic::Tree,
    theme::{Palette, Themes},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Request {
    pub n: usize,
    pub serial: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Reply {
    request: Request,
    snapshot: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    Open(View),
    Apply(usize),
    Read(Request),
}

pub trait Host {
    fn effect(&mut self, effect: Effect, session: Option<&Session>) -> Option<Reply>;
}

pub struct Local;

impl Host for Local {
    fn effect(&mut self, effect: Effect, session: Option<&Session>) -> Option<Reply> {
        match effect {
            Effect::Read(request) => Some(Reply {
                request,
                snapshot: session?.resolve(request.n),
            }),
            Effect::Open(_) | Effect::Apply(_) => None,
        }
    }
}

#[derive(Debug, Default)]
pub struct Navigation {
    pub view: View,
    pub pages: [Page; 3],
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum EditKind {
    Search,
    Go,
}

#[derive(Debug)]
pub struct Edit {
    pub kind: EditKind,
    pub text: String,
    pub invalid: bool,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Dialog {
    Help,
    Sections,
    Diagnostics,
    Recorded,
}

pub enum Comparison<'a> {
    Reading,
    NoPrevious,
    Unavailable(usize),
    Ready(&'a Recorded, &'a Recorded),
}

impl Dialog {
    pub fn title(self) -> &'static str {
        match self {
            Self::Help => "Keyboard shortcuts",
            Self::Sections => "Jump to section",
            Self::Diagnostics => "Checkout diagnostics",
            Self::Recorded => "Recorded settings",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Modal {
    pub kind: Dialog,
    pub cursor: Cursor,
    pub focus: Focus,
    pub anchor: Anchor,
    // While comparing, keep the layer selection and bookmark the values pane.
    values: Option<(Focus, Anchor)>,
}

impl Modal {
    pub fn comparing(&self) -> bool {
        self.values.is_some()
    }
}

struct Return {
    from: View,
    prior_target: Page,
    modal: Option<Modal>,
    sync_journal: bool,
    landing: Focus,
}

#[derive(Default)]
pub struct Geometry {
    pub tiny: bool,
    pub capacity: usize,
    pub modal_capacity: usize,
    pub text: ScrollMap,
    pub dialog_text: ScrollMap,
}

#[derive(Default)]
pub struct ScrollMap {
    pub offsets: Vec<Anchor>,
    pub first: usize,
    pub height: usize,
}

impl ScrollMap {
    pub fn new(offsets: Vec<Anchor>, anchor: Anchor, height: usize) -> Self {
        let first = offsets
            .partition_point(|&a| a <= anchor)
            .saturating_sub(1)
            .min(offsets.len().saturating_sub(height));
        Self {
            offsets,
            first,
            height,
        }
    }

    pub fn step(&self, motion: Motion) -> Anchor {
        let count = self.offsets.len().saturating_sub(self.height) + 1;
        let i = motion.apply(self.first, count, self.height.saturating_sub(1).max(1));
        self.offsets.get(i).copied().unwrap_or_default()
    }

    pub fn range(&self) -> String {
        if self.offsets.len() <= self.height {
            return String::new();
        }
        format!(
            "{}–{} / {}",
            self.first + 1,
            self.first + self.height,
            self.offsets.len()
        )
    }
}

pub struct App {
    pub data: Bundle,
    pub themes: Themes,
    pub light: bool,
    pub nav: Navigation,
    pub n: usize,
    pub edit: Option<Edit>,
    pub geometry: Geometry,
    pub tree: Tree,
    pub modal: Option<Modal>,
    pub announcement: Option<String>,
    pub generation: u64,
    back: Vec<Return>,
    pending_page: Option<Page>,
    resolved: Option<usize>,
    request: Option<Request>,
    serial: u64,
    sync_journal: bool,
}

impl App {
    pub fn new(data: Bundle, themes: Themes, light: bool) -> Self {
        let mut app = Self {
            data,
            themes,
            light,
            nav: Navigation::default(),
            n: 0,
            edit: None,
            geometry: Geometry::default(),
            tree: Tree::default(),
            generation: 0,
            announcement: None,
            modal: None,
            back: Vec::new(),
            pending_page: None,
            resolved: None,
            request: None,
            serial: 0,
            sync_journal: true,
        };
        for view in [View::Settings, View::Journal] {
            app.nav.pages[view as usize].filter(String::new(), &app.data, view, None);
        }
        if let Some(s) = &app.data.session {
            app.apply(s.head, &mut Local);
            app.announcement = None;
        }
        app
    }

    pub fn page(&self) -> &Page {
        &self.nav.pages[self.nav.view as usize]
    }

    pub fn page_mut(&mut self) -> &mut Page {
        &mut self.nav.pages[self.nav.view as usize]
    }

    pub fn palette(&self) -> Palette {
        if self.light {
            self.themes.light
        } else {
            self.themes.dark
        }
    }

    pub fn state(&self) -> Option<&Snapshot> {
        if self.request.is_some() {
            return None;
        }
        Some(self.data.session.as_ref()?.snapshot(self.resolved?))
    }

    /// Compare only a settled prefix. Sparse snapshots can span both events.
    pub fn comparison(&self) -> Comparison<'_> {
        let (Some(session), Some(current)) = (&self.data.session, self.state()) else {
            return Comparison::Reading;
        };
        let Some(after) = &current.recorded else {
            return Comparison::Unavailable(self.n);
        };
        if self.n <= 1 {
            return Comparison::NoPrevious;
        }
        let previous = session.snapshot(session.resolve(self.n - 1));
        match &previous.recorded {
            Some(before) => Comparison::Ready(before, after),
            None => Comparison::Unavailable(self.n - 1),
        }
    }

    fn open(&mut self, view: View, host: &mut impl Host) {
        self.nav.view = view;
        if view == View::Journal && self.sync_journal && self.n != 0 {
            self.nav.pages[view as usize].locate(Item::Event(self.n), &self.data, view, None);
            self.page_mut().focus = Focus::List;
            self.sync_journal = false;
        }
        host.effect(Effect::Open(view), self.data.session.as_ref());
    }

    fn apply(&mut self, n: usize, host: &mut impl Host) {
        let Some(session) = &self.data.session else {
            return;
        };
        if !(1..=session.head).contains(&n) {
            return;
        }
        if self.n != n {
            // Even when the browsed envelope stays the same, its set of
            // links to active cards belongs to the new prefix.
            self.nav.pages[View::Journal as usize].link = 0;
        }
        self.n = n;
        self.back.clear();
        if self.pending_page.is_none() {
            let visible = &mut self.nav.pages[View::Resolved as usize];
            let previous = std::mem::take(visible);
            visible.query.clone_from(&previous.query);
            self.pending_page = Some(previous);
        }
        self.sync_journal = true;
        self.serial += 1;
        let request = Request {
            n,
            serial: self.serial,
        };
        self.request = Some(request);
        host.effect(Effect::Apply(n), Some(session));
        if let Some(reply) = host.effect(Effect::Read(request), Some(session)) {
            self.deliver(reply);
        }
    }

    pub fn deliver(&mut self, reply: Reply) {
        if self.request != Some(reply.request) || self.n != reply.request.n {
            return;
        }
        let Some(session) = &self.data.session else {
            return;
        };
        let state = session.snapshot(reply.snapshot);
        let old = self.resolved.map(|i| session.snapshot(i));
        let mut page = self.pending_page.take().unwrap_or_default();
        page.reconstruct(&self.data, old, state);
        let visible = &mut self.nav.pages[View::Resolved as usize];
        if visible.query != page.query {
            page.filter(
                std::mem::take(&mut visible.query),
                &self.data,
                View::Resolved,
                Some(state),
            );
        }
        *visible = page;
        self.generation += 1;
        let mode = state.recorded.as_ref().and_then(|r| r.mode.as_deref());
        let status = if state.error.is_some() {
            "unavailable"
        } else {
            mode.unwrap_or("not recorded yet")
        };
        self.announcement = Some(format!(
            "Event {} of {}. Permission mode {status}.",
            self.n, session.head
        ));
        self.resolved = Some(reply.snapshot);
        self.request = None;
        // Opening while loading had no layers to focus. Use the same default
        // as opening after delivery, only if the dialog is still open.
        if let Some(m) = &self.modal
            && m.kind == Dialog::Recorded
        {
            let comparing = m.comparing();
            self.show(Dialog::Recorded);
            if comparing {
                self.toggle_comparison();
            }
        }
    }

    fn filter(&mut self, query: String) {
        let view = self.nav.view;
        if query.is_empty() && self.page().query.is_empty() {
            return;
        }
        // The previous snapshot is retained solely to project the old selection
        // when the current reply arrives. It cannot serve a search at a new N.
        let state = self
            .data
            .session
            .as_ref()
            .filter(|_| self.request.is_none())
            .and_then(|s| self.resolved.map(|i| s.snapshot(i)));
        self.nav.pages[view as usize].filter(query, &self.data, view, state);
    }

    fn submit(&mut self, mut edit: Edit, host: &mut impl Host) {
        match edit.kind {
            EditKind::Search => self.filter(edit.text),
            EditKind::Go => {
                if let Some(s) = &self.data.session
                    && edit.text.bytes().all(|c| c.is_ascii_digit())
                    && let Ok(n) = edit.text.parse::<usize>()
                    && (1..=s.head).contains(&n)
                {
                    self.apply(n, host);
                    self.open(View::Resolved, host);
                    self.page_mut().focus = Focus::List;
                } else {
                    // Invalid syntax and overflows share one inline range hint.
                    edit.invalid = true;
                    self.edit = Some(edit);
                }
            }
        }
    }

    fn edit_key(&mut self, mut edit: Edit, code: KeyCode, host: &mut impl Host) {
        edit.invalid = false;
        match code {
            KeyCode::Esc => return,
            KeyCode::Enter => return self.submit(edit, host),
            KeyCode::Backspace => {
                if let Some((i, _)) = edit.text.grapheme_indices(true).next_back() {
                    edit.text.truncate(i);
                }
            }
            KeyCode::Char(c) if !c.is_control() => edit.text.push_str(&escape(&c.to_string())),
            _ => {}
        }
        self.edit = Some(edit);
    }

    fn activate(&mut self, host: &mut impl Host) {
        match self.page().selected() {
            Some(Item::Event(n)) => {
                self.apply(n, host);
                self.open(View::Resolved, host);
                self.page_mut().focus = Focus::List;
            }
            Some(Item::Section(_) | Item::Key(_) | Item::Card(_)) => {
                self.page_mut().focus = Focus::Detail
            }
            None => {}
        }
    }

    pub fn choices(&self, modal: &Modal) -> usize {
        match modal.kind {
            Dialog::Help => 0,
            Dialog::Diagnostics => self.data.checkout.diagnostics.len(),
            Dialog::Sections => self.data.checkout.sections.len(),
            Dialog::Recorded if modal.comparing() => 0,
            Dialog::Recorded => self
                .state()
                .and_then(|s| s.recorded.as_ref())
                .map_or(0, |r| r.layers.len()),
        }
    }

    fn toggle_comparison(&mut self) {
        let Some(m) = self.modal.as_mut().filter(|m| m.kind == Dialog::Recorded) else {
            return;
        };
        if let Some((focus, anchor)) = m.values.take() {
            m.focus = focus;
            m.anchor = anchor;
        } else {
            m.values = Some((m.focus, m.anchor));
            m.focus = Focus::Detail;
            m.anchor = Anchor::default();
        }
    }

    fn show(&mut self, kind: Dialog) {
        let mut modal = Modal {
            kind,
            values: None,
            cursor: Cursor::default(),
            anchor: Anchor::default(),
            focus: Focus::Detail,
        };
        let count = self.choices(&modal);
        if count > 0 {
            modal.focus = Focus::List;
            if kind == Dialog::Recorded {
                modal.cursor.index = count - 1;
            }
        }
        self.modal = Some(modal);
    }

    fn visit(&mut self, view: View, host: &mut impl Host) {
        self.back.clear();
        self.open(view, host);
    }

    /// Links temporarily reveal a hidden target. Only explicit Back restores
    /// the source location. Applying a new time abandons the old bookmark.
    fn follow(&mut self, target: Item, host: &mut impl Host) {
        let (view, landing) = match target {
            Item::Section(_) => (View::Settings, Focus::List),
            Item::Key(_) => (View::Settings, Focus::Detail),
            Item::Card(_) => (View::Resolved, Focus::Detail),
            Item::Event(_) => (View::Journal, Focus::List),
        };
        let modal = self.modal.take().filter(|m| m.kind == Dialog::Recorded);
        // Only the destination is displaced by this link. An unrelated
        // pending page can still receive its reply while we are away.
        self.back.push(Return {
            from: self.nav.view,
            prior_target: self.nav.pages[view as usize].clone(),
            modal,
            sync_journal: self.sync_journal,
            landing,
        });
        if view == View::Journal {
            self.sync_journal = false;
        }
        self.open(view, host);
        let state = self
            .data
            .session
            .as_ref()
            .and_then(|s| self.resolved.map(|i| s.snapshot(i)));
        let page = &mut self.nav.pages[view as usize];
        page.locate(target, &self.data, view, state);
        page.focus = landing;
        page.reset_detail();
    }

    fn escape(&mut self, host: &mut impl Host) {
        if let Some(back) = self.back.last()
            && (self.page().focus == back.landing || self.page().focus == Focus::List)
            && let Some(back) = self.back.pop()
        {
            *self.page_mut() = back.prior_target;
            self.nav.view = back.from;
            self.modal = back.modal;
            self.sync_journal = back.sync_journal;
            host.effect(Effect::Open(self.nav.view), self.data.session.as_ref());
        } else if self.page().focus == Focus::Detail {
            self.page_mut().focus = Focus::List;
        } else if !self.page().query.is_empty() {
            self.filter(String::new());
        }
    }

    pub fn has_return(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn origins(&self) -> Vec<Item> {
        let Some(session) = &self.data.session else {
            return vec![];
        };
        match self.page().selected() {
            Some(Item::Card(i)) => {
                let mut events = session.cards[i].sources.clone();
                events.sort_unstable_by(|a, b| b.cmp(a));
                events.into_iter().map(Item::Event).collect()
            }
            Some(Item::Event(n)) => self
                .state()
                .into_iter()
                .flat_map(|s| &s.active)
                .filter(|&&i| session.cards[i].sources.contains(&n))
                .copied()
                .map(Item::Card)
                .collect(),
            Some(Item::Key(_) | Item::Section(_)) | None => Vec::new(),
        }
    }

    fn origin(&mut self, host: &mut impl Host) {
        if let Some(&item) = self.origins().get(self.page().link) {
            self.follow(item, host);
        }
    }

    fn choose(&mut self, host: &mut impl Host) {
        let Some(m) = self.modal.as_ref() else {
            return;
        };
        let i = m.cursor.index;
        if i >= self.choices(m) {
            return;
        }
        match m.kind {
            Dialog::Sections => {
                self.modal = None;
                self.back.clear();
                let p = &mut self.nav.pages[View::Settings as usize];
                p.locate(Item::Section(i), &self.data, View::Settings, None);
                p.focus = Focus::List;
            }
            Dialog::Diagnostics => {
                self.follow(Item::Key(self.data.checkout.diagnostics[i].setting), host)
            }
            Dialog::Recorded => {
                if let Some(r) = self.state().and_then(|s| s.recorded.as_ref()) {
                    self.follow(Item::Event(r.layers[i]), host);
                }
            }
            Dialog::Help => {}
        }
    }
}
