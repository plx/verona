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
    composer::{Composer, Control, paint, wrapped},
    controls::moved,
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
    waiting: Option<ClientCommandId>,
    rejection: Option<ErrorKind>,
    top: usize,
    last: usize,
    page: usize,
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
                waiting: None,
                rejection: None,
                top: 0,
                last: 0,
                page: 0,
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
        if button == Button::Details {
            self.top = moved(self.top, action, self.page, self.last + 1);
            return;
        }
        if action != Action::Activate {
            return;
        }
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
        let rows = wrapped(&text, inner.width);
        self.page = usize::from(inner.height);
        self.last = rows.len().saturating_sub(self.page);
        self.top = self.top.min(self.last);
        paint(ui, inner, &rows[self.top..]);
        ui.tree.add(
            Id::Dialog,
            Node::new(self.id(Button::Details), Role::Document, &text, inner)
                .bind(NAVIGATION, self.editor.is_none()),
        );
        if let Some(editor) = &self.editor {
            editor.field(
                ui,
                field,
                self.id(Button::Field),
                " Answer · Enter inserts a newline ",
            );
        }

        let message = if self.waiting.is_some() {
            "  Submitting answer…"
        } else if self.rejection.is_some() {
            "  Answer rejected · review the current request"
        } else {
            "  Waiting for your decision"
        };
        ui.text(status, message, ui.palette.accent);
        ui.tree.add(
            Id::Dialog,
            Node::new(Id::Status, Role::Status, message, status),
        );
        if self.waiting.is_none() {
            let slots = Layout::horizontal(vec![Constraint::Fill(1); buttons.len()]).split(actions);
            for ((button, label), slot) in buttons.into_iter().zip(slots.iter()) {
                ui.button(Id::Dialog, self.id(button), &label, *slot, false);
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
