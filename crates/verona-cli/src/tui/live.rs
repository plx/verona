//! Foreground text, progress and decisions on the internal terminal host (#1643, #1644).
//!
//! The TUI lends its one writer to a turn on the CLI runtime. A watch carries
//! the latest projection, never an unbounded queue of deltas. A second job
//! wakes the ordinary input loop for a redraw. The turn returns the writer,
//! the final projection and the independently measured history position.
//!
//! Each of the two pending lists is a replacement snapshot for this writer.
//! Answers go to this turn alone. On interrupt, send the command and call
//! `Live::withdraw` to retire all decision controls until the next turn.

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use anyhow::Result;
use ratatui::{
    layout::{Constraint, Layout, Rect},
    widgets::Block,
};
use tokio::{sync::watch, task::JoinSet};
use verona_core::{api::SessionReader, r#loop::LoopStop};
use verona_model::id::{CommandId, IdGen, InvocationId, OperationId, ProjectId, SystemIdGen};
use verona_permissions::approval::ApprovalRequest;
use verona_protocol::{
    command::ClientCommandId,
    event::{Cursor, Durable, Ephemeral, ErrorKind, OutputPart, ToolCallStatus},
    wire::PendingQuestion,
};
use verona_types::BlockIndex;

use super::{
    Action, App, Completion, Event, Id, Node, Role, Ui,
    composer::{Composer, Control, document, escape},
    controls::{Anchor, Viewport},
    decisions::{Button, Dialog, Target},
    history::Position,
};
use crate::run::foreground::{Controls, Foreground, Outcome, Settlement, Update};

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
    cursor: Cursor,
    request: Option<ClientCommandId>,
    accepted: bool,
    running: bool,
    answer: Answer,
    progress: BTreeMap<OperationId, Option<f64>>,
    last_tool: Option<ToolCallStatus>,
    approvals: Vec<ApprovalRequest>,
    questions: Vec<PendingQuestion>,
    response: Option<(ClientCommandId, Result<(), ErrorKind>)>,
}

