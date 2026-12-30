//! A bounded window of safe envelope metadata and explicit history actions (#1637).

#[cfg(test)]
mod tests;

use ratatui::{
    layout::{Constraint, Layout, Rect},
    widgets::{Block, Clear},
};
use verona_core::api::{ApiError, SessionReader};
use verona_model::{
    apply::AnyEvent,
    event::RawEvent,
    id::{ProjectId, Seq, SessionId},
};

use super::{
    Action, App, Browser, Completion, Event, Focus, Id, Item, KeyCode, KeyEventKind, Node, Panel,
    Request, Role, Row, Ui,
    history::{Position, Reads, Ticket},
};

const PAGE: u64 = 96;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Control {
    Apply,
    Earlier,
    Later,
    Follow,
    Jump,
    Input,
    Go,
    Cancel,
    Position,
    Highlight,
}

#[derive(Clone, Copy, Debug)]
enum View {
    Page(Seq),
    // A refresh can supersede a page in flight. Keep the jump target
    // until the head check has answered and the page can be requested.
    Head { seen: Seq, page: Option<Seq> },
}

struct Page {
    rows: Vec<Row>,
    first: Seq,
    last: Seq,
    partial: bool,
}

impl Page {
    fn read(reader: &SessionReader, at: Seq, head: Seq) -> Result<Self, ApiError> {
        let after = Seq::new(
            at.get()
                .saturating_sub(PAGE / 2)
                .min(head.get().saturating_sub(PAGE)),
        );
        let through = Seq::new(after.get().saturating_add(PAGE).min(head.get()));
        let events = reader.events(after, through);
        let (first, last, events, partial) = if let Ok(rows) = events {
            (Seq::new(after.get() + 1), through, rows, false)
        } else {
            // A damaged neighbor must not hide a valid prefix. Retry only
            // the requested event and mark the incomplete window explicitly.
            let before = Seq::new(at.get() - 1);
            (at, at, reader.events(before, at)?, true)
        };
        Ok(Self {
            rows: events.into_iter().map(event_row).collect(),
            first,
            last,
            partial,
        })
    }
}

/// The display vocabulary is closed. Unknown kind names and decoder errors
/// can carry arbitrary text. Neither ever reaches a row, filter or capture.
fn event_row(raw: RawEvent) -> Row {
    let seq = raw.seq;
    let id = raw.id;
    let version = raw.schema_version;
    let kind = if raw.kind.is_known() {
        raw.kind.as_str().to_owned()
    } else {
        "Unknown event".to_owned()
    };
    let note = match AnyEvent::from_raw(raw) {
        Ok(AnyEvent::Known(_)) => "Committed event",
        Ok(AnyEvent::Raw(_)) => "Unknown kind or version · metadata only",
        // Decoder messages may include private payload fields.
        Err(_) => "Unreadable payload · metadata only",
    };
    Row::new(
        Item::Event(seq),
        &format!("{seq}  {kind}"),
        [
            note.to_owned(),
            format!("Schema version {version}"),
            format!("Event {id}"),
        ],
    )
}

enum Read {
    Page(Page),
    Head(Seq),
}

pub(super) struct Reply {
    ticket: Ticket<View>,
    result: Result<Read, ApiError>,
}

pub(super) struct Journal {
    browser: Browser,
    prior: Option<Box<Browser>>,
    reads: Reads<View>,
    range: Option<(Seq, Seq)>,
    // The running slot holds only a serial and travels between Journals.
    // Keep each Journal's own request separate from transient notices.
    loading: Option<View>,
    notice: Option<&'static str>,
    jump: Option<String>,
    back: Panel,
    pub(super) visiting_origin: bool,
}

impl Default for Journal {
    fn default() -> Self {
        Self {
            browser: Browser::new(Vec::new(), "No events"),
            prior: None,
            reads: Reads::default(),
            range: None,
            loading: None,
            notice: None,
            jump: None,
            back: Panel::Sessions,
            visiting_origin: false,
        }
    }
}

impl Journal {
    fn clear(&mut self) {
        // Keep the old running slot until it returns, even across sessions.
        self.reads.cancel();
        self.browser = Browser::new(Vec::new(), "No events");
        self.prior = None;
        self.range = None;
        self.loading = None;
        self.notice = None;
        self.jump = None;
        self.back = Panel::Sessions;
        self.visiting_origin = false;
    }

