//! The ordered active path at N, including closed attempts and origin links (#1638).

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use ratatui::layout::{Constraint, Layout, Rect};
use verona_content::{
    block::ContentBlock,
    item::{Item as ContentItem, Role as Author},
};
use verona_core::api::SessionReader;
use verona_model::{
    entry::{CapabilityAction, ContextEntry, EntryBody},
    id::{AttemptId, EntryId, InvocationId, ObjectRef, OperationId, RevisionId, Seq},
    operation::{OperationRecord, OperationState},
    refs::SourceRef,
    state::SessionState,
};

use super::{
    Action, App, Browser, Completion, Focus, Id, Item, KeyCode, Node, Panel, Request, Role, Row,
    Ui,
    history::{EventOrigin, Position, Reads, Ticket, origins},
    safe,
};
use crate::inspect::{decoded_scope_text, labels};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Control {
    Status,
    View,
    Origin,
    Requests,
    Revision,
    Attempt,
}

#[derive(Clone, Copy)]
enum Content {
    Item(ObjectRef),
    Projection(ObjectRef),
}

#[derive(Clone, Copy)]
enum Reveal {
    LatestAnswer,
    Explicit,
}

impl Content {
    /// The immutable object must be referenced by this entry at N. Never
    /// fetch a retained result, a later operation state or a live preview.
    fn read(self, reader: &SessionReader, reveal: Reveal) -> Result<Data> {
        const MAX_BYTES: usize = 1024 * 1024;
        let (Self::Item(reference) | Self::Projection(reference)) = self;
        let object = reader.object(reference)?;
        ensure!(
            object.bytes.len() <= MAX_BYTES,
            "entry exceeds the detail limit"
        );
        Ok(Data::Text(match self {
            Self::Item(_) => {
                let item: ContentItem = serde_json::from_slice(&object.bytes)?;
                // The actor identifies a candidate without opening every
                // object. Only the stored role authorizes an automatic excerpt.
                if matches!(reveal, Reveal::LatestAnswer) && item.role != Author::Assistant {
                    return Ok(Data::Withheld);
                }
                display_blocks(&item.content)
            }
            Self::Projection(_) if matches!(reveal, Reveal::LatestAnswer) => {
                return Ok(Data::Withheld);
            }
            Self::Projection(_) => {
                let raw = std::str::from_utf8(&object.bytes)?;
                let text = if let Some(text) = decoded_scope_text(raw) {
                    text
                } else if let Ok(value) = serde_json::from_str::<bool>(raw) {
                    value.to_string()
                } else if matches!(
                    object.meta.media_type.as_str(),
                    "text/plain" | "text/plain; charset=utf-8"
                ) {
                    raw.to_owned()
                } else {
                    "Structured result · text unavailable".to_owned()
                };
                excerpt(std::iter::once(text.as_str()))
            }
        }))
    }
}

/// Bound both the number of lines and their encoded size. Keep the
/// excerpt in the detail pane only, never in labels or the filter.
fn excerpt<'a>(parts: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut lines = Vec::new();
    let mut bytes = 0;
    for line in parts.into_iter().flat_map(str::lines) {
        let shown = safe(line);
        bytes += shown.len();
        if lines.len() >= 40 || bytes > 8192 {
            lines.push("… excerpt ends here".into());
            break;
        }
        lines.push(shown);
    }
    if lines.is_empty() {
        lines.push("No text in this entry".into());
    }
    lines
}

fn display_blocks(blocks: &[ContentBlock]) -> Vec<String> {
    let mut text = Vec::new();
    for block in blocks.iter().take(64) {
        match block {
            ContentBlock::Text(body) => text.push(body.text.as_str()),
            ContentBlock::ToolResult(result) => {
                for part in result.content.iter().take(64) {
                    if let ContentBlock::Text(body) = part {
                        text.push(body.text.as_str());
                    }
                }
            }
            ContentBlock::ToolCall(_) => text.push("Tool request · arguments hidden"),
            ContentBlock::Image(_) | ContentBlock::Document(_) => text.push("Attachment"),
            ContentBlock::Reasoning(_)
            | ContentBlock::Opaque(_)
            | ContentBlock::ServerToolCall(_)
            | ContentBlock::ServerToolResult(_) => {}
        }
    }
    excerpt(text)
}

