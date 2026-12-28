//! Terminal inspector and explicit live sessions (#1633, #1635, #1646).
//!
//! Register a panel in `Panel::ALL` and `App::browser[_mut]`, giving it a
//! Browser with its own domain Item keys. Handle its activation in `App::act`.
//! Schedule reads on `App::jobs`, add a typed Completion and validate its
//! identity in `App::complete` before updating the panel. Never read on draw.
//! Keep panel tests beside their module using `tests::Client`. The external
//! terminal harness lives in tests/run/tui.

mod checkout;
mod composer;
mod controls;
mod decisions;
mod history;
mod host;
mod invocation;
mod journal;
mod live;
mod preview;
mod recorded;
mod resolved;
mod semantic;
mod sessions;
mod shutdown;
mod terminal;
#[cfg(test)]
mod tests;

use anyhow::Result;
use controls::{Browser, Focus, Palette, Row, Ui, safe};
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{
    Terminal,
    backend::Backend,
    layout::{Constraint, Layout, Rect},
    widgets::{Block, Clear},
};
use semantic::{Action, Id, Item, Node, Noop, Request, Role, Sink, Tree};
use tokio::task::JoinSet;
use verona_types::AbsolutePath;

use crate::{
    Exit,
    args::{LoggingArgs, TuiArgs},
    runtime::Interrupt,
    settings,
};

pub(crate) use terminal::run;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Panel {
    #[default]
    Sessions,
    Journal,
    Resolved,
    Guide,
    Checkout,
    Preview,
}

impl Panel {
    const ALL: &[Self] = &[
        Self::Sessions,
        Self::Journal,
        Self::Resolved,
        Self::Guide,
        Self::Checkout,
        Self::Preview,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Sessions => "Sessions",
            Self::Journal => "Journal",
            Self::Resolved => "Resolved",
            Self::Guide => "Guide",
            Self::Checkout => "Checkout",
            Self::Preview => "Preview",
        }
    }
}

enum Completion {
    Project(AbsolutePath),
    Sessions(Box<sessions::Reply>),
    Journal(Box<journal::Reply>),
    Resolved(Box<resolved::Reply>),
    Live(Option<Box<live::Delivery>>),
    Invocation(Box<invocation::Reply>),
    Recorded(Box<recorded::Reply>),
    Checkout(AbsolutePath, Box<checkout::Checkout>),
    Preview(Box<preview::Reply>),
}

async fn drive(
    args: &TuiArgs,
    logging: &LoggingArgs,
    screen: &mut terminal::Screen,
    events: EventStream,
    interrupt: &mut Interrupt,
    stop: impl Future<Output = ()> + Send,
) -> Result<Exit> {
    let mut app = Box::new(App::new(args.session));
    app.host.configure(args, logging);
    app.preview.root.clone_from(&args.packages);
    let directory = args.cwd.clone();
    app.jobs.spawn_blocking(move || {
        settings::working_directory(directory.as_deref()).map(Completion::Project)
    });
    let result = app.run_loop(screen, events, interrupt, stop).await;
    // A setup error must not prevent draining other owned jobs.
    let result = match app.host.shutdown(interrupt).await {
        Ok(()) => result,
        Err(error) => Err(match result {
            Ok(_) => error,
            Err(first) => first.context(error),
        }),
    };
    app.shutdown(result).await
}

struct App {
    host: host::Host,
    project: Option<AbsolutePath>,
    jobs: JoinSet<Result<Completion>>,
    panel: Panel,
    sessions: sessions::Sessions,
    history: history::History,
    journal: journal::Journal,
    resolved: resolved::Resolved,
    live: Option<live::Live>,
    recorded: recorded::Recorded,
    guide: Browser,
    checkout: checkout::Checkout,
    preview: preview::Preview,
    help: bool,
    light: bool,
    paste: bool,
    generation: u64,
    published: Option<Tree>,
}

