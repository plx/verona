//! Foreground turns on the internal terminal host (#1643, #1644, #1645).
//!
//! The TUI lends its one writer to a turn on the CLI runtime. A watch carries
//! the latest projection, never an unbounded queue of deltas. A second job
//! wakes the ordinary input loop for a redraw. The turn returns the writer,
//! the final projection and the independently measured history position.
//!
//! Each of the two pending lists is a replacement snapshot for this writer.
//! Answers go to this turn alone. On interrupt, send the command and call
//! `Live::withdraw` to retire all decision controls until the next turn.

mod quit;
#[cfg(test)]
mod tests;

use std::{collections::BTreeMap, panic::AssertUnwindSafe};

use anyhow::{Result, anyhow};
use futures::FutureExt;
use quit::Quit;
use ratatui::{
    layout::{Constraint, Layout, Rect},
    widgets::Block,
};
use tokio::{sync::watch, task::JoinSet};
use verona_core::r#loop::LoopStop;
use verona_model::id::{
    CommandId, IdGen, InvocationId, OperationId, ProjectId, Seq, SessionId, SystemIdGen,
};
use verona_permissions::approval::ApprovalRequest;
use verona_protocol::{
    command::{ClientCommandId, Control as SessionControl},
    event::{Cursor, Durable, Ephemeral, ErrorKind, OutputPart, ToolCallStatus},
    wire::PendingQuestion,
};
use verona_types::{BlockIndex, PermissionMode, RoleId};

use super::{
    Action, App, Completion, Event, Exit, Id, KeyCode, KeyEventKind, KeyModifiers, Node, Role, Ui,
    composer::{Composer, Control, document, escape},
    controls::{Anchor, Viewport},
    decisions::{Button, Dialog, Target},
    history::{History, Position},
};
use crate::run::foreground::{Controls, Foreground, Outcome, Settlement, Update, after_close};

/// One visible answer. Keep only a bounded prefix in memory, including
/// across many fragments for the same output block.
#[derive(Clone, Default)]
struct Answer {
    streaming: Option<InvocationId>,
    parts: BTreeMap<BlockIndex, String>,
    bytes: usize,
    clipped: bool,
}

impl Answer {
    fn append(&mut self, index: BlockIndex, text: &str) {
        const LIMIT: usize = 16 * 1024;
        let take = text.floor_char_boundary(LIMIT - self.bytes);
        if take != 0 && !self.clipped {
            self.parts.entry(index).or_default().push_str(&text[..take]);
            self.bytes += take;
        }
        self.clipped |= take < text.len();
    }

    fn text(&self) -> String {
        let mut text = self.parts.values().map(String::as_str).collect::<String>();
        if self.clipped {
            text.push('…');
        }
        text
    }
}

#[derive(Clone)]
struct TurnView {
    role: RoleId,
    cursor: Cursor,
    request: Option<ClientCommandId>,
    mode: Option<PermissionMode>,
    accepted: bool,
    running: bool,
    answer: Answer,
    progress: BTreeMap<OperationId, Option<f64>>,
    // Keep the first prompt that observed each unresolved external effect.
    // A successful later prompt says nothing about an earlier operation.
    uncertain: BTreeMap<OperationId, Option<ClientCommandId>>,
    last_tool: Option<ToolCallStatus>,
    approvals: Vec<ApprovalRequest>,
    questions: Vec<PendingQuestion>,
    response: Option<(ClientCommandId, Result<(), ErrorKind>)>,
}

impl TurnView {
    fn new(cursor: Cursor, request: Option<ClientCommandId>, role: RoleId) -> Self {
        Self {
            role,
            cursor,
            request,
            mode: None,
            accepted: false,
            running: false,
            answer: Answer::default(),
            progress: BTreeMap::new(),
            uncertain: BTreeMap::new(),
            last_tool: None,
            approvals: Vec::new(),
            questions: Vec::new(),
            response: None,
        }
    }

