//! Lipan component, read boundary and event routing (#144).

use crate::{
    browser::{Anchor, Browser, Page, Row, View},
    dialog::{Dialog, Kind},
    fixture::{Bundle, Seq, Session, Snapshot, safe},
    theme::{Palette, Themes},
    view::{self, Geometry},
};
use tui_lipan::{automation::SemanticLive, prelude::*};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Request {
    pub at: Seq,
    pub generation: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Effect {
    Navigate(View),
    Apply(Seq),
    Read(Request),
}

pub struct Reply {
    pub request: Request,
    pub snapshot: usize,
}

pub trait Boundary {
    fn effect(&self, _effect: Effect) {}
    /// An opt-in host can retain collection metadata alongside Lipan's native tree.
    fn rendered(&self, _app: &Inspector, _ctx: &Context<Inspector>) {}
    fn read(&self, session: &Session, request: Request, link: &Link<Msg>) {
        link.send(Msg::Received(Reply {
            request,
            snapshot: session.read(request.at),
        }));
    }
}

struct Offline;
impl Boundary for Offline {}

pub struct Inspector {
    pub data: Bundle,
    themes: Themes,
    dark: bool,
    pub boundary: Box<dyn Boundary>,
}

pub enum Msg {
    Open(View),
    Select(Row),
    Activate(Row),
    Edit(InputEvent),
    Submit(InputEvent),
    Received(Reply),
    Focus(bool),
    Window(usize),
    Scrolled(Anchor),
    DialogCursor(usize),
    DialogActivate(usize),
    DialogScroll(Anchor),
    ToggleChanges,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Prompt {
    Filter,
    Jump,
}

pub struct Edit {
    pub prompt: Prompt,
    pub input: TextInput,
    pub error: Option<String>,
}

struct Return {
    from: View,
    destination: Page,
    dialog: Option<Dialog>,
    entered_detail: bool,
}

impl Return {
    fn restore(self, browser: &mut Browser) -> Option<Dialog> {
        // Only undo the page changed by this link. A history reply may have
        // populated another page while the user was inspecting the target.
        *browser.page_mut() = self.destination;
        browser.view = self.from;
        self.dialog
    }
}

pub struct State {
    pub browser: Browser,
    pub pending: Option<Request>,
    pub snapshot: Option<usize>,
    pub dark: bool,
    pub edit: Option<Edit>,
    pub dialog: Option<Dialog>,
    links: Vec<Return>,
    waiting: Option<Page>,
}

impl State {
    pub fn linked(&self) -> bool {
        !self.links.is_empty()
    }
    pub fn at(&self) -> Option<Seq> {
        self.pending.map(|r| r.at)
    }
    pub fn page(&self) -> &Page {
        self.browser.page()
    }
    pub fn view(&self) -> View {
        self.browser.view
    }
    pub fn focus(&self, rect: Rect) -> &'static str {
        if Geometry::tiny(rect) {
            "resize"
        } else if let Some(dialog) = &self.dialog {
            dialog.focus()
        } else if self.edit.is_some() {
            "input"
        } else if self.page().detail {
            "detail"
        } else {
            "list"
        }
    }
}

impl Inspector {
    pub fn new(data: Bundle, themes: Themes, dark: bool) -> Self {
        Self {
            data,
            themes,
            dark,
            boundary: Box::new(Offline),
        }
    }
    pub fn palette(&self, s: &State) -> Palette {
        if s.dark {
            self.themes.dark
        } else {
            self.themes.light
        }
    }
    pub fn moment(&self, s: &State) -> Option<&Snapshot> {
        Some(&self.data.session.as_ref()?.states[s.snapshot?])
    }
    fn navigate(&self, s: &mut State, view: View) {
        s.browser.view = view;
        self.boundary.effect(Effect::Navigate(view));
    }
    fn receive(&self, ctx: &mut Context<Self>, reply: Reply) {
        let s = &mut ctx.state;
        if s.pending != Some(reply.request) || s.snapshot.is_some() {
            return;
        }
        s.snapshot = Some(reply.snapshot);
        if let Some(mut previous) = s.waiting.take() {
            let current = &mut s.browser.pages[View::Resolved as usize];
            if previous.query != current.query {
                previous.filter(
                    &self.data,
                    View::Resolved,
                    self.moment(s),
                    s.browser.pages[View::Resolved as usize].query.clone(),
                );
            }
            s.browser.pages[View::Resolved as usize] = previous;
        }
        let state = self.moment(s).expect("reply for present session");
        s.browser.pages[View::Resolved as usize].reconstruct(&self.data, state);
        // An inspector opened while the response was outstanding also needs its layer list.
        if let Some(dialog) = &s.dialog
            && dialog.kind == Kind::Recorded
        {
            s.dialog = Some(Dialog {
                comparison: dialog.comparison,
                ..Dialog::new(Kind::Recorded, self, s)
            });
        }
        let mut announcement = format!("Event {}", reply.request.at);
        if let Some(mode) = state.recorded.as_ref().and_then(|r| r.mode.as_ref()) {
            announcement.push_str(&format!(", permission mode {mode}"));
        }
        ctx.announce(announcement, SemanticLive::Polite);
    }
    fn apply(&self, ctx: &mut Context<Self>, at: Seq) {
        let Some(session) = &self.data.session else {
            return;
        };
        let capacity = Geometry::new(ctx.viewport(), View::Journal).capacity();
        let s = &mut ctx.state;
        let request = Request {
            at,
            generation: s.pending.map_or(1, |r| r.generation + 1),
        };
        s.links.clear();
        if s.waiting.is_none() {
            let page = &mut s.browser.pages[View::Resolved as usize];
            let query = page.query.clone();
            s.waiting = Some(std::mem::take(page));
            page.query = query;
        }
        s.pending = Some(request);
        s.snapshot = None;
        let journal = &mut s.browser.pages[View::Journal as usize];
        if journal.position(Row::Event(at)).is_none() {
            journal.filter(&self.data, View::Journal, None, String::new());
        }
        journal.seek(Row::Event(at), capacity);
        self.boundary.effect(Effect::Apply(at));
        self.boundary.effect(Effect::Read(request));
        ctx.announce(format!("Reading event {at}"), SemanticLive::Polite);
        self.boundary.read(session, request, ctx.link());
    }
    fn filter(&self, s: &mut State, query: String) {
        let view = s.view();
        let state = self.moment(s);
        s.browser.page_mut().filter(&self.data, view, state, query);
    }
    fn follow(&self, s: &mut State, row: Row, rect: Rect) {
        let (view, detail) = match row {
            Row::Section(_) => (View::Settings, false),
            Row::Key(_) => (View::Settings, true),
            Row::Card(_) => (View::Resolved, true),
            Row::Event(_) => (View::Journal, false),
        };
        let dialog = s.dialog.take().filter(|d| d.kind == Kind::Recorded);
        if !matches!(row, Row::Section(_)) {
            s.links.push(Return {
                from: s.view(),
                destination: s.browser.pages[view as usize].clone(),
                dialog,
                entered_detail: detail,
            });
        }
        self.navigate(s, view);
        if s.page().position(row).is_none() || matches!(row, Row::Section(_)) {
            self.filter(s, String::new());
        }
        let page = s.browser.page_mut();
        page.seek(row, Geometry::new(rect, view).capacity());
        page.reset_detail();
        page.detail = detail;
    }
    fn back(&self, s: &mut State) {
        if s.page().detail && !s.links.last().is_some_and(|link| link.entered_detail) {
            s.browser.page_mut().detail = false;
        } else if let Some(link) = s.links.pop() {
            s.dialog = link.restore(&mut s.browser);
            self.boundary.effect(Effect::Navigate(s.view()));
        } else if !s.page().query.is_empty() {
            self.filter(s, String::new());
        }
    }
    fn visit(&self, s: &mut State, view: View) {
        if view != s.view() {
            while let Some(link) = s.links.pop() {
                link.restore(&mut s.browser);
            }
            self.navigate(s, view);
        }
    }
    fn choose(&self, s: &mut State, rect: Rect) {
        let Some(dialog) = &s.dialog else { return };
        if let Some(row) = dialog.target(self, s) {
            self.follow(s, row, rect)
        }
    }
    fn submit(&self, ctx: &mut Context<Self>, event: InputEvent) {
        let s = &mut ctx.state;
        let Some(edit) = &mut s.edit else { return };
        let value = safe(&event.value);
        match edit.prompt {
            Prompt::Filter => {
                s.edit = None;
                self.filter(s, value);
            }
            Prompt::Jump => {
                let Some(session) = &self.data.session else {
                    return;
                };
                // All malformed, overflowing and out-of-range jumps share this one inline hint.
                let Ok(n) = value.parse::<usize>() else {
                    edit.error = Some(format!("Enter digits from 1 to {}", session.head));
                    return;
                };
                let Some(at) = Seq::new(n)
                    .filter(|at| *at <= session.head && value.bytes().all(|c| c.is_ascii_digit()))
                else {
                    edit.error = Some(format!("Outside 1 to {}", session.head));
                    return;
                };
                s.edit = None;
                self.navigate(s, View::Resolved);
                self.apply(ctx, at);
            }
        }
    }
    fn activate(&self, ctx: &mut Context<Self>) {
        let s = &mut ctx.state;
        match s.page().selected() {
            Some(Row::Event(at)) => {
                self.navigate(s, View::Resolved);
                self.apply(ctx, at);
            }
            Some(_) => s.browser.page_mut().detail = true,
            None => {}
        }
    }

    fn key(&self, key: KeyCode, ctx: &mut Context<Self>) {
        let rect = ctx.viewport();
        let s = &mut ctx.state;
        if Geometry::tiny(rect) {
            if key == KeyCode::Char('q') {
                ctx.quit()
            }
            return;
        }
        if s.edit.is_some() {
            if key == KeyCode::Esc {
                s.edit = None
            }
            return;
        }
        if let Some(dialog) = &mut s.dialog {
            match key {
                KeyCode::Esc => s.dialog = None,
                KeyCode::Char('v') if dialog.kind == Kind::Recorded => {
                    ctx.link().send(Msg::ToggleChanges);
                }
                _ if dialog.comparison.is_some() => {}
                KeyCode::Tab | KeyCode::BackTab if dialog.kind.has_notes() && dialog.count > 0 => {
                    dialog.notes = !dialog.notes;
                }
                KeyCode::Char('o') | KeyCode::Enter => self.choose(s, rect),
                _ => {}
            }
            return;
        }
        let geometry = Geometry::new(rect, s.view());
        let session_view = s.view() != View::Settings && self.data.session.is_some();
        match key {
            KeyCode::Char('q') => ctx.quit(),
            KeyCode::Char('t') => s.dark = !s.dark,
            KeyCode::Char(c @ '1'..='3') => self.visit(s, View::ALL[c as usize - '1' as usize]),
            KeyCode::Char('/') | KeyCode::Char('g')
                if key == KeyCode::Char('/') || session_view =>
            {
                let prompt = if key == KeyCode::Char('/') {
                    Prompt::Filter
                } else {
                    Prompt::Jump
                };
                let mut input = TextInput::default();
                if prompt == Prompt::Filter && !s.page().query.is_empty() {
                    input = TextInput::new(s.page().query.clone());
                    input.select_all();
                }
                s.edit = Some(Edit {
                    prompt,
                    input,
                    error: None,
                });
            }
            KeyCode::Char(c @ ('[' | ']' | 'h')) if session_view => {
                let head = self.data.session.as_ref().expect("session").head;
                let current = s.at().expect("position");
                let next = match c {
                    '[' => Seq::new(current.get() - 1).unwrap_or(current),
                    ']' => Seq::new(current.get().saturating_add(1))
                        .expect("positive")
                        .min(head),
                    _ => head,
                };
                if next != current || s.view() == View::Journal {
                    self.apply(ctx, next)
                }
            }
            KeyCode::Char('?') => s.dialog = Some(Dialog::new(Kind::Help, self, s)),
            KeyCode::Char('s') if s.view() == View::Settings => {
                s.dialog = Some(Dialog::new(Kind::Sections, self, s))
            }
            KeyCode::Char('d') if s.view() == View::Settings => {
                s.dialog = Some(Dialog::new(Kind::Diagnostics, self, s))
            }
            KeyCode::Char('i') if session_view => {
                s.dialog = Some(Dialog::new(Kind::Recorded, self, s))
            }
            KeyCode::Char('o') if s.page().detail || geometry.split => {
                if let Some(&row) = s
                    .page()
                    .links(&self.data, self.moment(s))
                    .get(s.page().reference)
                {
                    self.follow(s, row, rect);
                }
            }
            KeyCode::Left | KeyCode::Right if s.page().detail => {
                let len = s.page().links(&self.data, self.moment(s)).len();
                if len > 0 {
                    let page = s.browser.page_mut();
                    page.reference =
                        (page.reference + if key == KeyCode::Left { 1 } else { len - 1 }) % len;
                }
            }
            KeyCode::Esc => self.back(s),
            KeyCode::Enter => self.activate(ctx),
            KeyCode::Char(' ') if s.view() == View::Journal && s.page().selected().is_some() => {
                s.browser.page_mut().detail = true
            }
            KeyCode::Tab | KeyCode::BackTab if s.page().selected().is_some() => {
                s.browser.page_mut().detail = !s.page().detail
            }
            _ => {
                let page = s.browser.page_mut();
                if !page.detail {
                    let n = geometry.capacity();
                    let index = match key {
                        KeyCode::Down => page.cursor + 1,
                        KeyCode::Up => page.cursor.saturating_sub(1),
                        KeyCode::Home => 0,
                        KeyCode::End => usize::MAX,
                        KeyCode::PageDown => page.cursor + n,
                        KeyCode::PageUp => page.cursor.saturating_sub(n),
                        _ => return,
                    };
                    page.select(index, n);
                }
            }
        }
    }
    fn refresh(ctx: &mut Context<Self>) -> Update {
        ctx.request_focus(ctx.state.focus(ctx.viewport()));
        Update::render()
    }
}

impl Component for Inspector {
    type Properties = ();
    type Message = Msg;
    type State = State;
    fn create_state(&self, _: &()) -> State {
        State {
            browser: Browser::new(&self.data),
            pending: None,
            snapshot: None,
            dark: self.dark,
            edit: None,
            dialog: None,
            links: vec![],
            waiting: None,
        }
    }
    fn init(&mut self, ctx: &mut Context<Self>) -> Update {
        if let Some(session) = &self.data.session {
            self.apply(ctx, session.head)
        }
        Self::refresh(ctx)
    }
    fn view(&self, ctx: &Context<Self>) -> Element {
        let screen = view::screen(self, ctx);
        self.boundary.rendered(self, ctx);
        screen
    }
    fn on_key(&mut self, key: KeyEvent, ctx: &mut Context<Self>) -> KeyUpdate {
        self.key(key.code, ctx);
        KeyUpdate::handled(Self::refresh(ctx))
    }
    fn on_viewport_changed(&mut self, _rect: Rect, ctx: &mut Context<Self>) -> Update {
        Self::refresh(ctx)
    }
    fn update(&mut self, msg: Msg, ctx: &mut Context<Self>) -> Update {
        let rect = ctx.viewport();
        let s = &mut ctx.state;
        match msg {
            Msg::Edit(event) => {
                if let Some(edit) = &mut s.edit {
                    edit.error = None;
                    event.apply_to(&mut edit.input);
                    let clean = safe(edit.input.text()).replace('\n', " ");
                    if clean != edit.input.text() {
                        edit.input = TextInput::new(clean);
                    }
                }
            }
            Msg::Submit(event) => self.submit(ctx, event),
            Msg::Received(reply) => self.receive(ctx, reply),
            Msg::ToggleChanges => {
                if let Some(d) = &mut s.dialog
                    && d.kind == Kind::Recorded
                    && !Geometry::tiny(rect)
                {
                    d.comparison = d.comparison.is_none().then(Anchor::default);
                }
            }
            Msg::DialogActivate(cursor) | Msg::DialogCursor(cursor) => {
                if let Some(d) = &mut s.dialog
                    && d.comparison.is_none()
                    && cursor < d.count
                {
                    if d.cursor != cursor {
                        d.anchor = Anchor::default()
                    }
                    d.cursor = cursor;
                    d.notes = false;
                    if matches!(msg, Msg::DialogActivate(_)) {
                        self.choose(s, rect)
                    }
                }
            }
            Msg::DialogScroll(anchor) => {
                if let Some(d) = &mut s.dialog {
                    *d.comparison.as_mut().unwrap_or(&mut d.anchor) = anchor
                }
            }
            _ if s.edit.is_some() || s.dialog.is_some() || Geometry::tiny(rect) => {
                return Update::none();
            }
            Msg::Window(top) => {
                let capacity = Geometry::new(rect, s.view()).capacity();
                let page = s.browser.page_mut();
                page.top = top.min(page.rows.len().saturating_sub(capacity));
                let cursor = page.cursor.clamp(page.top, page.top + capacity - 1);
                page.select(cursor, capacity);
            }
            Msg::Scrolled(anchor) => s.browser.page_mut().anchor = anchor,
            Msg::Focus(detail) => {
                if s.page().detail == detail {
                    return Update::none();
                }
                if !detail || s.page().selected().is_some() {
                    s.browser.page_mut().detail = detail
                }
            }
            Msg::Open(view) => self.visit(s, view),
            Msg::Select(row) | Msg::Activate(row) => {
                if let Some(index) = s.page().position(row) {
                    let n = Geometry::new(rect, s.view()).capacity();
                    let page = s.browser.page_mut();
                    // Start from the window painted for the old cursor at this size.
                    page.top = page.start(n);
                    page.select(index, n);
                    page.detail = false;
                    if matches!(msg, Msg::Activate(_)) {
                        self.activate(ctx)
                    }
                }
            }
        }
        Self::refresh(ctx)
    }
}