impl App {
    fn new(session: Option<verona_model::id::SessionId>) -> Self {
        Self {
            host: host::Host::default(),
            project: None,
            jobs: JoinSet::new(),
            panel: Panel::default(),
            sessions: sessions::Sessions::new(session),
            history: history::History::default(),
            journal: journal::Journal::default(),
            resolved: resolved::Resolved::default(),
            live: None,
            recorded: recorded::Recorded::default(),
            guide: guide(),
            checkout: checkout::Checkout::new(),
            preview: preview::Preview::new(),
            help: false,
            light: false,
            paste: false,
            generation: 0,
            published: None,
        }
    }

    fn complete(&mut self, completion: Completion) {
        self.published = None;
        match completion {
            Completion::Project(cwd) => {
                self.sessions.refresh(&cwd, &mut self.jobs);
                self.project = Some(cwd);
                self.open_checkout();
                self.preview
                    .open(self.panel, self.project.as_ref(), &mut self.jobs);
            }
            Completion::Preview(reply) => {
                self.preview
                    .complete(*reply, self.project.as_ref(), &mut self.jobs);
            }
            Completion::Sessions(reply) => {
                if self.sessions.complete(*reply) {
                    self.sync_session();
                } else if let Some(cwd) = &self.project {
                    self.sessions.refresh(cwd, &mut self.jobs);
                }
            }
            Completion::Journal(reply) => self.complete_journal(*reply),
            Completion::Resolved(reply) => self.complete_resolved(*reply),
            Completion::Live(delivery) => {
                if let Some(delivery) = delivery {
                    self.complete_live(*delivery, false);
                }
            }
            Completion::Invocation(reply) => self.complete_invocation(*reply),
            Completion::Recorded(reply) => self.complete_recorded(*reply),
            Completion::Checkout(cwd, checkout) => {
                if self.project.as_ref() == Some(&cwd) {
                    self.checkout.complete(*checkout);
                }
            }
        }
    }

    fn open_checkout(&mut self) {
        if self.panel == Panel::Checkout
            && let Some(cwd) = &self.project
        {
            self.checkout.open(cwd, &mut self.jobs);
        }
    }

    fn browser(&self) -> &Browser {
        if let Some(browser) = self.recorded.browser() {
            return browser;
        }
        match self.panel {
            Panel::Sessions => self.sessions.browser(),
            Panel::Journal => self.journal.browser(),
            Panel::Resolved => self.resolved.browser(),
            Panel::Guide => &self.guide,
            Panel::Checkout => self.checkout.browser(),
            Panel::Preview => &self.preview.browser,
        }
    }

    fn browser_mut(&mut self) -> &mut Browser {
        if let Some(browser) = self.recorded.browser_mut() {
            return browser;
        }
        match self.panel {
            Panel::Sessions => self.sessions.browser_mut(),
            Panel::Journal => self.journal.browser_mut(),
            Panel::Resolved => self.resolved.browser_mut(),
            Panel::Guide => &mut self.guide,
            Panel::Checkout => self.checkout.browser_mut(),
            Panel::Preview => &mut self.preview.browser,
        }
    }

    fn hidden_editor(&self) -> bool {
        self.live.as_ref().is_some_and(live::Live::editing)
            || self.preview.modal()
            || self.journal.editing()
            || self.browser().focus() == Focus::Filter
    }