    fn apply(&mut self, update: Update) {
        match update {
            Update::Accepted(id) => self.accepted = self.request.as_ref() == Some(&id),
            Update::Approvals(list) => self.approvals = list,
            Update::Questions(list) => self.questions = list,
            Update::Answered(id, result) => self.response = Some((id, result)),
            Update::Preview(row) if row.session == self.cursor.session() => match row.event {
                Ephemeral::BlockStarted {
                    invocation,
                    index,
                    part: OutputPart::Text { text },
                }
                | Ephemeral::TextDelta {
                    invocation,
                    index,
                    text,
                } if self.answer.streaming == Some(invocation)
                    // The compaction role can also be chosen for conversation.
                    // Withhold its provisional text until the receipt tells
                    // us whether this was an internal handoff.
                    && self.role.as_str() != verona_context::compaction::ROLE =>
                {
                    self.answer.append(index, &text);
                }
                Ephemeral::ToolCallProgress {
                    operation,
                    progress,
                    ..
                } => {
                    if let Some(value) = self.progress.get_mut(&operation) {
                        *value = Some(progress);
                    }
                }
                _ => {}
            },
            Update::Committed(row)
                if row.session == self.cursor.session() && row.seq > self.cursor.last() =>
            {
                self.cursor = Cursor::after(row.session, row.seq);
                match row.event {
                    // A reviewed plan can change the mode for later calls.
                    // Only the committed control establishes the new mode.
                    Durable::ControlChanged {
                        control: SessionControl::PermissionMode { mode },
                    } => self.mode = Some(mode.into()),
                    Durable::InvocationStarted {
                        invocation, role, ..
                    } => {
                        self.running = true;
                        // Only the active conversation role contributes
                        // previews. The driver checks the stored receipt.
                        if role == self.role {
                            self.answer = Answer {
                                streaming: Some(invocation),
                                ..Answer::default()
                            };
                        }
                    }
                    Durable::InvocationFinished {
                        invocation, output, ..
                    } if self.answer.streaming == Some(invocation) => {
                        // Replace even a partial preview. Finishing clears
                        // the invocation key, so a late delta is inert.
                        self.answer = Answer::default();
                        for part in output {
                            if let OutputPart::Text { text } = part {
                                self.answer.append(BlockIndex::FIRST, &text);
                            }
                        }
                    }
                    Durable::ToolCallStarted { operation, .. } => {
                        self.progress.insert(operation, None);
                    }
                    Durable::ToolCallFinished {
                        operation, status, ..
                    } => {
                        self.progress.remove(&operation);
                        match status {
                            ToolCallStatus::Succeeded
                            | ToolCallStatus::Failed
                            | ToolCallStatus::Denied
                            | ToolCallStatus::Cancelled => {
                                self.uncertain.remove(&operation);
                            }
                            _ => {
                                self.uncertain
                                    .entry(operation)
                                    .or_insert_with(|| self.request.clone());
                            }
                        }
                        self.last_tool = Some(status);
                    }
                    _ => {}
                }
            }
            Update::Preview(_) | Update::Committed(_) => {}
        }
    }
}

pub(super) struct Live {
    project: ProjectId,
    head: Seq,
    saved_pin: Option<Seq>,
    editing: bool,
    inspector_paused: bool,
    composer: Composer,
    writer: Option<Foreground>,
    controls: Option<Controls>,
    dialog: Option<Dialog>,
    quit: Quit,
    view: TurnView,
    outcome: Option<Result<Outcome>>,
    anchor: Anchor,
    viewport: Viewport,
}

pub(super) struct Delivery {
    updates: watch::Receiver<TurnView>,
    finished: Option<(Foreground, Result<Settlement>)>,
}