    pub(super) fn browser(&self) -> &Browser {
        &self.browser
    }
    pub(super) fn browser_mut(&mut self) -> &mut Browser {
        &mut self.browser
    }

    fn selected(&self) -> Option<Seq> {
        match self.browser.selected()?.id {
            Item::Event(seq) => Some(seq),
            _ => None,
        }
    }

    fn pending_page(&self) -> Option<Seq> {
        match self.loading? {
            View::Page(seq) => Some(seq),
            View::Head { page, .. } => page,
        }
    }

    /// A temporary filter may hide the event the user will return to.
    /// Keep the refreshed page around it even when there are no matches.
    fn anchor(&self) -> Option<Seq> {
        self.pending_page()
            .or_else(|| match self.browser.filter_anchor() {
                Some(Item::Event(seq)) => Some(*seq),
                _ => self.selected(),
            })
    }

    fn request(&mut self, position: &Position, seq: Seq) {
        // On a refresh retain the cursor and scroll position separately
        // from the empty loading view. A new jump supersedes both.
        let refresh = self.anchor() == Some(seq);
        let mut loading = Browser::new(Vec::new(), "Reading events…");
        loading.inherit_filter(&self.browser);
        let previous = std::mem::replace(&mut self.browser, loading);
        if self.pending_page() != Some(seq) {
            self.prior = refresh.then(|| Box::new(previous));
        }
        self.range = None;
        self.notice = None;
        let view = View::Page(seq);
        self.loading = Some(view);
        self.reads.request(position, view);
    }

    fn show(&mut self, page: Page, seq: Seq) {
        self.loading = None;
        self.range = Some((page.first, page.last));
        self.notice = page.partial.then_some("Nearby events unavailable");
        if let Some(mut prior) = self.prior.take() {
            prior.inherit_filter(&self.browser);
            self.browser = *prior;
        }
        self.browser
            .replace_at(page.rows, "No events", Some(&Item::Event(seq)));
    }

    pub(super) fn editing(&self) -> bool {
        self.jump.is_some()
    }

