//! Frozen requests linked from the active path, including folded work (#1641).
//!
//! Project only identities and dispatch evidence into the list. The private
//! text action reads a single display page from the frozen bytes. No request,
//! source map or raw read error is retained by the controls.

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use anyhow::{Result, ensure};
use ratatui::layout::{Constraint, Layout, Rect};
use verona_core::{
    api::{FrozenInvocation, SessionReader},
    prepare::FrozenModelConfig,
};
use verona_model::{
    id::{InvocationId, RevisionId, Seq},
    invocation::DispatchStatus,
    refs::SourceRef,
};
use verona_types::escape::Escaped;

use super::{
    Action, App, Browser, Completion, Focus, Id, Item, KeyCode, Node, Panel, Request, Role, Row,
    Ui,
    history::{Position, Reads, Ticket, origins},
    safe,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Control {
    Status,
    Evidence,
    Revision,
    Reveal,
    Origin,
    Previous,
    Next,
}

fn stage(status: DispatchStatus) -> &'static str {
    match status {
        DispatchStatus::Prepared => "Prepared",
        DispatchStatus::DispatchIntended => "Dispatch intended",
        DispatchStatus::DispatchAttempted => "Dispatch attempted",
        DispatchStatus::Acknowledged => "Dispatched · acknowledged",
        DispatchStatus::Responded => "Completed",
        DispatchStatus::Failed => "Failed",
        DispatchStatus::Unknown => "Unknown",
    }
}

/// Never print external locators, open-set values or pointers from the map.
fn source_label(source: &SourceRef) -> String {
    match source {
        // A copy can refer to its predecessor's journal.
        SourceRef::Entry { entry } => {
            format!("Entry {} · session {}", entry.entry_id, entry.session_id)
        }
        SourceRef::Event { event } => {
            format!("Event {} · session {}", event.event_id, event.session_id)
        }
        SourceRef::Operation { operation_id } => format!("Operation {operation_id}"),
        SourceRef::Message { message_id } => format!("Message {message_id}"),
        SourceRef::Invocation { invocation_id } => format!("Invocation {invocation_id}"),
        SourceRef::Session { session_id } => format!("Session {session_id}"),
        SourceRef::Object { object } => format!("Object {object}"),
        SourceRef::External { .. } => "External source · location hidden".into(),
        SourceRef::Unknown(_) => "Unknown source".into(),
    }
}

struct Index {
    browser: Browser,
    origins: BTreeMap<RevisionId, Seq>,
}

impl Index {
    fn read(reader: &SessionReader, at: Seq, linked: Option<InvocationId>) -> Result<Self> {
        let state = reader.state_at(at)?;
        let mut records: Vec<_> = state.invocations.records().collect();
        // BTreeMap iteration is by id. Time comes from the recorded
        // preparation boundary, even for IDs from another generator.
        records.sort_by_key(|record| record.input.observed_through_seq);
        let revisions: BTreeMap<_, _> = records
            .iter()
            .filter_map(|record| {
                let id = record.input.context_revision_id;
                state.context.revision(id).map(|r| (id, r.defined_by))
            })
            .collect();
        let events = origins(reader, at, revisions.values().copied())?;
        let origins = revisions
            .into_iter()
            .filter_map(|(id, event)| events.get(&event).map(|&seq| (id, seq)))
            .collect();
        let mut rows = Vec::new();
        for record in &records {
            let id = record.invocation_id();
            rows.push(Row::new(
                Item::Invocation(id),
                &format!("{}  {}  ·  {id}", rows.len() + 1, stage(record.status)),
                ["Reading request…"],
            ));
        }
        // A missing link is distinct from "no link". Never substitute the
        // latest invocation for a particular absent one.
        if let Some(id) = linked
            && state.invocations.get(id).is_none()
        {
            rows.push(Row::new(
                Item::Invocation(id),
                &format!("Missing · {id}"),
                ["Checking link…"],
            ));
        }
        let mut browser = Browser::new(rows, "No requests at N");
        if let Some(id) = linked {
            browser.act(&Id::Row(Item::Invocation(id)), Action::Focus);
        } else {
            browser.act(&Id::List, Action::End);
        }
        Ok(Self { browser, origins })
    }
}

struct Summary {
    evidence: String,
    revision: RevisionId,
    lines: Vec<String>,
    pages: usize,
}