pub(super) fn header(ui: &mut Ui<'_, '_>, area: Rect, session: SessionId, show_quit: bool) {
    let [label, leave] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(if show_quit { 13 } else { 0 }),
    ])
    .areas(area);
    let name = format!("  Active session {session}");
    // The session id and both captions are ASCII. Shorten the caption
    // before the quit button costs us any part of the id.
    if usize::from(label.width) < name.len() {
        ui.text(label, &format!("  Active {session}"), ui.palette.bar.bold());
    } else {
        ui.text(label, &name, ui.palette.bar.bold());
    }
    ui.tree.add(
        Id::Dialog,
        Node::new(Id::Live(Control::Session), Role::Status, &name, label),
    );
    if show_quit {
        ui.button(Id::Dialog, Id::Quit, " Ctrl-Q Quit", leave, false);
    }
}

/// At most one notification job at a time. Closing this private watch
/// is normal. The turn's own completion always carries the last value.
fn listen(mut updates: watch::Receiver<TurnView>, jobs: &mut JoinSet<Result<Completion>>) {
    jobs.spawn(async move {
        let changed = updates.changed().await.is_ok();
        Ok(Completion::Live(changed.then(|| {
            Box::new(Delivery {
                updates,
                finished: None,
            })
        })))
    });
}

impl App {
    pub(super) fn start_writer(&mut self, opened: super::host::Opened) {
        let (project, head, role) = (opened.project(), opened.head(), opened.role());
        let writer = self.host.attach(opened);
        // Resume always writes at the current head, independent of N.
        let pin = self.history.resume_pin(&project, writer.cursor().session());
        self.sessions.show_writer(
            super::sessions::Opened {
                project: project.clone(),
                reader: writer.reader(),
                head,
            },
            &mut self.jobs,
        );
        self.bind_writer(project, writer, head, role);
        if !pin.is_some_and(|seq| self.history.apply(seq)) {
            self.history.toggle_follow();
        }
        self.open_resolved();
    }

    #[cfg(test)]
    pub(super) async fn attach_live(
        &mut self,
        project: ProjectId,
        writer: Foreground,
    ) -> Result<()> {
        if self.live.is_some() {
            return after_close(
                Err(anyhow!("a foreground writer is already attached")),
                writer.close().await,
            );
        }
        let reader = writer.reader();
        let head = match reader.offload(verona_core::api::SessionReader::head).await {
            Ok(head) => head,
            Err(error) => return after_close(Err(error.into()), writer.close().await),
        };
        self.bind_writer(project, writer, head, RoleId::new("main"));
        Ok(())
    }

    fn bind_writer(&mut self, project: ProjectId, writer: Foreground, head: Seq, role: RoleId) {
        self.attach_history(project.clone(), writer.reader(), head);
        self.live = Some(Live {
            project,
            head,
            saved_pin: None,
            editing: false,
            inspector_paused: false,
            composer: Composer::default(),
            view: TurnView::new(writer.cursor(), None, role),
            writer: Some(writer),
            controls: None,
            dialog: None,
            quit: Quit::Stay,
            outcome: None,
            anchor: Anchor::End,
            viewport: Viewport::default(),
        });
    }

    pub(super) fn complete_live(&mut self, mut delivery: Delivery, draining: bool) {
        let Some(live) = &mut self.live else { return };
        let view = delivery.updates.borrow_and_update().clone();
        if live.writer.is_some() || view.request != live.view.request {
            return;
        }
        if let Some(mode) = view.mode {
            self.host.observe_mode(view.cursor.session(), mode);
        }
        let mut head = view.cursor.last();
        live.view = view;
        if let Some((writer, result)) = delivery.finished {
            live.withdraw();
            live.writer = Some(writer);
            live.outcome = Some(result.map(|settlement| {
                live.view.cursor = settlement.cursor;
                head = settlement.head;
                settlement.outcome
            }));
        } else if !draining {
            if live.controls.is_some() {
                Dialog::sync(
                    &mut live.dialog,
                    live.view.cursor.session(),
                    &live.view.approvals,
                    &live.view.questions,
                    live.view.response.as_ref(),
                );
                // Pause a covered draft when the decision opens. An
                // interrupt can withdraw it before the next update.
                if live.dialog.is_some() {
                    if live.editing && !live.composer.text().is_empty() {
                        live.composer.paused = true;
                    } else if self.preview.modal() {
                        live.inspector_paused = true;
                    }
                }
            }
            listen(delivery.updates, &mut self.jobs);
        }
        if !draining {
            let session = live.view.cursor.session();
            live.head = live.head.max(head);
            // A copied recording can retain its session ID in another project.
            if self.history.position().is_some_and(|p| live.owns(p)) {
                self.observe_head(session, head);
            }
        }
    }
}