    fn input(&mut self, event: &Event) -> Option<Exit> {
        if matches!(event, Event::Key(k) if k.kind == KeyEventKind::Press &&
            k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL))
        {
            return (!self.interrupt_active()).then_some(Exit::Interrupted);
        }
        let tree = self.published.as_ref()?;
        if tree.nodes[0].focused {
            // Below the minimum size there is no clickable surface. Preserve
            // the panel, filter and modal until the window grows again.
            if self.hidden_editor() {
                // A character meant for a temporarily hidden draft must
                // never turn into a global shortcut.
                return None;
            }
            if matches!(event, Event::Key(k) if k.kind == KeyEventKind::Press && k.code == KeyCode::Char('q'))
            {
                return (!self.defer_quit()).then_some(Exit::Success);
            }
            return None;
        }
        if let Some(live) = &mut self.live
            && live.editing()
            && matches!(event, Event::Key(_) | Event::Paste(_))
        {
            if let Some((id, action)) = live.input(event) {
                return self.act(&tree.request(id, action));
            }
            self.published = None;
            return None;
        }
        if !self.host.modal()
            && self.panel == Panel::Preview
            && self.preview.modal()
            && matches!(event, Event::Key(_) | Event::Paste(_))
        {
            if let Some((id, action)) = self.preview.binding(event) {
                return self.act(&tree.request(id, action));
            }
            self.published = None;
            self.preview.edit(event);
            return None;
        }
        if !self.host.modal()
            && self.journal.editing()
            && (matches!(event, Event::Paste(_))
                || matches!(event, Event::Key(k) if !matches!(k.code, KeyCode::Enter | KeyCode::Esc)))
        {
            self.published = None;
            self.journal.edit(event);
            return None;
        }
        if !self.host.modal()
            && !self.help
            && !self.journal.editing()
            && self.browser().focus() == Focus::Filter
            && matches!(event, Event::Key(_) | Event::Paste(_))
        {
            self.published = None;
            self.browser_mut().edit(event);
            if !self.recorded.visible() && self.panel == Panel::Resolved {
                self.resolved_selection_changed();
            }
            return None;
        }
        let request = match event {
            Event::Mouse(mouse) => tree.pointer(*mouse)?,
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                // Ctrl-V can be a paste shortcut. Only plain v requests
                // private text in Resolved and its Requests view.
                if self.panel == Panel::Resolved
                    && key.code == KeyCode::Char('v')
                    && key.modifiers != KeyModifiers::NONE
                {
                    return None;
                }
                let (id, action) = self.key(key.code)?;
                // Holding a key may navigate, but never activate a second control.
                if key.kind == KeyEventKind::Repeat
                    && matches!(action, Action::Activate | Action::Toggle | Action::Focus)
                {
                    return None;
                }
                tree.request(id, action)
            }
            Event::Paste(_) => {
                self.published = None;
                self.paste = true;
                return None;
            }
            Event::Resize(..) => {
                self.published = None;
                return None;
            }
            Event::Key(_) | Event::FocusGained | Event::FocusLost => return None,
        };
        self.act(&request)
    }

    fn key(&self, key: KeyCode) -> Option<(Id, Action)> {
        if self.help {
            return matches!(
                key,
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('?') | KeyCode::F(1)
            )
            .then_some((Id::Close, Action::Activate));
        }
        let navigation = match key {
            KeyCode::Up => Some(Action::Up),
            KeyCode::Down => Some(Action::Down),
            KeyCode::Home => Some(Action::Home),
            KeyCode::End => Some(Action::End),
            KeyCode::PageUp => Some(Action::PageUp),
            KeyCode::PageDown => Some(Action::PageDown),
            _ => None,
        };
        if self.host.modal() {
            if let Some(action) = navigation {
                return Some((Id::Host(host::Control::Details), action));
            }
            return self.host.key(key).map(|id| (id, Action::Activate));
        }
        if let Some(id) = self.host.key(key) {
            return Some((id, Action::Activate));
        }
        if let Some(binding) = self.recorded.key(key) {
            return Some(binding);
        }
        if !self.recorded.visible()
            && self.panel == Panel::Journal
            && let Some(id) = self.journal.key(key)
        {
            return Some((id, Action::Activate));
        }
        if !self.recorded.visible()
            && self.panel == Panel::Resolved
            && let Some(id) = self.resolved.key(key)
        {
            return Some((id, Action::Activate));
        }
        let browser = self.browser();
        let detail = browser.focus() == Focus::Detail;
        let target = if detail { Id::Detail } else { Id::List };
        Some(match key {
            KeyCode::Char('q') => (Id::Quit, Action::Activate),
            KeyCode::Char('?') | KeyCode::F(1) => (Id::Help, Action::Activate),
            KeyCode::Char('g') => (Id::Tab(Panel::Guide), Action::Activate),
            KeyCode::Char('s') => (Id::Tab(Panel::Sessions), Action::Activate),
            KeyCode::Char('j') => (Id::Tab(Panel::Journal), Action::Activate),
            KeyCode::Char('e') => (Id::Tab(Panel::Resolved), Action::Activate),
            KeyCode::Char('l') => (Id::Live(composer::Control::Open), Action::Activate),
            KeyCode::Char('r') => (Id::Refresh, Action::Activate),
            KeyCode::Char('c') => (Id::Tab(Panel::Checkout), Action::Activate),
            KeyCode::Char('d') if self.panel == Panel::Checkout => {
                (Id::Diagnostics, Action::Activate)
            }
            KeyCode::Esc if self.panel == Panel::Checkout && self.checkout.can_go_back() => {
                (Id::CheckoutBack, Action::Activate)
            }
            KeyCode::Char('p') => (Id::Tab(Panel::Preview), Action::Activate),
            KeyCode::Char('t') => (Id::Theme, Action::Activate),
            KeyCode::Char('/') => (Id::Filter, Action::Focus),
            KeyCode::Esc if browser.filtered() => (Id::Filter, Action::Activate),
            KeyCode::Esc if self.panel == Panel::Sessions && self.sessions.in_summary() => {
                (Id::Back, Action::Activate)
            }
            KeyCode::Esc if detail => (Id::List, Action::Focus),
            KeyCode::Tab | KeyCode::BackTab => {
                (if detail { Id::List } else { Id::Detail }, Action::Focus)
            }
            KeyCode::Enter if self.panel == Panel::Sessions && !self.sessions.in_summary() => {
                (Id::Open, Action::Activate)
            }
            KeyCode::Enter => (Id::Row(browser.selected()?.id.clone()), Action::Activate),
            _ => (target, navigation?),
        })
    }

    /// A visible settings dialog owns its history controls. Only its
    /// unhandled browser commands can fall through to shared navigation.
    fn history_action(&mut self, request: &Request) -> bool {
        if self.recorded_action(request) {
            return true;
        }
        if self.recorded.visible() {
            return false;
        }
        match self.panel {
            Panel::Journal => self.journal_action(request),
            Panel::Resolved => self.resolved_action(request),
            _ => false,
        }
    }

    /// Consume the committed frame *before* applying any accepted request.
    /// A second request cannot use it, even in the gap before redraw.
    fn act(&mut self, request: &Request) -> Option<Exit> {
        if !self.published.as_ref()?.accepts(request) {
            return None;
        }
        self.published = None;
        self.paste = false;
        if self.history_action(request) {
            return None;
        }
        match &request.id {
            Id::Quit => return (!self.defer_quit()).then_some(Exit::Success),
            Id::Help => self.help = true,
            Id::Close => self.help = false,
            Id::Theme => self.light = !self.light,
            Id::Host(control) => {
                if let Some(cwd) = &self.project {
                    self.host.act(
                        *control,
                        request.action,
                        cwd,
                        &self.sessions,
                        self.history.position(),
                    );
                    if *control == host::Control::Compose
                        && let Some(live) = &mut self.live
                    {
                        live.act(composer::Control::Open, Action::Activate, &mut self.jobs);
                    }
                }
            }
            Id::Live(control) => {
                if let Some(live) = &mut self.live {
                    live.act(*control, request.action, &mut self.jobs);
                }
            }
            Id::Decision(target, button) => {
                if let Some(live) = &mut self.live {
                    live.decide(target, *button, request.action);
                }
            }
            Id::Tab(Panel::Journal) => {
                if self.panel != Panel::Journal
                    && let Some(position) = self.history.position()
                {
                    self.open_journal(position.applied, self.panel);
                }
            }
            Id::Tab(Panel::Resolved) => self.open_resolved(),
            Id::Open | Id::Back | Id::Refresh => {
                if let Some(cwd) = &self.project {
                    self.sessions.act(&request.id, cwd, &mut self.jobs);
                    if request.id == Id::Back {
                        self.sync_session();
                    }
                }
            }
            Id::Tab(panel) => {
                self.panel = *panel;
                self.open_checkout();
                self.preview
                    .open(*panel, self.project.as_ref(), &mut self.jobs);
            }
            Id::Diagnostics => self.checkout.diagnostics(),
            Id::CheckoutBack => self.checkout.back(),
            Id::OpenSetting(key) => self.checkout.follow(key),
            Id::Row(Item::Diagnostic(Some(key))) if request.action == Action::Activate => {
                self.checkout.follow(key);
            }
            Id::Draft(control) => self.preview.act(
                *control,
                request.action,
                self.project.as_ref(),
                &mut self.jobs,
            ),
            Id::Row(Item::Package(label)) if request.action == Action::Activate => {
                self.preview.begin(label);
            }
            Id::Filter if request.action == Action::Activate => self.browser_mut().clear_filter(),
            Id::List | Id::Detail | Id::Filter | Id::Row(_) => {
                self.browser_mut().act(&request.id, request.action);
            }
            Id::Dialog
            | Id::Window
            | Id::Status
            | Id::Project
            | Id::CheckoutInfo
            | Id::Journal(_)
            | Id::Recorded(_)
            | Id::Invocation(_)
            | Id::Resolved(_) => {}
        }
        if !self.recorded.visible() && self.panel == Panel::Resolved {
            self.resolved_selection_changed();
        }
        None
    }

    fn render<B: Backend>(
        &mut self,
        terminal: &mut Terminal<B>,
        sink: &mut impl Sink,
    ) -> Result<(), B::Error> {
        self.published = None;
        self.recorded.sync(self.history.position(), self.panel);
        self.generation += 1;
        let mut next = None;
        terminal.draw(|frame| {
            let mut tree = Tree::new(self.generation, frame.area());
            self.draw(&mut Ui {
                frame,
                tree: &mut tree,
                palette: Palette::new(self.light),
            });
            next = Some(tree);
        })?;
        if let Some(tree) = next {
            sink.publish(&tree);
            self.published = Some(tree);
        }
        Ok(())
    }

    fn draw(&mut self, ui: &mut Ui<'_, '_>) {
        let area = ui.frame.area();
        ui.frame
            .render_widget(Block::new().style(ui.palette.body), area);
        if area.width < 60 || area.height < 18 {
            let text = if self.hidden_editor() {
                "Resize to 60 x 18 to return to the editor"
            } else {
                "Resize to 60 x 18 or larger.  q Quit"
            };
            ui.text(area, text, ui.palette.body);
            ui.tree.nodes[0].focused = true;
            ui.tree.nodes[0].name = text.into();
            return;
        }
        if let Some(live) = &mut self.live
            && live.editing()
        {
            live.draw(ui, area);
            return;
        }
        if self.host.modal() {
            self.host.draw(ui, area, &self.project_name());
            return;
        }
        if self.panel == Panel::Preview && self.preview.modal() {
            self.preview.draw(ui, area);
            return;
        }
        self.draw_inspector(ui, area);
    }

    fn project_name(&self) -> String {
        self.project.as_ref().map_or_else(
            || "Opening project…".into(),
            |cwd| {
                let path = cwd.as_path();
                safe(
                    &path
                        .file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy(),
                )
            },
        )
    }

    fn draw_inspector(&mut self, ui: &mut Ui<'_, '_>, area: Rect) {
        let [bar, project, tabs, body, status] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas(area);
        self.toolbar(ui, bar);
        let name = self.project_name();
        let project = if self.project.is_some() && !self.sessions.busy() {
            let selected = matches!(
                self.panel,
                Panel::Sessions | Panel::Journal | Panel::Resolved
            ) && self.sessions.selected_recording().is_some();
            self.host.button(ui, project, selected)
        } else {
            project
        };
        ui.text(project, &format!("  {name}"), ui.palette.body.bold());
        ui.tree.add(
            Id::Window,
            Node::new(Id::Project, Role::Status, &name, project),
        );
        self.tabs(ui, tabs);
        // At 60×18 the header can leave too little space for the last
        // row of Help, which owns its only focus and dismissal action.
        let overlay = body;
        if self.recorded.draw(ui, body.union(status)) {
            return;
        }
        let body = if self.panel == Panel::Journal
            && let Some(position) = self.history.position()
        {
            self.journal
                .header(ui, body, position, self.history.following())
        } else if self.panel == Panel::Resolved
            && let Some(position) = self.history.position()
        {
            self.resolved.header(ui, body, position)
        } else {
            body
        };
        self.draw_panel(ui, body);
        let message = if self.panel == Panel::Sessions && self.browser().focus() != Focus::Filter {
            self.sessions.footer(ui, status, self.paste);
            None
        } else if self.panel == Panel::Journal && self.browser().focus() != Focus::Filter {
            self.journal.footer(ui, status, self.history.following());
            None
        } else if self.panel == Panel::Resolved && self.browser().focus() != Focus::Filter {
            self.resolved.footer(ui, status);
            None
        } else if self.paste {
            Some("  Paste ignored outside an editor")
        } else if self.browser().focus() == Focus::Filter {
            Some("  Enter Apply   Esc Cancel")
        } else if self.panel == Panel::Checkout && self.checkout.link_button(ui, status) {
            None
        } else if self.panel == Panel::Preview {
            self.preview.status(ui, status);
            None
        } else {
            Some("  ↑↓ Move   Tab Focus   / Filter   Enter Details")
        };
        if let Some(message) = message {
            ui.text(status, message, ui.palette.bar);
            ui.tree.add(
                Id::Window,
                Node::new(Id::Status, Role::Status, message, status),
            );
        }
        if self.help {
            help(ui, overlay);
        } else if self.journal.editing() {
            self.journal.dialog(ui, body);
        }
    }

    fn draw_panel(&mut self, ui: &mut Ui<'_, '_>, body: Rect) {
        let title = match self.panel {
            Panel::Checkout => return self.checkout.draw(ui, body),
            Panel::Sessions => self.sessions.title(),
            Panel::Resolved if self.resolved.requests.visible() => "Invocations",
            Panel::Journal | Panel::Resolved | Panel::Guide | Panel::Preview => self.panel.label(),
        };
        self.browser_mut().draw(ui, body, title);
        // Unfiltered journal rows belong to the full recording, even when
        // the loaded window is smaller. A filter is local to its page.
        if self.panel == Panel::Journal
            && !self.browser().filtered()
            && let Some(position) = self.history.position()
            && let Ok(total) = usize::try_from(position.head.get())
        {
            for node in &mut ui.tree.nodes {
                if let Id::Row(Item::Event(seq)) = node.id
                    && let Ok(index) = usize::try_from(seq.get())
                {
                    node.position = Some((index, total));
                }
            }
        }
    }

    fn toolbar(&self, ui: &mut Ui<'_, '_>, bar: Rect) {
        let [title, theme, help, quit] = Layout::horizontal([
            Constraint::Fill(1),
            Constraint::Length(10),
            Constraint::Length(9),
            Constraint::Length(9),
        ])
        .areas(bar);
        ui.button(
            Id::Window,
            Id::Theme,
            if self.light { " t Dark" } else { " t Light" },
            theme,
            false,
        );
        ui.button(Id::Window, Id::Help, " ? Help", help, false);
        ui.button(Id::Window, Id::Quit, " q Quit", quit, false);
        if let Some(live) = &self.live {
            live.button(ui, title, self.history.position());
            return;
        }
        ui.text(
            title,
            "  VERONA  Inspector  /  Offline",
            ui.palette.bar.bold(),
        );
    }

    fn tabs(&self, ui: &mut Ui<'_, '_>, mut area: Rect) {
        for &panel in Panel::ALL {
            if matches!(panel, Panel::Journal | Panel::Resolved)
                && self.history.position().is_none()
            {
                continue;
            }
            let name = panel.label();
            let selected = panel == self.panel;
            let text = if selected {
                format!("[{name}]")
            } else {
                format!(" {name} ")
            };
            let width = u16::try_from(text.len())
                .unwrap_or(u16::MAX)
                .min(area.width);
            let tab = Rect { width, ..area };
            ui.text(
                tab,
                &text,
                if selected {
                    ui.palette.accent
                } else {
                    ui.palette.muted
                },
            );
            ui.tree.add(
                Id::Window,
                Node::new(Id::Tab(panel), Role::Tab, name, tab)
                    .selected(selected)
                    .bind(&[Action::Activate], false),
            );
            area.x += width;
            area.width -= width;
        }
    }
}