    /// Keep at most a u64's digits plus one overflow marker. Invalid text
    /// cannot turn into a different valid sequence or a keyboard shortcut.
    pub(super) fn edit(&mut self, event: &Event) {
        const DIGITS: usize = 20;
        let Some(value) = &mut self.jump else { return };
        let mut push = |ch: char| {
            if value.len() <= DIGITS {
                // Even a digit at the cutoff must mark overflow. A prefix
                // with leading zeroes can otherwise parse as a valid event.
                let valid = value.len() < DIGITS && ch.is_ascii_digit();
                value.push(if valid { ch } else { '!' });
            }
        };
        match event {
            Event::Paste(s) => s.chars().take(DIGITS + 1).for_each(push),
            Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                KeyCode::Backspace => {
                    value.pop();
                }
                KeyCode::Char(ch) => push(ch),
                _ => {}
            },
            _ => {}
        }
    }

    pub(super) fn key(&self, key: KeyCode) -> Option<Id> {
        if self.editing() {
            return match key {
                KeyCode::Esc => Some(Id::Journal(Control::Cancel)),
                KeyCode::Enter => Some(Id::Journal(Control::Go)),
                _ => None,
            };
        }
        Some(match key {
            KeyCode::Char(':') => Id::Journal(Control::Jump),
            KeyCode::Char('a') => Id::Journal(Control::Apply),
            KeyCode::Char('[') => Id::Journal(Control::Earlier),
            KeyCode::Char(']') => Id::Journal(Control::Later),
            KeyCode::Char('f') => Id::Journal(Control::Follow),
            KeyCode::Esc if !self.browser.filtered() && self.browser.focus() == Focus::List => {
                Id::Back
            }
            _ => return None,
        })
    }

    pub(super) fn header(
        &self,
        ui: &mut Ui<'_, '_>,
        area: Rect,
        position: &Position,
        following: bool,
    ) -> Rect {
        let [status, note, body] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .areas(area);
        let status = super::recorded::button(ui, status);
        let mode = if following { "Following" } else { "Pinned" };
        let text = format!("  N {}   H {}   {mode}", position.applied, position.head);
        ui.text(status, &text, ui.palette.accent);
        ui.tree.add(
            Id::Window,
            Node::new(Id::Journal(Control::Position), Role::Status, &text, status),
        );
        let message = if let Some(message) = self.notice {
            format!("  {message}")
        } else if let Some(view) = self.loading {
            match view {
                View::Page(seq) => format!("  Reading event {seq}…"),
                View::Head { .. } => "  Checking for new events…".into(),
            }
        } else {
            let highlight = self
                .selected()
                .map_or_else(|| "—".into(), |seq| seq.to_string());
            let window = self.range.map_or_else(String::new, |(first, last)| {
                format!("   Page {first}–{last}")
            });
            format!("  Highlight {highlight}{window}")
        };
        ui.text(note, &message, ui.palette.muted);
        ui.tree.add(
            Id::Window,
            Node::new(
                Id::Journal(Control::Highlight),
                Role::Status,
                &message,
                note,
            ),
        );
        body
    }

    pub(super) fn footer(&self, ui: &mut Ui<'_, '_>, area: Rect, following: bool) {
        let buttons = [
            (Id::Journal(Control::Jump), " : Jump ", true),
            (
                Id::Journal(Control::Apply),
                " a Apply ",
                self.selected().is_some(),
            ),
            (Id::Journal(Control::Earlier), " [ Prev", true),
            (Id::Journal(Control::Later), " ] Next", true),
            (
                Id::Journal(Control::Follow),
                if following { " f Pin  " } else { " f Follow " },
                true,
            ),
            (Id::Refresh, " r Refresh", true),
            (Id::Back, " Esc Back", true),
        ];
        let mut left = area.x;
        for (id, label, enabled) in buttons {
            let width = u16::try_from(label.len())
                .unwrap_or(area.width)
                .min(area.right() - left);
            let rect = Rect {
                x: left,
                width,
                ..area
            };
            if enabled {
                ui.button(Id::Window, id, label, rect, false);
            } else {
                ui.text(rect, label, ui.palette.muted);
            }
            left += width;
        }
    }

    pub(super) fn dialog(&self, ui: &mut Ui<'_, '_>, body: Rect) {
        let Some(value) = &self.jump else { return };
        let area = body.centered(Constraint::Length(42), Constraint::Length(6));
        let block = Block::bordered()
            .title(" Jump to event ")
            .style(ui.palette.accent);
        let inside = block.inner(area);
        ui.frame.render_widget(Clear, area);
        ui.frame.render_widget(block, area);
        ui.tree.isolate("Jump to event", area);
        let [input, hint, buttons] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas(inside);
        let label = format!(" Sequence {value}▏");
        ui.text(input, &label, ui.palette.selection);
        ui.tree.add(
            Id::Dialog,
            Node::new(Id::Journal(Control::Input), Role::TextInput, &label, input).bind(&[], true),
        );
        ui.text(hint, " Moves the highlight only", ui.palette.body);
        let [go, cancel] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)]).areas(buttons);
        ui.button(
            Id::Dialog,
            Id::Journal(Control::Go),
            " Enter Jump",
            go,
            false,
        );
        ui.button(
            Id::Dialog,
            Id::Journal(Control::Cancel),
            " Esc Cancel",
            cancel,
            false,
        );
    }
}

impl App {
    pub(super) fn attach_history(&mut self, project: ProjectId, reader: SessionReader, head: Seq) {
        self.published = None;
        self.journal.clear();
        self.resolved.clear();
        self.recorded.close();
        self.history.attach(project, reader, head);
    }

    pub(super) fn observe_head(&mut self, session: SessionId, head: Seq) {
        if self.history.observe_head(session, head) {
            self.published = None;
            self.observe_recorded_head();
            // Following advances N while a source visit or a covered
            // Journal keeps its highlight, even during a page read.
            let highlight = if self.history.following()
                && !self.journal.visiting_origin
                && !self.recorded.active()
            {
                head
            } else {
                self.journal.anchor().unwrap_or(head)
            };
            if self.panel == Panel::Journal {
                self.request_page(highlight);
            } else {
                self.journal.reads.cancel();
                if self.panel == Panel::Resolved {
                    self.open_resolved();
                }
            }
        }
    }