impl Live {
    fn owns(&self, position: &Position) -> bool {
        position.project == self.project && position.session == self.view.cursor.session()
    }

    /// Keep the writer's pin while Sessions replaces its read-only reader.
    pub(super) fn remember_pin(&mut self, history: &History) {
        if let Some(position) = history.position().filter(|p| self.owns(p)) {
            self.head = self.head.max(position.head);
            self.saved_pin = (!history.following()).then_some(position.applied);
        }
    }

    pub(super) fn restore_pin(&self, history: &mut History) {
        if history.position().is_some_and(|p| self.owns(p)) {
            // A summary read can finish after the writer has already settled.
            history.observe_head(self.view.cursor.session(), self.head);
            if !self.saved_pin.is_some_and(|seq| history.apply(seq)) {
                history.toggle_follow();
            }
        }
    }

    pub(super) fn editing(&self) -> bool {
        self.editing || self.inspector_paused || self.dialog.is_some() || self.quit != Quit::Stay
    }

    pub(super) fn input(&mut self, event: &Event) -> Option<(Id, Action)> {
        if self.quit != Quit::Stay {
            return self.quit.input(event);
        }
        if matches!(event, Event::Key(k) if k.kind == KeyEventKind::Press
            && k.code == KeyCode::Char('q') && k.modifiers == KeyModifiers::CONTROL)
        {
            return Some((Id::Quit, Action::Activate));
        }
        if let Some(dialog) = &mut self.dialog {
            return dialog.input(event);
        }
        if self.inspector_paused {
            return matches!(event, Event::Key(k) if k.kind == KeyEventKind::Press
                && k.code == KeyCode::Tab && k.modifiers.is_empty())
            .then_some((Id::Live(Control::Browse), Action::Activate));
        }
        self.composer
            .input(event)
            .map(|(control, action)| (Id::Live(control), action))
    }

    pub(super) fn decide(&mut self, target: &Target, button: Button, action: Action) {
        if let (Some(dialog), Some(controls)) = (&mut self.dialog, &self.controls) {
            dialog.act(target, button, action, controls);
            // A late key from the answer field must not become an
            // inspector shortcut, such as v to reveal private text.
            if dialog.writing_answer() {
                if self.editing {
                    self.composer.paused = true;
                } else {
                    self.inspector_paused = true;
                }
            }
        }
    }

    fn withdraw(&mut self) {
        self.dialog = None;
        self.controls = None;
    }

    pub(super) fn interrupt(&mut self) -> bool {
        if let Some(controls) = self.controls.take() {
            controls.interrupt();
            self.withdraw();
        }
        self.writer.is_none()
    }

    pub(super) fn request_quit(&mut self) -> bool {
        if self.writer.is_some() {
            return false;
        }
        if self.quit == Quit::Stay {
            self.quit = Quit::Confirm;
        }
        true
    }

    pub(super) fn leaving(&self) -> bool {
        self.quit == Quit::Waiting && self.writer.is_some()
    }