fn operation_status(state: OperationState) -> &'static str {
    match state {
        OperationState::Requested => "requested",
        OperationState::Running => "running",
        OperationState::CancellationRequested => "cancelling",
        OperationState::Cancelled => "cancelled",
        OperationState::Completed => "completed",
        OperationState::Failed => "failed",
        OperationState::Unknown => "unknown",
        OperationState::Transferred => "transferred",
    }
}

struct Link {
    origin: Option<Seq>,
    invocation: Option<InvocationId>,
    content: Option<Content>,
    metadata: Vec<String>,
}

struct Path {
    rows: Vec<Row>,
    links: BTreeMap<EntryId, Link>,
    latest: Option<EntryId>,
    revision: Option<RevisionId>,
    active: Option<AttemptId>,
}

impl Path {
    fn read(reader: &SessionReader, position: &Position) -> Result<Self> {
        let state = reader.state_at(position.applied)?;
        let path = state.context.head();
        let entries = path.map_or_else(Vec::new, verona_model::tree::Path::entries);
        let sources = origins::<EventOrigin>(
            reader,
            position.applied,
            entries.iter().map(|entry| entry.base.defined_by),
        )?;
        let active = path
            .map(verona_model::tree::Path::stack)
            .transpose()?
            .and_then(|stack| stack.top().map(|attempt| attempt.attempt_id));
        let mut operations = BTreeMap::<InvocationId, Vec<&OperationRecord>>::new();
        for record in state.operations.records() {
            if let Some(invocation) = record.origin_invocation_id {
                operations.entry(invocation).or_default().push(record);
            }
        }
        let mut result = Self {
            rows: Vec::new(),
            links: BTreeMap::new(),
            latest: None,
            revision: state.head_revision_id,
            active,
        };
        for entry in entries {
            let at = sources.get(&entry.base.defined_by).copied();
            result.push(&state, entry, at, &operations)?;
        }
        Ok(result)
    }