impl Summary {
    fn project(reader: &SessionReader, frozen: &FrozenInvocation) -> Self {
        const SOURCES: usize = 12;
        let record = &frozen.record;
        let input = &record.input;
        let receipt = if record.model_received() {
            "receipt confirmed"
        } else {
            "receipt unconfirmed"
        };
        let evidence = format!("{} · {receipt}", stage(record.status));
        let model = || -> Result<_> {
            let stored = reader.object(input.model_config_ref)?;
            let frozen: FrozenModelConfig = serde_json::from_slice(&stored.bytes)?;
            Ok(frozen.config.model)
        };
        // A broken settings object can contain private values. Retain the
        // independent dispatch facts, and mark only the model unavailable.
        let model = model().map_or_else(
            |_| "Model unavailable".to_owned(),
            |id| format!("Model {}", safe(id.as_str())),
        );
        let mut lines = vec![
            model,
            format!("Prepared through event {}", input.observed_through_seq),
            format!("Recorded request · {} bytes", frozen.request.len()),
            format!("Sources · {}", input.included_source_refs.len()),
        ];
        lines.extend(
            input
                .included_source_refs
                .iter()
                .take(SOURCES)
                .map(source_label),
        );
        if input.included_source_refs.len() > SOURCES {
            lines.push("… remaining sources omitted".into());
        }
        Self {
            evidence,
            revision: input.context_revision_id,
            lines,
            pages: frozen.request.len().div_ceil(PAGE_BYTES),
        }
    }
}

const PAGE_BYTES: usize = 4096;

/// Place the final page at the end, where a provider typically puts recent
/// conversation. Round both ends down to the same UTF-8 boundaries so no
/// character is lost or duplicated. Do not parse or reserialize JSON.
fn private_page(request: &[u8], page: usize) -> Result<Vec<String>> {
    let pages = request.len().div_ceil(PAGE_BYTES);
    ensure!(page < pages, "request page out of range");
    let Ok(text) = std::str::from_utf8(request) else {
        // Binary request bodies have no safe text representation.
        return Ok(vec!["Non-UTF-8 request · text unavailable".into()]);
    };
    let end = text.len() - (pages - page - 1) * PAGE_BYTES;
    let start = end.saturating_sub(PAGE_BYTES);
    let text = &text[text.floor_char_boundary(start)..text.floor_char_boundary(end)];
    let escaped = Escaped::line(text).to_string();
    let mut remaining = escaped.as_str();
    let mut lines = Vec::new();
    while !remaining.is_empty() {
        let (line, rest) = remaining.split_at(remaining.floor_char_boundary(1024));
        lines.push(line.to_owned());
        remaining = rest;
    }
    Ok(lines)
}

#[derive(Clone, Copy)]
enum View {
    Index(Option<InvocationId>),
    Summary(InvocationId),
    Text(InvocationId, usize),
}

enum Data {
    Index(Box<Index>),
    Summary(Summary),
    Text(Vec<String>),
    Missing,
}

impl View {
    fn read(self, reader: &SessionReader, at: Seq) -> Result<Data> {
        match self {
            Self::Index(link) => Index::read(reader, at, link).map(Box::new).map(Data::Index),
            Self::Summary(id) => Ok(match reader.invocation_at(id, at)? {
                Some(frozen) => Data::Summary(Summary::project(reader, &frozen)),
                None => Data::Missing,
            }),
            Self::Text(id, page) => match reader.invocation_at(id, at)? {
                Some(frozen) => private_page(&frozen.request, page).map(Data::Text),
                None => Ok(Data::Missing),
            },
        }
    }
}

pub(super) struct Reply {
    ticket: Ticket<View>,
    result: Result<Data>,
}

#[derive(Default)]
pub(super) struct Requests {
    pub(super) browser: Option<Browser>,
    reads: Reads<View>,
    origins: BTreeMap<RevisionId, Seq>,
    loading_link: Option<InvocationId>,
    restore_link: bool,
    selected: Option<InvocationId>,
    summary: Option<Summary>,
    private: Option<usize>,
    status: &'static str,
}

impl Requests {
    pub(super) fn visible(&self) -> bool {
        self.browser.is_some()
    }

    pub(super) fn close(&mut self) {
        self.reads.cancel();
        self.browser = None;
        self.origins.clear();
        self.loading_link = None;
        self.restore_link = false;
        self.selected = None;
        self.summary = None;
        self.private = None;
    }

    fn selection(&self) -> Option<InvocationId> {
        let Item::Invocation(id) = self.browser.as_ref()?.selected()?.id else {
            return None;
        };
        Some(id)
    }

    fn origin(&self) -> Option<Seq> {
        self.origins.get(&self.summary.as_ref()?.revision).copied()
    }

    fn detail(&mut self, lines: Vec<String>) {
        if let Some(browser) = &mut self.browser
            && let Some(id) = self.selected
        {
            browser.detail(&Item::Invocation(id), lines);
        }
    }

    fn hide(&mut self) {
        if self.private.take().is_some() {
            self.reads.cancel();
            if let Some(summary) = &self.summary {
                self.detail(summary.lines.clone());
            }
        }
    }