    pub(super) fn sync_session(&mut self) {
        if let Some(live) = &mut self.live {
            live.remember_pin(&self.history);
        }
        if let Some(opened) = self.sessions.opened() {
            if self.history.position().is_some_and(|position| {
                position.session == opened.reader.id() && position.project == opened.project
            }) {
                self.observe_head(opened.reader.id(), opened.head);
            } else {
                self.attach_history(opened.project.clone(), opened.reader.clone(), opened.head);
                if let Some(live) = &self.live {
                    live.restore_pin(&mut self.history);
                }
            }
        } else {
            self.history.clear();
            self.journal.clear();
            self.resolved.clear();
            self.recorded.close();
            if matches!(self.panel, Panel::Journal | Panel::Resolved) {
                self.panel = Panel::Sessions;
            }
        }
    }

    pub(super) fn open_journal(&mut self, at: Seq, from: Panel) {
        if !self
            .history
            .position()
            .is_some_and(|position| position.contains(at))
        {
            return;
        }
        self.panel = Panel::Journal;
        self.journal.back = from;
        self.journal.visiting_origin = false;
        self.journal.browser.clear_filter();
        self.journal.browser.act(&Id::List, Action::Focus);
        self.request_page(at);
    }

    /// Visit a layer origin without losing an underlying Journal's viewport.
    /// Keep the worker slot (and its serial) live across both transitions.
    pub(super) fn swap_journal(&mut self, mut next: Journal) -> Journal {
        self.journal.reads.cancel();
        std::mem::swap(&mut self.journal.reads, &mut next.reads);
        let saved = std::mem::replace(&mut self.journal, next);
        if self.panel != Panel::Journal {
            return saved;
        }
        // A refresh can be waiting for H with a complete page still on
        // screen. Resume it only if the layer visit didn't already advance H.
        if let Some(View::Head { seen, .. }) = self.journal.loading
            && let Some(position) = self.history.position()
        {
            if seen == position.head {
                self.refresh_journal();
            } else {
                self.request_page(self.journal.anchor().unwrap_or(position.applied));
            }
        } else if let Some(View::Page(at)) = self.journal.loading {
            self.request_page(at);
        }
        saved
    }

    pub(super) fn open_layer(&mut self, at: Seq) -> Journal {
        let from = if self.panel == Panel::Journal {
            self.journal.back
        } else {
            self.panel
        };
        let saved = self.swap_journal(Journal::default());
        self.open_journal(at, from);
        saved
    }

    pub(super) fn open_origin(&mut self, at: Seq) {
        self.open_journal(at, Panel::Resolved);
        self.journal.visiting_origin = true;
    }

    fn request_page(&mut self, at: Seq) {
        if let Some(position) = self.history.position()
            && position.contains(at)
        {
            self.journal.request(position, at);
            self.start_journal_read();
        }
    }

    fn refresh_journal(&mut self) {
        if let Some(position) = self.history.position() {
            let view = View::Head {
                seen: position.head,
                page: self.journal.pending_page(),
            };
            self.journal.loading = Some(view);
            self.journal.reads.request(position, view);
            self.start_journal_read();
        }
    }

    fn start_journal_read(&mut self) {
        if let Some((ticket, reader)) = self.journal.reads.next(&self.history) {
            self.jobs.spawn_blocking(move || {
                let result = match ticket.view {
                    View::Head { .. } => reader.head().map(Read::Head),
                    View::Page(at) => Page::read(&reader, at, ticket.position.head).map(Read::Page),
                };
                Ok(Completion::Journal(Box::new(Reply { ticket, result })))
            });
        }
    }

    pub(super) fn complete_journal(&mut self, reply: Reply) {
        let Reply { ticket, result } = reply;
        if self.journal.reads.finish(&self.history, &ticket) {
            match (ticket.view, result) {
                (View::Page(seq), Ok(Read::Page(page))) => self.journal.show(page, seq),
                (View::Head { seen, page }, Ok(Read::Head(head))) if head >= seen => {
                    self.journal.loading = page.map(View::Page);
                    if head > seen {
                        self.observe_head(ticket.position.session, head);
                    } else {
                        self.request_page(self.journal.anchor().unwrap_or(ticket.position.applied));
                    }
                }
                // Neither decoder diagnostics nor a stale projection belongs
                // under the new position. A fresh jump can still read a prefix.
                _ => {
                    self.journal.loading = None;
                    self.journal.prior = None;
                    self.journal
                        .browser
                        .replace(Vec::new(), "Events unavailable");
                    self.journal.range = None;
                    self.journal.notice = Some("Read failed · jump to an earlier event or refresh");
                }
            }
        }
        self.start_journal_read();
    }