impl TurnView {
    fn new(cursor: Cursor, request: Option<ClientCommandId>) -> Self {
        Self {
            cursor,
            request,
            accepted: false,
            running: false,
            answer: Answer::default(),
            progress: BTreeMap::new(),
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
                } if self.answer.streaming == Some(invocation) => self.answer.append(index, &text),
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
                    Durable::InvocationStarted {
                        invocation, role, ..
                    } => {
                        self.running = true;
                        // The scripted host uses the main role only. Keep
                        // internal summaries and reasoning out of the surface.
                        if role.as_str() == "main" {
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
    editing: bool,
    composer: Composer,
    writer: Option<Foreground>,
    controls: Option<Controls>,
    dialog: Option<Dialog>,
    view: TurnView,
    outcome: Option<Result<Outcome>>,
    anchor: Anchor,
    viewport: Viewport,
}

pub(super) struct Delivery {
    updates: watch::Receiver<TurnView>,
    finished: Option<(Foreground, Result<Settlement>)>,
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
    pub(super) async fn attach_live(
        &mut self,
        project: ProjectId,
        writer: Foreground,
    ) -> Result<()> {
        let reader = writer.reader();
        let head = reader.offload(SessionReader::head).await?;
        self.attach_history(project, reader, head);
        self.live = Some(Live {
            editing: false,
            composer: Composer::default(),
            view: TurnView::new(writer.cursor(), None),
            writer: Some(writer),
            controls: None,
            dialog: None,
            outcome: None,
            anchor: Anchor::End,
            viewport: Viewport::default(),
        });
        Ok(())
    }

    pub(super) fn complete_live(&mut self, mut delivery: Delivery) {
        let Some(live) = &mut self.live else { return };
        let view = delivery.updates.borrow_and_update().clone();
        if live.writer.is_some() || view.request != live.view.request {
            return;
        }
        let mut head = view.cursor.last();
        // A question can expire between an edit and Ctrl-S. The next raw
        // key or click must not change or send the draft behind a decision.
        let protect = live.editing
            && live
                .dialog
                .as_ref()
                .is_some_and(|dialog| dialog.writing_answer() || !live.composer.text().is_empty());
        live.view = view;
        if let Some((writer, result)) = delivery.finished {
            live.withdraw();
            live.writer = Some(writer);
            live.outcome = Some(result.map(|settlement| {
                live.view.cursor = settlement.cursor;
                head = settlement.head;
                settlement.outcome
            }));
        } else {
            if live.controls.is_some() {
                Dialog::sync(
                    &mut live.dialog,
                    live.view.cursor.session(),
                    &live.view.approvals,
                    &live.view.questions,
                    live.view.response.as_ref(),
                );
            }
            listen(delivery.updates, &mut self.jobs);
        }
        if protect && live.dialog.is_none() {
            live.composer.paused = true;
        }
        let session = live.view.cursor.session();
        self.observe_head(session, head);
    }
}

impl Live {
    pub(super) fn editing(&self) -> bool {
        self.editing || self.dialog.is_some()
    }

    pub(super) fn input(&mut self, event: &Event) -> Option<(Id, Action)> {
        if let Some(dialog) = &mut self.dialog {
            return dialog.input(event);
        }
        self.composer
            .input(event)
            .map(|(control, action)| (Id::Live(control), action))
    }

    pub(super) fn decide(&mut self, target: &Target, button: Button, action: Action) {
        if let (Some(dialog), Some(controls)) = (&mut self.dialog, &self.controls) {
            dialog.act(target, button, action, controls);
        }
    }

    fn withdraw(&mut self) {
        self.dialog = None;
        self.controls = None;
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
            Control::Open => self.editing = true,
            Control::Browse => self.editing = false,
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
        self.view = TurnView::new(writer.cursor(), Some(id.clone()));
        self.outcome = None;
        self.anchor = Anchor::End;
        let (sender, updates) = watch::channel(self.view.clone());
        listen(updates.clone(), jobs);
        jobs.spawn(async move {
            let result = writer
                .turn(id, text, |update| {
                    sender.send_modify(|view| view.apply(update));
                })
                .await;
            Ok(Completion::Live(Some(Box::new(Delivery {
                updates,
                finished: Some((writer, result)),
            }))))
        });
    }

    fn status(&self) -> &'static str {
        match &self.outcome {
            None if self.writer.is_some() => "Editing",
            None if !self.view.accepted => "Sending",
            None if self.view.running => "Accepted · Running",
            None => "Accepted",
            Some(Ok(Outcome::Stopped(LoopStop::EndTurn))) => "Completed",
            Some(Ok(Outcome::Stopped(LoopStop::Interrupted))) => "Interrupted",
            Some(Ok(Outcome::Stopped(_))) => "Stopped",
            Some(Ok(Outcome::Rejected(_))) => "Rejected",
            Some(Ok(Outcome::Repeated)) => "Already received",
            Some(Ok(Outcome::Failed(_))) => "Failed",
            Some(Err(_)) => "Outcome unknown",
        }
    }

    pub(super) fn button(&self, ui: &mut Ui<'_, '_>, area: Rect, position: Option<&Position>) {
        let unread =
            position.is_some_and(|p| p.session == self.view.cursor.session() && p.applied < p.head);
        let label = if unread {
            format!(" l Live · Unread · {}", self.status())
        } else {
            format!(" l Live · {}", self.status())
        };
        ui.button(Id::Window, Id::Live(Control::Open), &label, area, false);
    }

    fn detail(&self) -> String {
        if !self.view.approvals.is_empty() || !self.view.questions.is_empty() {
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
        if let Some(dialog) = &mut self.dialog {
            dialog.draw(ui, area);
            return;
        }
        ui.tree.isolate("Live session", area);
        let [session, status, answer, draft] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(7),
        ])
        .areas(area);
        let name = format!("  Active session {}", self.view.cursor.session());
        ui.text(session, &name, ui.palette.bar.bold());
        ui.tree.add(
            Id::Dialog,
            Node::new(Id::Live(Control::Session), Role::Status, &name, session),
        );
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