    fn select(&mut self, position: &Position) {
        let selected = self.selection();
        if selected == self.selected {
            return;
        }
        self.hide();
        self.reads.cancel();
        self.selected = selected;
        self.summary = None;
        if let Some(id) = selected {
            self.status = "Reading request…";
            self.detail(vec![self.status.into()]);
            self.reads.request_at_pin(position, View::Summary(id));
        } else {
            self.status = "No selection";
        }
    }

    fn reveal(&mut self, position: &Position, page: usize) {
        if let Some(id) = self.selected
            && self.summary.as_ref().is_some_and(|s| page < s.pages)
        {
            self.private = Some(page);
            self.detail(vec!["Reading stored text…".into()]);
            self.reads.request_at_pin(position, View::Text(id, page));
            if let Some(browser) = &mut self.browser {
                browser.act(&Id::Detail, Action::Focus);
            }
        }
    }

    fn install(&mut self, reply: Reply) {
        // Object and journal errors can reveal private content and paths.
        // Surface the affected read, keeping absence distinct from failure.
        match reply.result {
            Ok(Data::Index(mut index)) => {
                self.status = if index.browser.selected().is_some() {
                    "No selection"
                } else {
                    "No requests at N"
                };
                if let Some(loading) = &self.browser {
                    index.browser.inherit_filter(loading);
                    // A status filter can start matching a different request
                    // during a revision visit. Return to the original id.
                    if self.restore_link
                        && let Some(id) = self.loading_link
                        && index
                            .browser
                            .selected()
                            .is_none_or(|row| row.id != Item::Invocation(id))
                    {
                        let action = if loading.focus() == Focus::Detail {
                            Action::Activate
                        } else {
                            Action::Focus
                        };
                        index.browser.clear_filter();
                        index.browser.act(&Id::Row(Item::Invocation(id)), action);
                    }
                }
                self.loading_link = None;
                self.restore_link = false;
                self.origins = index.origins;
                self.browser = Some(index.browser);
                self.select(&reply.ticket.position);
            }
            Ok(Data::Summary(summary)) => {
                self.detail(summary.lines.clone());
                self.summary = Some(summary);
            }
            Ok(Data::Text(mut lines)) => {
                lines.insert(0, "Stored input · controls escaped".into());
                self.detail(lines);
            }
            Ok(Data::Missing) => self.unavailable("Request absent at N"),
            Err(_) => match reply.ticket.view {
                View::Index(_) => {
                    self.status = "Request list unavailable";
                    if let Some(browser) = &mut self.browser {
                        browser.replace(Vec::new(), self.status);
                    }
                }
                View::Summary(_) => self.unavailable("Request unreadable"),
                View::Text(_, _) => self.detail(vec!["Stored text unavailable".into()]),
            },
        }
    }

    fn unavailable(&mut self, message: &'static str) {
        self.status = message;
        self.summary = None;
        self.private = None;
        self.detail(vec![message.into()]);
    }

    pub(super) fn key(&self, key: KeyCode) -> Option<Id> {
        let browser = self.browser.as_ref()?;
        match key {
            KeyCode::Char('v') => Some(Id::Invocation(Control::Reveal)),
            KeyCode::Char('o') => Some(Id::Invocation(Control::Origin)),
            KeyCode::Char('[') => Some(Id::Invocation(Control::Previous)),
            KeyCode::Char(']') => Some(Id::Invocation(Control::Next)),
            KeyCode::Esc if self.private.is_some() => Some(Id::Invocation(Control::Reveal)),
            KeyCode::Esc if !browser.filtered() && browser.focus() == Focus::List => Some(Id::Back),
            _ => None,
        }
    }

    pub(super) fn header(&self, ui: &mut Ui<'_, '_>, area: Rect, position: &Position) -> Rect {
        let [status, evidence, revision, body] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .areas(area);
        let title = match (&self.summary, self.private) {
            (Some(summary), Some(page)) => {
                format!("Private input · page {}/{}", page + 1, summary.pages)
            }
            _ => "Recorded requests".into(),
        };
        let mut line = |id: Control, at, label: &str| {
            ui.text(at, label, ui.palette.accent);
            ui.tree.add(
                Id::Window,
                Node::new(Id::Invocation(id), Role::Status, label, at),
            );
        };
        line(
            Control::Status,
            status,
            &format!("  N {}   H {}   {title}", position.applied, position.head),
        );
        if let Some(summary) = &self.summary {
            line(
                Control::Evidence,
                evidence,
                &format!("  {}", summary.evidence),
            );
            line(
                Control::Revision,
                revision,
                &format!("  Revision {}", summary.revision),
            );
        } else {
            line(Control::Evidence, evidence, &format!("  {}", self.status));
        }
        body
    }