    pub(super) async fn close(self, result: Result<Exit>) -> Result<Exit> {
        fn failure(result: Result<Exit>, message: &'static str) -> Result<Exit> {
            Err(match result {
                Ok(_) => anyhow!("{message}"),
                Err(error) => error.context(message),
            })
        }
        let Some(writer) = self.writer else {
            return failure(result, "foreground worker did not return its writer");
        };
        let mut result = result;
        if matches!(self.outcome, Some(Err(_))) {
            // A read or submission error can contain paths or model text.
            result = failure(result, "foreground outcome unknown, check the journal");
        }
        if !self.view.uncertain.is_empty() {
            // Active quit and signals can hide the final status line.
            result = failure(result, "external tool outcome unknown, check its effects");
        }
        after_close(result, writer.close().await)
    }

    fn enabled(&self) -> bool {
        // A failed read can leave the writer's outcome uncertain. Keep
        // the original error for teardown and do not offer another send.
        self.writer.is_some() && !matches!(self.outcome, Some(Err(_)))
    }

    pub(super) fn act(
        &mut self,
        control: Control,
        action: Action,
        jobs: &mut JoinSet<Result<Completion>>,
    ) {
        match control {
            Control::Stay => self.quit = Quit::Stay,
            Control::StopAndQuit => {
                self.quit = Quit::Waiting;
                self.interrupt();
            }
            Control::Open => self.editing = true,
            Control::Browse => {
                self.inspector_paused = false;
                self.editing = false;
            }
            Control::Cancel => {
                self.composer = Composer::default();
                self.editing = false;
            }
            Control::Output => self.viewport.scroll(&mut self.anchor, action),
            Control::Send if self.enabled() && self.composer.ready() => self.start(jobs),
            Control::Draft => self.composer.paused = false,
            Control::Session | Control::Send => {}
        }
    }

    fn start(&mut self, jobs: &mut JoinSet<Result<Completion>>) {
        let Some(mut writer) = self.writer.take() else {
            return;
        };
        let text = self.composer.take();
        self.controls = Some(writer.controls());
        let id = ClientCommandId::new(format!("tui/{}", SystemIdGen.next_id::<CommandId>()));
        let uncertain = std::mem::take(&mut self.view.uncertain);
        self.view = TurnView::new(writer.cursor(), Some(id.clone()), self.view.role.clone());
        self.view.uncertain = uncertain;
        self.outcome = None;
        self.anchor = Anchor::End;
        let (sender, updates) = watch::channel(self.view.clone());
        listen(updates.clone(), jobs);
        jobs.spawn(async move {
            let turn = writer.turn(id, text, |update| {
                sender.send_modify(|view| view.apply(update));
            });
            let result = match AssertUnwindSafe(turn).catch_unwind().await {
                Ok(result) => result,
                // Return the writer for suspension, never the panic payload.
                Err(_) => Err(anyhow!("foreground worker panicked")),
            };
            Ok(Completion::Live(Some(Box::new(Delivery {
                updates,
                finished: Some((writer, result)),
            }))))
        });
    }

