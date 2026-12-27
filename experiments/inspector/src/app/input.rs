//! Route keys, pointer hits and semantic requests through the same actions (#144).

use crossterm::event::{
    Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Position;

use super::{App, Dialog, Edit, EditKind, Host};
use crate::{
    browse::{Anchor, Focus, Motion, View},
    data::escape,
    semantic::{Action, ActionRequest, Target},
};

fn motion(key: KeyCode) -> Option<Motion> {
    use KeyCode::*;
    Some(match key {
        Up => Motion::Up,
        Down => Motion::Down,
        Home => Motion::Start,
        End => Motion::End,
        PageUp => Motion::PageUp,
        PageDown => Motion::PageDown,
        _ => return None,
    })
}

impl App {
    /// Returns true only for an explicit quit. Drawing follows each event.
    pub fn handle(&mut self, event: Event, host: &mut impl Host) -> bool {
        if self.geometry.tiny {
            if let Event::Key(key) = event
                && key.kind != KeyEventKind::Release
            {
                if key.code == KeyCode::Esc {
                    if self.edit.take().is_none() {
                        self.modal = None;
                    }
                } else if key.code == KeyCode::Char('q')
                    && self.edit.is_none()
                    && self.modal.is_none()
                {
                    return true;
                }
            }
            return false;
        }
        if let Event::Mouse(mouse) = event {
            self.pointer(mouse, host);
            return false;
        }
        self.generation += 1;
        let key = match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => key,
            Event::Paste(value) => {
                if let Some(edit) = &mut self.edit {
                    edit.text
                        .push_str(&escape(&value.replace(['\n', '\r'], " ")));
                    edit.invalid = false;
                }
                return false;
            }
            _ => return false,
        };
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        use KeyCode::*;
        if let Some(edit) = self.edit.take() {
            self.edit_key(edit, key.code, host);
            return false;
        }
        if self.modal.is_some() {
            self.modal_key(key.code, host);
            return false;
        }
        if let Some(m) = motion(key.code) {
            self.move_region(self.page().focus, m);
            return false;
        }
        let session = self.nav.view != View::Settings && self.data.session.is_some();
        match key.code {
            Char('q') => return true,
            Char('1') => self.visit(View::Settings, host),
            Char('2') => self.visit(View::Resolved, host),
            Char('3') => self.visit(View::Journal, host),
            Char('t') => self.light = !self.light,
            Char('?') => self.show(Dialog::Help),
            Char('s') if self.nav.view == View::Settings => self.show(Dialog::Sections),
            Char('d') if self.nav.view == View::Settings => self.show(Dialog::Diagnostics),
            Char('i') if session => self.show(Dialog::Recorded),
            Char('o') if self.page().focus == Focus::Detail => self.origin(host),
            Char('/') | Char('g') if session || key.code == Char('/') => {
                let kind = if key.code == Char('/') {
                    EditKind::Search
                } else {
                    EditKind::Go
                };
                self.edit = Some(Edit {
                    kind,
                    text: String::new(),
                    invalid: false,
                });
            }
            Enter => self.activate(host),
            Char(' ') if self.nav.view == View::Journal && self.page().selected().is_some() => {
                self.page_mut().focus = Focus::Detail
            }
            Esc => self.escape(host),
            Char('[' | ']' | 'h') if session => {
                let head = self.data.session.as_ref().map_or(0, |s| s.head);
                let n = if key.code == Char('[') {
                    self.n.saturating_sub(1).max(1)
                } else if key.code == Char(']') {
                    (self.n + 1).min(head)
                } else {
                    head
                };
                if n == self.n && key.code != Char('h') {
                    return false;
                }
                let focus = self.page().focus;
                self.apply(n, host);
                if self.nav.view == View::Journal {
                    self.open(View::Journal, host);
                    self.page_mut().focus = focus;
                }
            }
            Left | Right if self.page().focus == Focus::Detail => {
                let count = self.origins().len();
                if count > 1 {
                    let delta = if key.code == Right { 1 } else { count - 1 };
                    self.page_mut().link = (self.page().link + delta) % count;
                }
            }
            Tab | BackTab if self.page().selected().is_some() => {
                self.page_mut().focus = toggle(self.page().focus);
            }
            _ => {}
        }
        false
    }

    fn modal_key(&mut self, key: KeyCode, host: &mut impl Host) {
        let Some(modal) = self.modal.as_ref() else {
            return;
        };
        use KeyCode::*;
        let kind = modal.kind;
        let count = self.choices(modal);
        if let Some(m) = motion(key) {
            self.move_modal(modal.focus, m);
            return;
        }
        match key {
            Esc => self.modal = None,
            Tab | BackTab if count > 0 && kind != Dialog::Sections => {
                if let Some(m) = &mut self.modal {
                    m.focus = toggle(m.focus);
                }
            }
            Enter => self.choose(host),
            Char('v') => self.toggle_comparison(),
            Char('o') if kind == Dialog::Recorded => self.choose(host),
            _ => {}
        }
    }

    fn move_region(&mut self, focus: Focus, motion: Motion) {
        match focus {
            Focus::List => {
                let cap = self.geometry.capacity;
                let p = self.page_mut();
                let prior = p.cursor.index;
                p.cursor.step(motion, p.rows.len(), cap);
                if prior != p.cursor.index {
                    p.reset_detail();
                }
            }
            Focus::Detail => self.page_mut().anchor = self.geometry.text.step(motion),
        }
    }

    fn move_modal(&mut self, focus: Focus, motion: Motion) {
        let Some(modal) = &self.modal else {
            return;
        };
        let count = self.choices(modal);
        if let Some(m) = &mut self.modal {
            match focus {
                Focus::List => {
                    m.cursor.step(motion, count, self.geometry.modal_capacity);
                    m.anchor = Anchor::default();
                }
                Focus::Detail => m.anchor = self.geometry.dialog_text.step(motion),
            }
        }
    }

    fn pointer(&mut self, mouse: MouseEvent, host: &mut impl Host) {
        let Some(node) = self.tree.hit(Position::new(mouse.column, mouse.row)) else {
            return;
        };
        let action = match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if node.actions.contains(&Action::Focus) {
                    Action::Focus
                } else if node.actions.contains(&Action::Dismiss) {
                    Action::Dismiss
                } else {
                    Action::Activate
                }
            }
            MouseEventKind::ScrollUp => Action::ScrollUp,
            MouseEventKind::ScrollDown => Action::ScrollDown,
            _ => return,
        };
        self.action(
            ActionRequest {
                generation: self.tree.generation,
                id: node.id.clone(),
                action,
            },
            host,
        );
    }

    /// Reject stale requests even between an input dispatch and the next draw.
    pub fn action(&mut self, request: ActionRequest, host: &mut impl Host) -> bool {
        if self.generation != request.generation {
            return false;
        }
        let Some(target) = self.tree.resolve(&request) else {
            return false;
        };
        self.generation += 1;
        let action = request.action;
        if matches!(action, Action::ScrollUp | Action::ScrollDown) {
            let motion = if action == Action::ScrollUp {
                Motion::WheelUp
            } else {
                Motion::WheelDown
            };
            match target {
                Target::Row(_) | Target::List => self.move_region(Focus::List, motion),
                Target::Detail => self.move_region(Focus::Detail, motion),
                Target::Choice(_) | Target::DialogList => self.move_modal(Focus::List, motion),
                Target::DialogText => self.move_modal(Focus::Detail, motion),
                Target::Tab(_) | Target::Compare | Target::Close => return false,
            }
            return true;
        }
        match target {
            Target::Tab(view) => self.visit(view, host),
            Target::Row(item) => {
                let Some(index) = self.page().rows.iter().position(|&v| v == item) else {
                    return false;
                };
                // Drawing reveals a copy to preserve the anchor across resizes.
                // Commit that window before changing the selection within it.
                let capacity = self.geometry.capacity;
                let page = self.page_mut();
                page.cursor.reveal(capacity, page.rows.len());
                page.select(index);
                page.focus = Focus::List;
                if action == Action::Activate {
                    self.activate(host);
                }
            }
            Target::List => self.page_mut().focus = Focus::List,
            Target::Detail => {
                self.page_mut().focus = Focus::Detail;
                if action == Action::Activate {
                    self.origin(host);
                }
            }
            Target::Choice(i) => {
                if let Some(m) = &mut self.modal {
                    m.cursor.index = i;
                    m.focus = Focus::List;
                    m.anchor = Anchor::default();
                }
                if action == Action::Activate {
                    self.choose(host);
                }
            }
            Target::DialogList | Target::DialogText => {
                if let Some(m) = &mut self.modal {
                    m.focus = if target == Target::DialogList {
                        Focus::List
                    } else {
                        Focus::Detail
                    };
                }
            }
            Target::Compare => self.toggle_comparison(),
            Target::Close => self.modal = None,
        }
        true
    }
}

fn toggle(focus: Focus) -> Focus {
    match focus {
        Focus::List => Focus::Detail,
        Focus::Detail => Focus::List,
    }
}