    pub(super) fn footer(&self, ui: &mut Ui<'_, '_>, area: Rect) {
        let [reveal, previous, next, origin, refresh, back] = Layout::horizontal([
            Constraint::Length(17),
            Constraint::Length(5),
            Constraint::Length(5),
            Constraint::Length(12),
            Constraint::Length(10),
            Constraint::Fill(1),
        ])
        .areas(area);
        if let Some(summary) = &self.summary {
            if summary.pages > 0 {
                let label = if self.private.is_some() {
                    " v Hide input"
                } else {
                    " v Private input"
                };
                ui.button(
                    Id::Window,
                    Id::Invocation(Control::Reveal),
                    label,
                    reveal,
                    false,
                );
            }
            if let Some(page) = self.private {
                if page > 0 {
                    ui.button(
                        Id::Window,
                        Id::Invocation(Control::Previous),
                        " [ ←",
                        previous,
                        false,
                    );
                }
                if page + 1 < summary.pages {
                    ui.button(
                        Id::Window,
                        Id::Invocation(Control::Next),
                        " ] →",
                        next,
                        false,
                    );
                }
            }
            if self.origin().is_some() {
                ui.button(
                    Id::Window,
                    Id::Invocation(Control::Origin),
                    " o Revision",
                    origin,
                    false,
                );
            }
        }
        ui.button(Id::Window, Id::Refresh, " r Reload", refresh, false);
        ui.button(Id::Window, Id::Back, " Esc Back", back, false);
    }
}

impl App {
    pub(super) fn open_invocations(&mut self, linked: Option<InvocationId>) {
        let Some(position) = self.history.position() else {
            return;
        };
        let requests = &mut self.resolved.requests;
        let previous = requests.browser.take();
        requests.close();
        requests.status = "Loading requests…";
        let mut loading = Browser::new(Vec::new(), requests.status);
        if let Some(previous) = previous {
            loading.inherit_filter(&previous);
        }
        requests.browser = Some(loading);
        requests.loading_link = linked;
        requests.reads.request_at_pin(position, View::Index(linked));
        self.start_invocation_read();
    }

    pub(super) fn reload_invocations(&mut self, returning: bool) {
        let requests = &self.resolved.requests;
        // Rebuild the unfiltered selection first. Replaying the temporary
        // query can then hide it without handing Esc to a newer request.
        let linked = match requests.browser.as_ref().and_then(Browser::filter_anchor) {
            Some(Item::Invocation(id)) => Some(*id),
            _ => requests.selected.or(requests.loading_link),
        };
        // Another append can supersede the return read before it finishes.
        let restore_link = returning || requests.restore_link;
        self.open_invocations(linked);
        self.resolved.requests.restore_link = restore_link;
    }

    pub(super) fn sync_invocation(&mut self) {
        if let Some(position) = self.history.position() {
            self.resolved.requests.select(position);
            self.start_invocation_read();
        }
    }

    fn start_invocation_read(&mut self) {
        if let Some((ticket, reader)) = self.resolved.requests.reads.next(&self.history) {
            self.jobs.spawn_blocking(move || {
                let result = ticket.view.read(&reader, ticket.position.applied);
                Ok(Completion::Invocation(Box::new(Reply { ticket, result })))
            });
        }
    }

    pub(super) fn complete_invocation(&mut self, reply: Reply) {
        let requests = &mut self.resolved.requests;
        if requests.reads.finish(&self.history, &reply.ticket) {
            requests.install(reply);
        }
        self.start_invocation_read();
    }

    pub(super) fn invocation_action(&mut self, request: &Request) -> bool {
        let Some(position) = self.history.position() else {
            return false;
        };
        let requests = &mut self.resolved.requests;
        match request.id {
            Id::Back | Id::Tab(Panel::Resolved) => requests.close(),
            Id::Refresh => self.reload_invocations(false),
            Id::Invocation(Control::Origin) => {
                requests.hide();
                if let Some(seq) = requests.origin() {
                    self.open_origin(seq);
                }
            }
            Id::Invocation(Control::Reveal) => {
                if requests.private.is_some() {
                    requests.hide();
                } else if let Some(page) = requests
                    .summary
                    .as_ref()
                    .and_then(|s| s.pages.checked_sub(1))
                {
                    requests.reveal(position, page);
                }
            }
            Id::Invocation(Control::Previous) => {
                if let Some(page) = requests.private.and_then(|p| p.checked_sub(1)) {
                    requests.reveal(position, page);
                }
            }
            Id::Invocation(Control::Next) => {
                if let Some(page) = requests.private {
                    requests.reveal(position, page + 1);
                }
            }
            Id::Tab(_) | Id::Filter => {
                if request.id == Id::Filter {
                    // A fresh edit during the read takes precedence.
                    requests.restore_link = false;
                }
                requests.hide();
                return false;
            }
            _ => return false,
        }
        self.start_invocation_read();
        true
    }
}