    fn status(&self) -> &'static str {
        match &self.outcome {
            None if self.writer.is_some() => "Editing",
            None if self.controls.is_none() && !self.view.accepted => "Stopping after acceptance",
            None if self.controls.is_none() => "Interrupting",
            None if !self.view.accepted => "Sending",
            None if self.view.running => "Accepted · Running",
            None => "Accepted",
            Some(Ok(Outcome::Stopped(LoopStop::EndTurn))) => "Completed",
            Some(Ok(Outcome::Stopped(LoopStop::Interrupted))) => "Interrupted",
            Some(Ok(Outcome::Stopped(LoopStop::BudgetLimit(_)))) => "Budget limit",
            Some(Ok(Outcome::Stopped(LoopStop::IterationLimit))) => "Iteration limit",
            Some(Ok(Outcome::Stopped(LoopStop::Stopped(_)))) => "Provider stopped",
            Some(Ok(Outcome::Rejected(_))) => "Rejected",
            Some(Ok(Outcome::Repeated)) => "Already received",
            Some(Ok(Outcome::Failed(_))) => "Failed",
            Some(Err(_)) => "Outcome unknown",
        }
    }

    pub(super) fn button(&self, ui: &mut Ui<'_, '_>, area: Rect, position: Option<&Position>) {
        let location = match position {
            Some(p) if !self.owns(p) => "Live elsewhere",
            Some(p) if p.applied < p.head => "Live · Unread",
            _ => "Live",
        };
        let label = format!(" l {location} · {}", self.status());
        ui.button(Id::Window, Id::Live(Control::Open), &label, area, false);
    }

    fn detail(&self) -> String {
        if !self.view.uncertain.is_empty() {
            if self
                .view
                .uncertain
                .values()
                .all(|id| *id != self.view.request)
            {
                return " · Earlier tool outcome unknown".into();
            }
            return " · Tool outcome unknown".into();
        }
        if self.controls.is_some()
            && (!self.view.approvals.is_empty() || !self.view.questions.is_empty())
        {
            return " · Decision pending".into();
        }
        if let Some(progress) = self.view.progress.values().flatten().next() {
            return format!(" · Tool progress {progress}");
        }
        match self.view.last_tool {
            Some(ToolCallStatus::Succeeded) => " · Tool succeeded",
            Some(ToolCallStatus::Failed) => " · Tool failed",
            Some(ToolCallStatus::Denied) => " · Tool denied",
            Some(ToolCallStatus::Cancelled) => " · Tool cancelled",
            Some(_) => " · Tool outcome unknown",
            None => "",
        }
        .into()
    }

    pub(super) fn draw(&mut self, ui: &mut Ui<'_, '_>, area: Rect) {
        if self.quit != Quit::Stay {
            self.quit
                .draw(ui, area, self.view.cursor.session(), self.writer.is_none());
            return;
        }
        if let Some(dialog) = &mut self.dialog {
            dialog.draw(ui, area);
            return;
        }
        ui.tree.isolate("Live session", area);
        if self.inspector_paused {
            let [name, _, back, _] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Fill(1),
                Constraint::Length(1),
                Constraint::Fill(1),
            ])
            .areas(area);
            header(ui, name, self.view.cursor.session(), true);
            ui.button(
                Id::Dialog,
                Id::Live(Control::Browse),
                "  Decision closed · Tab to return to the inspector",
                back,
                true,
            );
            return;
        }
        let [session, status, answer, draft] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(7),
        ])
        .areas(area);
        header(ui, session, self.view.cursor.session(), true);
        let accepted = if self.view.accepted && self.outcome.is_some() {
            "Accepted · "
        } else {
            ""
        };
        let state = format!("  {accepted}{}{}", self.status(), self.detail());
        ui.text(status, &state, ui.palette.accent);
        ui.tree.add(
            Id::Dialog,
            Node::new(Id::Status, Role::Status, &state, status),
        );
        let title = if self.view.answer.streaming.is_some() {
            " Provisional "
        } else if self.view.answer.bytes > 0 {
            " Recorded "
        } else {
            " Response "
        };
        let border = Block::bordered()
            .title(title)
            .title_bottom(" PgUp / PgDn · Click for latest ")
            .style(ui.palette.muted);
        let inside = border.inner(answer);
        ui.frame.render_widget(border, answer);
        let text = escape(&self.view.answer.text());
        document(ui, inside, &text, self.anchor, &mut self.viewport);
        ui.tree.add(
            Id::Dialog,
            Node::new(
                Id::Live(Control::Output),
                Role::Document,
                &format!("{title}{text}"),
                inside,
            )
            .bind(
                &[
                    Action::End,
                    Action::Up,
                    Action::Down,
                    Action::PageUp,
                    Action::PageDown,
                ],
                false,
            ),
        );
        self.composer.draw(ui, draft, self.enabled());
    }
}