    fn highlight(&mut self, seq: Seq) {
        if let Some((first, last)) = self.journal.range
            && (first..=last).contains(&seq)
        {
            self.journal
                .browser
                .act(&Id::Row(Item::Event(seq)), Action::Focus);
        } else {
            // An explicit jump moves to the list, even from Details.
            // A refresh leaves focus on the pane the user is reading.
            self.journal.browser.act(&Id::List, Action::Focus);
            self.request_page(seq);
        }
    }

    fn move_journal(&mut self, action: Action) {
        let Some(position) = self.history.position() else {
            return;
        };
        let browser = &mut self.journal.browser;
        if browser.filtered() {
            if let Some((first, last)) = self.journal.range {
                let target = match action {
                    Action::PageUp if first.get() > 1 => {
                        Some(first.get().saturating_sub(PAGE / 2).max(1))
                    }
                    Action::PageDown if last < position.head => {
                        Some(last.get().saturating_add(PAGE / 2).min(position.head.get()))
                    }
                    _ => None,
                };
                if let Some(seq) = target {
                    self.request_page(Seq::new(seq));
                    return;
                }
            }
            browser.act(&Id::List, action);
            return;
        }
        let step = match action {
            Action::PageDown | Action::PageUp => browser.page_size(),
            _ => 1,
        };
        let at = self
            .journal
            .pending_page()
            .or_else(|| self.journal.selected())
            .unwrap_or(position.applied);
        let target = match action {
            Action::Home => Seq::new(1),
            Action::End => position.head,
            Action::Up | Action::PageUp => Seq::new(at.get().saturating_sub(step).max(1)),
            Action::Down | Action::PageDown => {
                Seq::new(at.get().saturating_add(step)).min(position.head)
            }
            Action::Focus | Action::Activate | Action::Toggle => {
                self.journal.browser.act(&Id::List, action);
                return;
            }
        };
        self.highlight(target);
    }

    fn activate_journal(&mut self, control: Control) {
        let Some(position) = self.history.position() else {
            return;
        };
        let generation = position.generation;
        match control {
            Control::Jump => self.journal.jump = Some(String::new()),
            Control::Cancel => self.journal.jump = None,
            Control::Go => {
                let input = self.journal.jump.take().unwrap_or_default();
                if let Ok(seq) = input.parse::<Seq>()
                    && position.contains(seq)
                {
                    self.journal.browser.clear_filter();
                    self.highlight(seq);
                } else {
                    self.journal.notice = Some("Enter an event number from 1 through H");
                }
            }
            Control::Apply => {
                if let Some(seq) = self.journal.selected() {
                    self.history.apply(seq);
                }
            }
            Control::Earlier | Control::Later => {
                let number = position.applied.get();
                let target = if control == Control::Earlier {
                    Seq::new(number.saturating_sub(1))
                } else {
                    Seq::new(number.saturating_add(1))
                };
                if self.history.apply(target) {
                    self.journal.browser.clear_filter();
                    self.highlight(target);
                }
            }
            Control::Follow => {
                let head = position.head;
                self.history.toggle_follow();
                if self.history.following() {
                    self.journal.visiting_origin = false;
                    self.journal.browser.clear_filter();
                    self.highlight(head);
                }
            }
            Control::Input | Control::Position | Control::Highlight => {}
        }
        // A new pin retires the head ticket even when its row is on the
        // current page and there is no replacement page read.
        if matches!(self.journal.loading, Some(View::Head { .. }))
            && self
                .history
                .position()
                .is_some_and(|p| p.generation != generation)
        {
            self.journal.loading = None;
        }
    }

    pub(super) fn journal_action(&mut self, request: &Request) -> bool {
        self.journal.notice = None;
        match request.id {
            Id::Journal(control) => self.activate_journal(control),
            Id::List => self.move_journal(request.action),
            Id::Back if self.journal.back == Panel::Resolved => self.open_resolved(),
            Id::Back => self.panel = self.journal.back,
            Id::Refresh => self.refresh_journal(),
            _ => return false,
        }
        true
    }
}