fn help(ui: &mut Ui<'_, '_>, body: Rect) {
    let area = body.centered(Constraint::Length(50), Constraint::Length(13));
    ui.frame.render_widget(Clear, area);
    let border = Block::bordered()
        .title(" Keyboard help ")
        .style(ui.palette.accent);
    let inside = border.inner(area);
    ui.frame.render_widget(border, area);
    ui.tree.isolate("Keyboard help", area);
    let mut rows = inside.rows();
    for label in [
        "  ↑ ↓          Move one row",
        "  Home / End   First or last row",
        "  PgUp / PgDn  Move a page",
        "  Tab          Toggle list and details",
        "  /            Filter the list",
        "  Enter        Apply filter or read details",
        "  Esc          Cancel or clear filter",
        "  s Sessions   j Journal   e Resolved   g Guide",
        "  c Checkout   p Preview   t Switch theme",
        "  q            Quit from the main screen",
    ] {
        if let Some(line) = rows.next() {
            ui.text(line, label, ui.palette.body);
        }
    }
    if let Some(button) = rows.next() {
        ui.button(Id::Dialog, Id::Close, "  [Esc] Close help", button, true);
    }
}

/// The offline guide doubles as a searchable reference to the companion
/// commands. Selecting a topic displays text only.
fn guide() -> Browser {
    let topics = [
        (
            "list",
            "Find recordings",
            "sessions list",
            "List sessions in this project by last use. An unreadable journal can prevent identifying the newest recording.",
        ),
        (
            "session",
            "Session summary",
            "sessions show ID",
            "Read a session's head, project and recorded activity.",
        ),
        (
            "context",
            "Active context",
            "inspect context",
            "See the ordered entries retained for the next request and their token estimates.",
        ),
        (
            "scopes",
            "Scope outcomes",
            "inspect scopes",
            "Read the attempts, goals and results behind a folded entry.",
        ),
        (
            "settings",
            "Recorded settings",
            "inspect settings",
            "Use --through N to see the role, permissions and layers after event N.",
        ),
        (
            "model",
            "Model request",
            "inspect invocation ID",
            "Read the original frozen request. It can contain private text.",
        ),
        (
            "revision",
            "Earlier context",
            "inspect context --revision ID",
            "Use a context revision ID here. It differs from the journal sequence number.",
        ),
        (
            "events",
            "Transitions",
            "inspect transitions",
            "See when the active context changed and which revision followed.",
        ),
        (
            "diff",
            "Compare revisions",
            "inspect diff revisions A B",
            "Compare two recorded context revisions.",
        ),
        (
            "decisions",
            "Decisions",
            "inspect decisions",
            "See the proposals, signals and verdicts recorded for the session.",
        ),
        (
            "usage",
            "Token usage",
            "usage",
            "Read recorded token counts and estimated cost.",
        ),
        (
            "checkout",
            "Checkout files",
            "inspect git",
            "Inspect the current checkout, including staged and unstaged changes.",
        ),
        (
            "commands",
            "Slash commands",
            "commands list",
            "List slash commands, their argument hints and where they were defined.",
        ),
    ];
    Browser::new(
        topics
            .into_iter()
            .map(|(id, title, command, note)| {
                Row::new(
                    Item::Guide(id),
                    title,
                    [
                        String::new(),
                        format!("verona {command}"),
                        String::new(),
                        note.into(),
                    ],
                )
            })
            .collect(),
        "No topics",
    )
}
