//! Decisions belong to the visible writer request, never a history row (#1644).
//!
//! The modal retains its own editor only while the same request remains in
//! the replacement snapshots. It covers the entire semantic tree and leaves
//! the underlying browser or draft untouched.

use ratatui::{
    layout::{Constraint, Layout, Rect},
    widgets::Block,
};
use verona_model::id::{OperationId, SessionId};
use verona_permissions::approval::ApprovalRequest;
use verona_protocol::{
    command::{ApprovalAnswer, ClientCommandId, Command, QuestionAnswer},
    event::{ApprovalId, ErrorKind},
    wire::PendingQuestion,
};
use verona_types::escape::Escaped;

use super::{
    Action, Event, Id, KeyCode, KeyEventKind, KeyModifiers, Node, Role, Ui,
    composer::{Composer, Control, document},
    controls::{Anchor, Viewport},
    semantic::NAVIGATION,
};
use crate::run::foreground::Controls;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Target {
    Approval(SessionId, ApprovalId),
    Question(SessionId, OperationId),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Button {
    Details,
    Confirm,
    AllowOnce,
    Deny,
    Option(u8),
    Write,
    Field,
    Send,
    Back,
}

enum Request {
    Approval(Box<ApprovalRequest>),
    Question(PendingQuestion),
}

pub(super) struct Dialog {
    session: SessionId,
    request: Request,
    editor: Option<Composer>,
    shortcuts: bool,
    choice: Option<Button>,
    waiting: Option<ClientCommandId>,
    rejection: Option<ErrorKind>,
    anchor: Anchor,
    viewport: Viewport,
}

impl Dialog {
    /// Keep the visible request while it is still pending, even if another
    /// arrives first in the list. A changed request resets the entire form.
    pub(super) fn sync(
        current: &mut Option<Self>,
        session: SessionId,
        approvals: &[ApprovalRequest],
        questions: &[PendingQuestion],
        response: Option<&(ClientCommandId, Result<(), ErrorKind>)>,
    ) {
        let unchanged = current.as_ref().is_some_and(|dialog| {
            dialog.session == session
                && match &dialog.request {
                    Request::Approval(approval) => approvals.contains(approval),
                    Request::Question(question) => questions.contains(question),
                }
        });
        if !unchanged {
            let request = approvals
                .first()
                .cloned()
                .map(|a| Request::Approval(Box::new(a)))
                .or_else(|| questions.first().cloned().map(Request::Question));
            *current = request.map(|request| Self {
                session,
                request,
                editor: None,
                shortcuts: false,
                choice: None,
                waiting: None,
                rejection: None,
                anchor: Anchor::default(),
                viewport: Viewport::default(),
            });
        }
        if let Some(dialog) = current
            && let Some((id, Err(kind))) = response
            && dialog.waiting.as_ref() == Some(id)
        {
            dialog.waiting = None;
            dialog.rejection = Some(*kind);
        }
        // Success keeps the controls inert until a snapshot withdraws them.
    }

    pub(super) fn writing_answer(&self) -> bool {
        self.editor.is_some() && self.waiting.is_none()
    }

    fn target(&self) -> Target {
        match &self.request {
            Request::Approval(a) => Target::Approval(self.session, a.id.clone()),
            Request::Question(q) => Target::Question(self.session, q.operation),
        }
    }

    fn id(&self, button: Button) -> Id {
        Id::Decision(self.target(), button)
    }

    /// No affirmative default. Neither Enter nor paste can select an option.
    pub(super) fn input(&mut self, event: &Event) -> Option<(Id, Action)> {
        if self.waiting.is_some() {
            return None;
        }
        // Typing can change the text that a pointer selection would submit.
        self.choice = None;
        let button = if let Some(editor) = &mut self.editor {
            match editor.input(event)? {
                (Control::Send, _) => Button::Send,
                (Control::Cancel | Control::Browse, _) => Button::Back,
                (Control::Output, action) => return Some((self.id(Button::Details), action)),
                _ => return None,
            }
        } else {
            let Event::Key(key) = event else { return None };
            if key.kind != KeyEventKind::Press {
                return None;
            }
            match (key.modifiers, key.code) {
                // Raw keys have no frame ID. A digit typed into the covered
                // editor, or a repeated approval key, cannot answer a new ID.
                (KeyModifiers::NONE, KeyCode::Tab) => {
                    self.shortcuts = true;
                    return None;
                }
                (_, KeyCode::Char(_)) if !self.shortcuts => return None,
                (KeyModifiers::CONTROL, KeyCode::Char('y')) => Button::AllowOnce,
                (KeyModifiers::CONTROL, KeyCode::Char('n')) => Button::Deny,
                (KeyModifiers::NONE, KeyCode::Char('1')) => Button::Option(1),
                (KeyModifiers::NONE, KeyCode::Char('2')) => Button::Option(2),
                (KeyModifiers::NONE, KeyCode::Char('3')) => Button::Option(3),
                (KeyModifiers::NONE, KeyCode::Char('4')) => Button::Option(4),
                (KeyModifiers::NONE, KeyCode::Char('t')) => Button::Write,
                (_, KeyCode::PageUp) => return Some((self.id(Button::Details), Action::PageUp)),
                (_, KeyCode::PageDown) => {
                    return Some((self.id(Button::Details), Action::PageDown));
                }
                (_, KeyCode::Up) => return Some((self.id(Button::Details), Action::Up)),
                (_, KeyCode::Down) => return Some((self.id(Button::Details), Action::Down)),
                _ => return None,
            }
        };
        Some((self.id(button), Action::Activate))
    }

    pub(super) fn act(
        &mut self,
        target: &Target,
        button: Button,
        action: Action,
        controls: &Controls,
    ) {
        if *target != self.target() || self.waiting.is_some() {
            return;
        }
        if action == Action::Focus {
            self.choice = match button {
                Button::Details | Button::Field => None,
                _ => Some(button),
            };
            return;
        }
        if button == Button::Details {
            self.viewport.scroll(&mut self.anchor, action);
            return;
        }
        if action != Action::Activate {
            return;
        }
        let choice = self.choice.take();
        let button = if button == Button::Confirm {
            let Some(choice) = choice else { return };
            choice
        } else {
            button
        };
        let session = self.session;
        let command = match (&self.request, button) {
            (Request::Approval(a), Button::Deny | Button::AllowOnce) => Command::AnswerApproval {
                session,
                approval: a.id.clone(),
                answer: if button == Button::AllowOnce {
                    ApprovalAnswer::AllowOnce
                } else {
                    ApprovalAnswer::Deny { message: None }
                },
            },
            (Request::Question(q), Button::Option(number))
                if self.editor.is_none()
                    && (1..=q.options.len()).contains(&usize::from(number)) =>
            {
                Command::AnswerQuestion {
                    session,
                    operation: q.operation,
                    answer: QuestionAnswer::Option { number },
                }
            }
            (Request::Question(q), Button::Write) if q.allow_free_text => {
                self.shortcuts = true;
                self.editor = Some(Composer::default());
                return;
            }
            (Request::Question(_), Button::Back) => {
                self.editor = None;
                self.rejection = None;
                return;
            }
            (Request::Question(q), Button::Send) if q.allow_free_text => {
                let Some(editor) = self.editor.as_ref().filter(|e| e.ready()) else {
                    return;
                };
                Command::AnswerQuestion {
                    session,
                    operation: q.operation,
                    answer: QuestionAnswer::Text {
                        text: editor.text().to_owned(),
                    },
                }
            }
            _ => return,
        };
        self.rejection = None;
        match controls.answer(command) {
            Ok(id) => self.waiting = Some(id),
            Err(kind) => self.rejection = Some(kind),
        }
    }

    pub(super) fn draw(&mut self, ui: &mut Ui<'_, '_>, area: Rect) {
        let title = match self.request {
            Request::Approval(_) => "Approval",
            Request::Question(_) => "Question",
        };
        ui.tree.isolate(title, area);
        let [header, body, field, status, actions] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(if self.editor.is_some() { 5 } else { 0 }),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);
        let name = format!("  Active session {}", self.session);
        ui.text(header, &name, ui.palette.bar.bold());
        ui.tree.add(
            Id::Dialog,
            Node::new(Id::Live(Control::Session), Role::Status, &name, header),
        );
        let border = Block::bordered()
            .title(format!(" {title} "))
            .title_bottom(" PgUp / PgDn ")
            .style(ui.palette.accent);
        let inner = border.inner(body);
        ui.frame.render_widget(border, body);
        let (text, buttons) = self.content();
        document(ui, inner, &text, self.anchor, &mut self.viewport);
        ui.tree.add(
            Id::Dialog,
            Node::new(self.id(Button::Details), Role::Document, &text, inner)
                .bind(NAVIGATION, self.editor.is_none() && self.choice.is_none()),
        );
        if let Some(editor) = &self.editor {
            editor.field(
                ui,
                field,
                self.id(Button::Field),
                " Answer · Enter inserts a newline ",
                self.choice.is_none(),
            );
        }

        if self.choice.is_none() {
            let message = if self.waiting.is_some() {
                "  Submitting answer…"
            } else if self.rejection.is_some() {
                "  Answer rejected · review the current request"
            } else if !self.shortcuts {
                "  Tab enables shortcuts · or click a choice"
            } else {
                "  Waiting for your decision"
            };
            ui.text(status, message, ui.palette.accent);
            ui.tree.add(
                Id::Dialog,
                Node::new(Id::Status, Role::Status, message, status),
            );
        }
        if self.waiting.is_none() {
            let slots = Layout::horizontal(vec![Constraint::Fill(1); buttons.len()]).split(actions);
            for ((button, label), slot) in buttons.into_iter().zip(slots.iter()) {
                if matches!(button, Button::Write | Button::Back) {
                    ui.button(Id::Dialog, self.id(button), &label, *slot, false);
                    continue;
                }
                // Send and successive requests reuse these cells. A second
                // click can only select a choice. Confirm on a separate row.
                let selected = self.choice == Some(button);
                let style = if selected {
                    ui.button(
                        Id::Dialog,
                        self.id(Button::Confirm),
                        &format!("  Click to confirm ·{label}"),
                        status,
                        false,
                    );
                    ui.palette.selection
                } else {
                    ui.palette.bar.bold()
                };
                let mark = if selected { "▸" } else { " " };
                ui.text(*slot, &format!("{mark}{}", label.trim_start()), style);
                ui.tree.add(
                    Id::Dialog,
                    Node::new(self.id(button), Role::Button, &label, *slot)
                        .bind(&[Action::Focus, Action::Activate], selected)
                        .selected(selected),
                );
            }
        }
    }

    /// Only the visible choices become actions. Long shell commands must fit
    /// in the review surface in full before an allow action can be offered.
    fn content(&self) -> (String, Vec<(Button, String)>) {
        match &self.request {
            Request::Approval(a) => {
                if [a.tool.as_str(), &a.summary, &a.explanation]
                    .iter()
                    .any(|s| s.len() > 16 * 1024)
                {
                    return (
                        "Request too long to display in full".into(),
                        vec![(Button::Deny, " Ctrl-N Deny".into())],
                    );
                }
                let text = format!(
                    "{}\n{}\n\n{}\n\nRequest {}",
                    Escaped::line(&a.tool),
                    Escaped::line(&a.summary),
                    Escaped::line(&a.explanation),
                    Escaped::line(a.id.as_str())
                );
                (
                    text,
                    vec![
                        (Button::AllowOnce, " Ctrl-Y Allow once".into()),
                        (Button::Deny, " Ctrl-N Deny".into()),
                    ],
                )
            }
            Request::Question(q) => {
                let mut lines = vec![Escaped::line(&q.question).to_string(), String::new()];
                let mut buttons = Vec::new();
                for (number, label) in (1_u8..).zip(&q.options) {
                    lines.push(format!("{number}. {}", Escaped::line(label)));
                    buttons.push((
                        Button::Option(number),
                        format!(" [{number}] {}", Escaped::line(label)),
                    ));
                }
                if let Some(editor) = &self.editor {
                    buttons.clear();
                    if editor.ready() {
                        buttons.push((Button::Send, " Ctrl-S Submit answer".into()));
                    }
                    buttons.push((Button::Back, " Esc Choices".into()));
                } else if q.allow_free_text {
                    buttons.push((Button::Write, " [t] Text".into()));
                }
                (lines.join("\n"), buttons)
            }
        }
    }
}
