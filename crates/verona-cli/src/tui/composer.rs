//! Local multiline prompt editor for the foreground test host (#1643).
//!
//! Activation still needs the current committed frame. Paste, ordinary keys
//! and Enter can only edit the draft. Tab shelves it while browsing.

use ratatui::{
    layout::{Constraint, Layout, Rect},
    widgets::Block,
};
use verona_types::escape::Escaped;

use super::{
    Action, Event, Id, KeyCode, KeyEventKind, KeyModifiers, Node, Role, Ui,
    controls::{Anchor, Viewport, wrap},
};

const LIMIT: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Control {
    Open,
    Session,
    Draft,
    Browse,
    Cancel,
    Send,
    Output,
    Quit,
    Stay,
    StopAndQuit,
}

#[derive(Default)]
pub(super) struct Composer {
    draft: String,
    // A UTF-8 boundary. The editor never changes the text to make it safe
    // for display. Escaping happens only on draw.
    cursor: usize,
    refused: bool,
    pub(super) paused: bool,
}

impl Composer {
    pub(super) fn ready(&self) -> bool {
        !self.paused && !self.refused && !self.draft.trim().is_empty()
    }

    pub(super) fn take(&mut self) -> String {
        self.cursor = 0;
        self.refused = false;
        std::mem::take(&mut self.draft)
    }

    fn insert(&mut self, text: &str) {
        // Reject the whole paste to avoid sending a truncated instruction.
        self.refused = text.len() > LIMIT - self.draft.len();
        if !self.refused {
            self.draft.insert_str(self.cursor, text);
            self.cursor += text.len();
        }
    }

    fn previous(&self) -> usize {
        self.draft
            .floor_char_boundary(self.cursor.saturating_sub(1))
    }

    pub(super) fn input(&mut self, event: &Event) -> Option<(Control, Action)> {
        if self.paused {
            return matches!(event, Event::Key(k) if k.kind == KeyEventKind::Press && k.code == KeyCode::Tab)
                .then_some((Control::Draft, Action::Focus));
        }
        match event {
            Event::Paste(text) => self.insert(text),
            Event::Key(k) if k.kind != KeyEventKind::Release => {
                let press = k.kind == KeyEventKind::Press;
                match k.code {
                    KeyCode::Esc if press => return Some((Control::Cancel, Action::Activate)),
                    KeyCode::Tab if press => return Some((Control::Browse, Action::Activate)),
                    KeyCode::PageUp => return Some((Control::Output, Action::PageUp)),
                    KeyCode::PageDown => return Some((Control::Output, Action::PageDown)),
                    KeyCode::Char('s') if press && k.modifiers == KeyModifiers::CONTROL => {
                        return Some((Control::Send, Action::Activate));
                    }
                    KeyCode::Char(ch)
                        if !k
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        self.insert(ch.encode_utf8(&mut [0; 4]));
                    }
                    KeyCode::Enter => self.insert("\n"),
                    KeyCode::Home => self.cursor = 0,
                    KeyCode::End => self.cursor = self.draft.len(),
                    KeyCode::Left => self.cursor = self.previous(),
                    KeyCode::Right => self.cursor = self.draft.ceil_char_boundary(self.cursor + 1),
                    KeyCode::Backspace if self.cursor > 0 => {
                        self.cursor = self.previous();
                        self.draft.remove(self.cursor);
                        self.refused = false;
                    }
                    KeyCode::Delete if self.cursor < self.draft.len() => {
                        self.draft.remove(self.cursor);
                        self.refused = false;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        None
    }

    pub(super) fn text(&self) -> &str {
        &self.draft
    }

    pub(super) fn field(
        &self,
        ui: &mut Ui<'_, '_>,
        editor: Rect,
        id: Id,
        hint: &str,
        focused: bool,
    ) {
        let hint = if self.paused {
            " Decision closed · Tab or click the draft to edit "
        } else if self.refused {
            " Edit ignored · 16 KiB limit · edit again to send "
        } else {
            hint
        };
        let border = Block::bordered().title(hint).style(ui.palette.accent);
        let inner = border.inner(editor);
        ui.frame.render_widget(border, editor);
        let before = escape(&self.draft[..self.cursor]);
        let after = escape(&self.draft[self.cursor..]);
        let caret = if focused && !self.paused { "▏" } else { "" };
        let shown = format!("{before}{caret}{after}");
        let rows = wrapped(&shown, inner.width);
        let cursor_line = rows.partition_point(|(byte, _)| *byte <= before.len());
        let first = cursor_line.saturating_sub(usize::from(inner.height));
        paint(ui, inner, &rows[first..]);
        ui.tree.add(
            Id::Dialog,
            Node::new(id, Role::TextInput, &format!("{hint}{}", self.draft), inner)
                .bind(&[Action::Focus], focused),
        );
    }

    pub(super) fn draw(&self, ui: &mut Ui<'_, '_>, area: Rect, enabled: bool) {
        let [editor, actions] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(area);
        self.field(
            ui,
            editor,
            Id::Live(Control::Draft),
            " Draft · Enter inserts a newline ",
            true,
        );
        if self.paused {
            return;
        }
        let [send, browse, cancel] = Layout::horizontal([
            Constraint::Length(16),
            Constraint::Length(17),
            Constraint::Fill(1),
        ])
        .areas(actions);
        if enabled && self.ready() {
            ui.button(
                Id::Dialog,
                Id::Live(Control::Send),
                " Ctrl-S Send",
                send,
                false,
            );
        } else {
            ui.text(send, " Send disabled", ui.palette.muted);
        }
        ui.button(
            Id::Dialog,
            Id::Live(Control::Browse),
            " Tab Browse",
            browse,
            false,
        );
        ui.button(
            Id::Dialog,
            Id::Live(Control::Cancel),
            " Esc Discard draft",
            cancel,
            false,
        );
    }
}

pub(super) fn escape(text: &str) -> String {
    Escaped::block(text).to_string().replace('\t', r"\t")
}

/// Keep a position in escaped text across changes in the available space.
pub(super) fn document(
    ui: &mut Ui<'_, '_>,
    area: Rect,
    text: &str,
    anchor: Anchor,
    viewport: &mut Viewport,
) {
    let rows = wrapped(text, area.width);
    let top = viewport.reflow(anchor, area.height, rows.iter().map(|&(byte, _)| (0, byte)));
    paint(ui, area, &rows[top..]);
}

/// Wrap escaped text, retaining byte offsets across explicit line breaks.
fn wrapped(text: &str, width: u16) -> Vec<(usize, &str)> {
    let mut start = 0;
    let mut rows = Vec::new();
    for line in text.split('\n') {
        for (offset, part) in wrap(line, width) {
            rows.push((start + offset, part));
        }
        start += line.len() + 1;
    }
    rows
}

fn paint(ui: &mut Ui<'_, '_>, area: Rect, rows: &[(usize, &str)]) {
    for (row, (_, part)) in area.rows().zip(rows) {
        ui.text(row, part, ui.palette.body);
    }
}