    fn content_label(
        &mut self,
        id: EntryId,
        link: &mut Link,
        state: &SessionState,
        source_refs: &[SourceRef],
        origin: Option<EventOrigin>,
        operations: &BTreeMap<InvocationId, Vec<&OperationRecord>>,
    ) -> &'static str {
        let call = source_refs.iter().find_map(|source| match source {
            SourceRef::Invocation { invocation_id } => Some(*invocation_id),
            _ => None,
        });
        let mut group = BTreeMap::<OperationId, &OperationRecord>::new();
        if let Some(invocation) = call {
            group.extend(
                operations
                    .get(&invocation)
                    .into_iter()
                    .flatten()
                    .map(|op| (op.id, *op)),
            );
        }
        for source in source_refs {
            if let SourceRef::Operation { operation_id } = source
                && let Some(op) = state.operations.get(*operation_id)
            {
                group.insert(op.id, op);
            }
        }
        link.invocation = call.or_else(|| group.values().find_map(|op| op.origin_invocation_id));
        if let Some(invocation) = link.invocation {
            link.metadata.push(format!("Invocation {invocation}"));
        }
        for (operation, record) in group.iter().take(16) {
            link.metadata.push(format!(
                "Operation {operation} · {}",
                operation_status(record.state)
            ));
        }
        if let Some(invocation) = call {
            if !group.is_empty() {
                return "Tool request";
            }
            // A correction to a structured response cites its invocation,
            // but the harness supplied the correction as input. A copy's
            // defining actor need not have authored the original content.
            let Some(origin) = origin else {
                return "Content";
            };
            if origin.model_invocation != Some(invocation) {
                return "Input";
            }
            self.latest = Some(id);
            "Assistant"
        } else if !group.is_empty() {
            "Tool result"
        } else {
            "Input"
        }
    }

    fn push(
        &mut self,
        state: &SessionState,
        entry: &ContextEntry,
        origin: Option<EventOrigin>,
        operations: &BTreeMap<InvocationId, Vec<&OperationRecord>>,
    ) -> Result<()> {
        let id = entry.id();
        let seq = origin.map(|at| at.seq);
        let mut link = Link {
            origin: seq,
            invocation: None,
            content: None,
            metadata: vec![
                seq.map_or_else(
                    || "Origin outside this recording".into(),
                    |seq| format!("Origin event {seq}"),
                ),
                format!("Entry {id}"),
            ],
        };
        let kind = match &entry.body {
            EntryBody::Content {
                content_ref,
                source_refs,
                origin_attempt_id,
                ..
            } => {
                link.content = Some(Content::Item(*content_ref));
                if let Some(attempt) = origin_attempt_id {
                    link.metadata.push(format!("Attempt {attempt}"));
                }
                self.content_label(
                    id,
                    &mut link,
                    state,
                    source_refs,
                    origin.filter(|_| !entry.base.is_copy()),
                    operations,
                )
            }
            EntryBody::Capability { action, .. } => match action {
                CapabilityAction::Add => "Capability added",
                CapabilityAction::Remove => "Capability removed",
            },
            EntryBody::ScopeOpen { attempt_id } => {
                link.metadata.push(format!("Attempt {attempt_id}"));
                "Scope opened"
            }
            EntryBody::ScopeSuccession {
                from_attempt_id,
                to_attempt_id,
            } => {
                link.metadata.push(format!("From {from_attempt_id}"));
                link.metadata.push(format!("To {to_attempt_id}"));
                "Scope succession"
            }
            EntryBody::ScopeResult {
                represented_attempt_id,
                outcome_id,
                projection_id,
            } => {
                let closure = state
                    .context
                    .closure(*represented_attempt_id)
                    .context("missing attempt closure")?;
                let projection = state
                    .context
                    .outcome(*outcome_id)
                    .and_then(|outcome| outcome.projections.iter().find(|p| p.id == *projection_id))
                    .context("missing scope result")?;
                link.content = projection.content_ref.map(Content::Projection);
                link.metadata.insert(
                    0,
                    format!("{} · folded attempt", labels::closure(closure.disposition)),
                );
                link.metadata
                    .push(format!("Attempt {represented_attempt_id}"));
                "Scope result"
            }
        };
        self.rows.push(Row::new(
            Item::Entry(id),
            &format!("{}  {kind}", self.rows.len() + 1),
            &link.metadata,
        ));
        self.links.insert(id, link);
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum View {
    Path,
    Detail(EntryId, Content, Reveal),
}

enum Data {
    Path(Path),
    Text(Vec<String>),
    Withheld,
}

pub(super) struct Reply {
    ticket: Ticket<View>,
    result: Result<Data>,
}

pub(super) struct Resolved {
    pub(super) requests: super::invocation::Requests,
    browser: Browser,
    prior: Option<Browser>,
    presented: bool,
    path: Option<Path>,
    at: Option<Position>,
    reads: Reads<View>,
    revealed: Option<EntryId>,
    status: &'static str,
}

impl Default for Resolved {
    fn default() -> Self {
        Self {
            requests: super::invocation::Requests::default(),
            browser: Browser::new(Vec::new(), "Open a session"),
            prior: None,
            presented: false,
            path: None,
            at: None,
            reads: Reads::default(),
            revealed: None,
            status: "Open a session",
        }
    }
}

impl Resolved {
    pub(super) fn browser(&self) -> &Browser {
        self.requests.browser.as_ref().unwrap_or(&self.browser)
    }
    pub(super) fn browser_mut(&mut self) -> &mut Browser {
        self.requests.browser.as_mut().unwrap_or(&mut self.browser)
    }

    pub(super) fn clear(&mut self) {
        self.requests.close();
        self.reads.cancel();
        self.browser = Browser::new(Vec::new(), "Open a session");
        self.path = None;
        self.prior = None;
        self.presented = false;
        self.at = None;
        self.revealed = None;
        self.status = "Open a session";
    }

    fn select(&mut self, position: &Position) {
        self.at = Some(position.clone());
        self.hide_detail();
        self.status = "Loading context…";
        let mut loading = Browser::new(Vec::new(), self.status);
        loading.inherit_filter(&self.browser);
        let previous = std::mem::replace(&mut self.browser, loading);
        // A projection can finish behind the composer or a resize warning.
        // Only preserve a selection once the user has seen a row.
        if self.path.take().is_some() && self.presented {
            self.prior = Some(previous);
        }
        self.reads.request_at_pin(position, View::Path);
    }

    fn install(&mut self, mut path: Path, position: &Position) {
        let first = self.prior.is_none();
        let latest = path.latest.filter(|_| {
            first
                && position.applied == position.head
                && !self.browser.filtered()
                && self.browser.focus() == Focus::List
        });
        if let Some(mut prior) = self.prior.take() {
            prior.inherit_filter(&self.browser);
            self.browser = prior;
        }
        self.browser.retain_predecessors(
            |id| matches!(id, Item::Entry(entry) if path.links.contains_key(entry)),
        );
        self.status = if path.rows.is_empty() {
            "Empty path"
        } else {
            "Active path"
        };
        self.browser.replace_at(
            std::mem::take(&mut path.rows),
            "Empty path",
            latest.map(Item::Entry).as_ref(),
        );
        self.path = Some(path);
        if let Some(id) = latest
            && self.selected().is_some_and(|(selected, _)| selected == id)
        {
            self.show_detail(position, Reveal::LatestAnswer);
        }
    }

    fn selected(&self) -> Option<(EntryId, &Link)> {
        let Item::Entry(id) = self.browser.selected()?.id else {
            return None;
        };
        Some((id, self.path.as_ref()?.links.get(&id)?))
    }

    fn hide_detail(&mut self) {
        if let Some(id) = self.revealed.take() {
            self.reads.cancel();
            if let Some(link) = self.path.as_ref().and_then(|p| p.links.get(&id)) {
                self.browser.detail(&Item::Entry(id), link.metadata.clone());
            }
        }
    }

    pub(super) fn selection_changed(&mut self) {
        // A filter edit temporarily hides its Esc target. Keep the excerpt
        // attached to that entry only, including a read still in flight.
        if let Some(id) = self.revealed
            && self.selected().is_none_or(|(selected, _)| selected != id)
            && self.browser.filter_anchor() != Some(&Item::Entry(id))
        {
            self.hide_detail();
        }
    }

    fn show_detail(&mut self, position: &Position, reveal: Reveal) {
        let Some((id, link)) = self.selected() else {
            return;
        };
        let Some(content) = link.content else { return };
        self.revealed = Some(id);
        self.browser
            .detail(&Item::Entry(id), vec!["Reading detail…".into()]);
        self.reads
            .request_at_pin(position, View::Detail(id, content, reveal));
    }

    fn set_text(&mut self, id: EntryId, mut text: Vec<String>) {
        if self.revealed == Some(id)
            && let Some(link) = self.path.as_ref().and_then(|p| p.links.get(&id))
        {
            text.push(String::new());
            text.extend_from_slice(&link.metadata);
            self.browser.detail(&Item::Entry(id), text);
        }
    }

    pub(super) fn key(&self, key: KeyCode) -> Option<Id> {
        if self.requests.visible() {
            return self.requests.key(key);
        }
        match key {
            KeyCode::Char('i') => Some(Id::Resolved(Control::Requests)),
            KeyCode::Char('o') => Some(Id::Resolved(Control::Origin)),
            KeyCode::Char('v') => Some(Id::Resolved(Control::View)),
            KeyCode::Enter
                if self
                    .selected()
                    .is_some_and(|(_, link)| link.content.is_some()) =>
            {
                Some(Id::Resolved(Control::View))
            }
            KeyCode::Esc if !self.browser.filtered() && self.browser.focus() == Focus::List => {
                Some(Id::Back)
            }
            _ => None,
        }
    }

    pub(super) fn header(&mut self, ui: &mut Ui<'_, '_>, area: Rect, position: &Position) -> Rect {
        if self.requests.visible() {
            return self.requests.header(ui, area, position);
        }
        let [status, revision, attempt, rest] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .areas(area);
        let revision = super::recorded::button(ui, revision);
        let mode = if position.applied == position.head {
            "At head"
        } else {
            "Historical"
        };
        let info = format!(
            "  N {}   H {}   {mode} · {}",
            position.applied, position.head, self.status
        );
        ui.text(status, &info, ui.palette.accent);
        ui.tree.add(
            Id::Window,
            Node::new(Id::Resolved(Control::Status), Role::Status, &info, status),
        );
        if let Some(path) = &self.path {
            self.presented |= self.browser.selected().is_some();
            for (id, line, label) in [
                (
                    Control::Revision,
                    revision,
                    path.revision
                        .map_or_else(|| " No revision".into(), |id| format!(" Revision {id}")),
                ),
                (
                    Control::Attempt,
                    attempt,
                    path.active.map_or_else(
                        || "  No active attempt".into(),
                        |id| format!("  Active attempt {id}"),
                    ),
                ),
            ] {
                ui.text(line, &label, ui.palette.muted);
                ui.tree.add(
                    Id::Window,
                    Node::new(Id::Resolved(id), Role::Status, &label, line),
                );
            }
        }
        rest
    }

    pub(super) fn footer(&self, ui: &mut Ui<'_, '_>, area: Rect) {
        if self.requests.visible() {
            self.requests.footer(ui, area);
            return;
        }
        let [view, origin, requests, refresh, back] = Layout::horizontal([
            Constraint::Length(13),
            Constraint::Length(10),
            Constraint::Length(13),
            Constraint::Length(10),
            Constraint::Fill(1),
        ])
        .areas(area);
        if let Some((id, link)) = self.selected() {
            if link.content.is_some() {
                let label = if self.revealed == Some(id) {
                    " v Hide text"
                } else {
                    " v View text"
                };
                ui.button(Id::Window, Id::Resolved(Control::View), label, view, false);
            }
            if link.origin.is_some() {
                ui.button(
                    Id::Window,
                    Id::Resolved(Control::Origin),
                    " o Origin",
                    origin,
                    false,
                );
            }
        }
        if self.path.is_some() {
            ui.button(
                Id::Window,
                Id::Resolved(Control::Requests),
                " i Requests",
                requests,
                false,
            );
        }
        ui.button(Id::Window, Id::Refresh, " r Reload", refresh, false);
        ui.button(Id::Window, Id::Back, " Esc Sessions", back, false);
    }
}

impl App {
    pub(super) fn resolved_selection_changed(&mut self) {
        if self.resolved.requests.visible() {
            self.sync_invocation();
        } else {
            self.resolved.selection_changed();
        }
    }

    pub(super) fn open_resolved(&mut self) {
        let Some(position) = self.history.position() else {
            return;
        };
        let returning = self.panel == Panel::Journal && self.journal.visiting_origin;
        self.panel = Panel::Resolved;
        if self
            .resolved
            .at
            .as_ref()
            .is_none_or(|at| !at.same_pin(position))
        {
            // Following can advance N while the user is typing in Requests.
            // Reload the linked request without dismissing its filter. A
            // deliberate pin change still returns to the new context.
            let reload = self.resolved.requests.visible() && self.history.following();
            if !reload {
                self.resolved.requests.close();
            }
            self.resolved.select(position);
            self.start_resolved_read();
            if reload {
                self.reload_invocations(returning);
            }
        }
    }

    fn start_resolved_read(&mut self) {
        if let Some((ticket, reader)) = self.resolved.reads.next(&self.history) {
            self.jobs.spawn_blocking(move || {
                let result = match ticket.view {
                    View::Path => Path::read(&reader, &ticket.position).map(Data::Path),
                    View::Detail(_, content, reveal) => content.read(&reader, reveal),
                };
                Ok(Completion::Resolved(Box::new(Reply { ticket, result })))
            });
        }
    }

    pub(super) fn complete_resolved(&mut self, reply: Reply) {
        let Reply { ticket, result } = reply;
        if self.resolved.reads.finish(&self.history, &ticket)
            && let Some(current) = self.history.position()
        {
            // Readers can attach object names, file paths and private
            // provider text to errors. Only show which projection failed.
            match (ticket.view, result) {
                (View::Path, Ok(Data::Path(path))) => self.resolved.install(path, current),
                (View::Detail(id, ..), Ok(Data::Text(text))) => self.resolved.set_text(id, text),
                (View::Detail(..), Ok(Data::Withheld)) => self.resolved.hide_detail(),
                (View::Detail(id, ..), _) => self
                    .resolved
                    .set_text(id, vec!["Detail unavailable".into()]),
                (View::Path, _) => {
                    self.resolved.status = "Context unavailable";
                    self.resolved
                        .browser
                        .replace(Vec::new(), self.resolved.status);
                }
            }
        }
        self.start_resolved_read();
    }

    pub(super) fn resolved_action(&mut self, request: &Request) -> bool {
        if self.resolved.requests.visible() {
            return self.invocation_action(request);
        }
        let Some(position) = self.history.position() else {
            return false;
        };
        match request.id {
            Id::Back => self.panel = Panel::Sessions,
            Id::Resolved(Control::Requests) => {
                let linked = self
                    .resolved
                    .selected()
                    .and_then(|(_, link)| link.invocation);
                self.open_invocations(linked);
            }
            Id::Refresh => {
                self.resolved.select(position);
                self.start_resolved_read();
            }
            Id::Resolved(Control::Origin) => {
                if let Some(origin) = self.resolved.selected().and_then(|(_, link)| link.origin) {
                    self.open_origin(origin);
                }
            }
            Id::Resolved(Control::View) => {
                let hide = self
                    .resolved
                    .selected()
                    .is_some_and(|(id, _)| self.resolved.revealed == Some(id));
                self.resolved.hide_detail();
                if !hide {
                    self.resolved.show_detail(position, Reveal::Explicit);
                    self.resolved.browser.act(&Id::Detail, Action::Focus);
                    self.start_resolved_read();
                }
            }
            _ => return false,
        }
        true
    }
}
