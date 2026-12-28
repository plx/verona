//! Active quit keeps focus through confirmation and final settlement (#1645).

use super::{
    Action, Constraint, Control, Event, Id, KeyCode, KeyEventKind, Layout, Node, Rect, Role,
    SessionId, Ui, header,
};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Quit {
    Stay,
    Confirm,
    Waiting,
}

impl Quit {
    pub(super) fn input(self, event: &Event) -> Option<(Id, Action)> {
        let Event::Key(key) = event else { return None };
        if self != Self::Confirm || key.kind != KeyEventKind::Press || !key.modifiers.is_empty() {
            return None;
        }
        let control = match key.code {
            KeyCode::Enter | KeyCode::Esc => Control::Stay,
            KeyCode::Char('i') => Control::StopAndQuit,
            _ => return None,
        };
        Some((Id::Live(control), Action::Activate))
    }

    pub(super) fn draw(self, ui: &mut Ui<'_, '_>, area: Rect, session: SessionId, active: bool) {
        ui.tree.isolate("Quit terminal", area);
        let [name, _, prompt, warning, actions, _] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(2),
            Constraint::Length(1),
            Constraint::Fill(1),
        ])
        .areas(area);
        header(ui, name, session, false);
        let waiting = self == Self::Waiting;
        let label = if waiting {
            "  Waiting for the active turn to settle…"
        } else if active {
            "  A turn is active. Interrupt and wait before quitting?"
        } else {
            "  The turn has settled. Quit the terminal?"
        };
        ui.text(prompt, label, ui.palette.accent);
        ui.tree.add(
            Id::Dialog,
            Node::new(Id::Status, Role::Status, label, prompt).bind(&[], waiting),
        );
        let caution = "  Work already done may have changed external systems.";
        ui.text(warning, caution, ui.palette.body);
        ui.tree.add(
            Id::Dialog,
            Node::new(Id::Live(Control::Output), Role::Document, caution, warning),
        );
        if !waiting {
            let [stay, stop] =
                Layout::horizontal([Constraint::Length(24), Constraint::Fill(1)]).areas(actions);
            ui.button(
                Id::Dialog,
                Id::Live(Control::Stay),
                " Enter / Esc Stay",
                stay,
                true,
            );
            let label = if active {
                " i Interrupt and wait"
            } else {
                " i Quit"
            };
            ui.button(
                Id::Dialog,
                Id::Live(Control::StopAndQuit),
                label,
                stop,
                false,
            );
        }
    }
}
