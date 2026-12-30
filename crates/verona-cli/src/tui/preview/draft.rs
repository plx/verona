//! Local text edits and exact JSON for package command previews (#1642).
//!
//! Text entry always supplies a string. A value with any other JSON type
//! stays untouched until the user explicitly edits, omits or replaces it.

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{
    layout::{Constraint, Layout, Margin, Rect},
    widgets::Block,
};
use serde_json::{Map, Value};
use verona_commands::command::typed::CommandPlacement;
use verona_types::ByteSize;

use super::{
    super::{
        Action, Id, Node, Role, Ui,
        controls::{Anchor, Viewport, trailing_text, wrap},
        safe,
        semantic::NAVIGATION,
    },
    Control,
    host::{Contract, Field, Outcome, Section, Selection, placement_label},
};
use crate::commands::{PARAMETER_LIMIT, parse_parameters};

pub(super) enum Transition {
    Keep,
    Edited,
    Check,
    Dismiss,
}

enum Input {
    Fields(Map<String, Value>),
    Json(String),
}

struct Review {
    sections: Vec<Section>,
    anchor: Anchor,
    viewport: Viewport,
}

pub(super) struct Draft {
    pub(super) selection: Selection,
    fields: Vec<Field>,
    current: usize,
    input: Input,
    cursor: usize,
    message: String,
    review: Option<Review>,
}

fn button(ui: &mut Ui<'_, '_>, control: Control, text: &str, area: Rect) {
    ui.button(Id::Dialog, Id::Draft(control), text, area, false);
}

impl Draft {
    pub(super) fn new(contract: Contract) -> Self {
        let (input, cursor) = if contract.fields.is_empty() {
            (Input::Json("{}".into()), 2)
        } else {
            (Input::Fields(Map::new()), 0)
        };
        Self {
            selection: contract.selection,
            fields: contract.fields,
            current: 0,
            input,
            cursor,
            message: String::new(),
            review: None,
        }
    }

    pub(super) fn document(&self) -> String {
        match &self.input {
            Input::Fields(values) => Value::Object(values.clone()).to_string(),
            Input::Json(text) => text.clone(),
        }
    }

    fn text(&self) -> &str {
        match &self.input {
            Input::Json(text) => text,
            Input::Fields(values) => values
                .get(&self.fields[self.current].name)
                .and_then(Value::as_str)
                .unwrap_or(""),
        }
    }

    pub(super) fn receive(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Checked(sections) => {
                self.message.clear();
                self.review = Some(Review {
                    sections,
                    anchor: Anchor::default(),
                    viewport: Viewport::default(),
                });
            }
            Outcome::Invalid { reason, pointer } => {
                self.message = safe(&reason);
                // The native diagnostic masks unsafe pointer segments. Only
                // the first segment names one of this editor's fields.
                if let Some(path) = pointer.strip_prefix('/')
                    && let Some(field) = path.split('/').next()
                    && field != "*"
                    && let Some(index) = self.fields.iter().position(|f| f.name == field)
                {
                    // Keep an exact document intact. F2 can take the user
                    // straight to the affected field once it parses.
                    self.current = index;
                    if matches!(self.input, Input::Fields(_)) {
                        self.cursor = self.text().len();
                    }
                }
            }
            Outcome::Unavailable | Outcome::List(_) => {
                self.message = "Command changed or unavailable. Esc then p to reload.".into();
            }
        }
    }

    /// All buttons and navigation use the same frame-checked actions as
    /// pointer input. Text and paste events go only to the active editor.
    pub(super) fn binding(&self, event: &Event) -> Option<(Id, Action)> {
        let Event::Key(key) = event else { return None };
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if self.review.is_some() && key.code != KeyCode::Esc {
            let action = match key.code {
                KeyCode::Up => Action::Up,
                KeyCode::Down => Action::Down,
                KeyCode::Home => Action::Home,
                KeyCode::End => Action::End,
                KeyCode::PageUp => Action::PageUp,
                KeyCode::PageDown => Action::PageDown,
                _ => return None,
            };
            return Some((Id::Draft(Control::Review), action));
        }
        if key.kind != KeyEventKind::Press {
            return None;
        }
        let control = if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('u') => Control::Clear,
                KeyCode::Char('o') => Control::Omit,
                KeyCode::Char('n') => Control::Null,
                _ => return None,
            }
        } else {
            match key.code {
                KeyCode::Esc => Control::Back,
                KeyCode::Enter => Control::Check,
                KeyCode::Tab => Control::Next,
                KeyCode::BackTab => Control::Previous,
                KeyCode::F(2) => Control::Format,
                KeyCode::F(3) => Control::Placement,
                _ => return None,
            }
        };
        Some((Id::Draft(control), Action::Activate))
    }

    fn select(&mut self, index: usize) {
        self.current = index;
        self.cursor = self.text().len();
    }

    fn switch(&mut self) {
        if let Input::Json(text) = &self.input {
            match parse_parameters(text.as_bytes()) {
                Ok(Value::Object(values)) => self.input = Input::Fields(values),
                Ok(_) => self.message = "Fields need a JSON object".into(),
                // The native parser never quotes the rejected input.
                Err(error) => self.message = error.to_string(),
            }
        } else {
            self.input = Input::Json(self.document());
        }
        self.cursor = self.text().len();
    }

    pub(super) fn act(&mut self, control: Control, action: Action) -> Transition {
        if control == Control::Back {
            return if self.review.take().is_some() {
                Transition::Keep
            } else {
                Transition::Dismiss
            };
        }
        if let Some(review) = &mut self.review {
            review.viewport.scroll(&mut review.anchor, action);
            return Transition::Keep;
        }
        if matches!(control, Control::Input | Control::Open | Control::Review) {
            return Transition::Keep;
        }
        self.message.clear();
        match control {
            Control::Check => {
                self.message = "Checking…".into();
                return Transition::Check;
            }
            Control::Previous => {
                self.select((self.current + self.fields.len() - 1) % self.fields.len());
            }
            Control::Next => self.select((self.current + 1) % self.fields.len()),
            Control::Format => self.switch(),
            Control::Placement => {
                self.selection.placement = match self.selection.placement {
                    CommandPlacement::Prompt => CommandPlacement::Scope,
                    CommandPlacement::Scope => CommandPlacement::Prompt,
                };
            }
            Control::Clear | Control::Omit | Control::Null => {
                match &mut self.input {
                    Input::Json(text) => text.clear(),
                    Input::Fields(values) => {
                        let name = self.fields[self.current].name.clone();
                        if control == Control::Omit {
                            values.remove(&name);
                        } else {
                            values.insert(
                                name,
                                if control == Control::Null {
                                    Value::Null
                                } else {
                                    Value::String(String::new())
                                },
                            );
                        }
                    }
                }
                self.cursor = 0;
            }
            Control::Input | Control::Open | Control::Review | Control::Back => {
                return Transition::Keep;
            }
        }
        Transition::Edited
    }

    pub(super) fn edit(&mut self, event: &Event) -> bool {
        if self.review.is_some() {
            return false;
        }
        let mut buffer = [0; 4];
        let text = self.text();
        let (range, insertion) = match event {
            Event::Paste(paste) => (self.cursor..self.cursor, paste.as_str()),
            Event::Key(key)
                if key.kind != KeyEventKind::Release
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let previous = text.floor_char_boundary(self.cursor.saturating_sub(1));
                let next = text.ceil_char_boundary(self.cursor + 1);
                match key.code {
                    KeyCode::Char(ch) => (self.cursor..self.cursor, &*ch.encode_utf8(&mut buffer)),
                    KeyCode::Backspace => (previous..self.cursor, ""),
                    KeyCode::Delete => (self.cursor..next, ""),
                    code => {
                        self.cursor = match code {
                            KeyCode::Left => previous,
                            KeyCode::Right => next,
                            KeyCode::Home => 0,
                            KeyCode::End => text.len(),
                            _ => self.cursor,
                        };
                        return false;
                    }
                }
            }
            _ => return false,
        };
        if range.is_empty() && insertion.is_empty() {
            return false;
        }
        let used = match &self.input {
            Input::Json(source) => source.len(),
            Input::Fields(values) => values
                .values()
                .filter_map(Value::as_str)
                .map(str::len)
                .sum(),
        };
        // JSON quoting can expand a field beyond the byte limit. Always
        // allow a deletion so the user can repair it without starting over.
        if !insertion.is_empty()
            && ByteSize::from_len(used.saturating_add(insertion.len())) > PARAMETER_LIMIT
        {
            self.message = "Edit too large. Limit is 1 MiB.".into();
            return true;
        }
        let target = match &mut self.input {
            Input::Json(source) => source,
            Input::Fields(values) => {
                let value = values
                    .entry(self.fields[self.current].name.clone())
                    .or_insert(Value::Null);
                if !value.is_string() {
                    *value = Value::String(String::new());
                }
                let Value::String(text) = value else {
                    return false;
                };
                text
            }
        };
        self.cursor = range.start + insertion.len();
        target.replace_range(range, insertion);
        self.message.clear();
        true
    }

    pub(super) fn draw(&mut self, ui: &mut Ui<'_, '_>, area: Rect) {
        let view = if self.review.is_some() {
            "Checked preview"
        } else {
            "Package draft"
        };
        // Keep the requested placement visible even when the package
        // label takes the entire width of the command row.
        let title = format!(" {view} · {} ", placement_label(self.selection.placement));
        ui.frame
            .render_widget(Block::new().style(ui.palette.bar), area);
        let height = if self.review.is_some() { 24 } else { 18 };
        let area = area.centered(Constraint::Length(88), Constraint::Length(height));
        let border = Block::bordered()
            .title(title.as_str())
            .style(ui.palette.body)
            .title_style(ui.palette.accent)
            .border_style(ui.palette.accent);
        let inner = border.inner(area).inner(Margin::new(1, 0));
        ui.frame.render_widget(border, area);
        ui.tree.isolate(&title, area);
        let [command, content, bottom] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas(inner);
        let name = safe(&self.selection.label.to_string());
        ui.text(command, &name, ui.palette.accent);
        if let Some(review) = &mut self.review {
            review.draw(ui, content);
            button(ui, Control::Back, " Esc Edit draft", bottom);
            return;
        }
        self.editor(ui, content);
        let [check, back] = Layout::horizontal([Constraint::Percentage(50); 2]).areas(bottom);
        button(ui, Control::Check, " Enter Check preview", check);
        button(ui, Control::Back, " Esc Discard", back);
    }

    fn editor(&self, ui: &mut Ui<'_, '_>, content: Rect) {
        let [
            placement,
            heading,
            hint,
            suggestion,
            editor,
            edits,
            message,
            nav,
        ] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(2),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(2),
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas(content);
        let [revision, change] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(17)]).areas(placement);
        let digest = self.selection.revision.to_string();
        let short = format!("Revision  {digest:.16}…");
        ui.text(revision, &short, ui.palette.muted);
        button(ui, Control::Placement, " F3 Placement", change);
        let [clear, omit, null] = Layout::horizontal([Constraint::Ratio(1, 3); 3]).areas(edits);
        button(ui, Control::Clear, " Ctrl+U Clear", clear);
        let [format, previous, next] = Layout::horizontal([Constraint::Ratio(1, 3); 3]).areas(nav);
        let label = match &self.input {
            Input::Fields(values) => {
                let field = &self.fields[self.current];
                ui.text(hint, &field.hint, ui.palette.body);
                ui.text(suggestion, &field.suggestion, ui.palette.muted);
                button(ui, Control::Omit, " Ctrl+O Omit", omit);
                button(ui, Control::Null, " Ctrl+N Null", null);
                button(ui, Control::Format, " F2 Exact JSON", format);
                button(ui, Control::Previous, " Shift-Tab Prev", previous);
                button(ui, Control::Next, " Tab Next", next);
                let kind = match values.get(&field.name) {
                    None => "omitted",
                    Some(Value::Null) => "null",
                    Some(Value::String(_)) => "text",
                    Some(_) => "typed value · F2 to inspect",
                };
                safe(&format!(
                    "Field {} of {}  {}  ·  {kind}",
                    self.current + 1,
                    self.fields.len(),
                    field.name
                ))
            }
            Input::Json(_) => {
                ui.text(
                    hint,
                    "Enter one object. Paste never runs a check.",
                    ui.palette.body,
                );
                if !self.fields.is_empty() {
                    button(ui, Control::Format, " F2 Fields", format);
                }
                "Exact JSON".into()
            }
        };
        ui.text(heading, &label, ui.palette.accent);
        ui.text(
            editor,
            &self.visible_text(editor.width),
            ui.palette.selection,
        );
        ui.tree.add(
            Id::Dialog,
            Node::new(Id::Draft(Control::Input), Role::TextInput, &label, editor)
                .bind(&[Action::Focus], true),
        );
        for ((_, line), rect) in wrap(&self.message, message.width)
            .into_iter()
            .zip(message.rows())
        {
            ui.text(rect, line, ui.palette.accent);
        }
        ui.tree.add(
            Id::Dialog,
            Node::new(Id::Status, Role::Status, &self.message, message),
        );
    }

    fn visible_text(&self, width: u16) -> String {
        let (left, right) = self.text().split_at(self.cursor);
        let tail = trailing_text(left, usize::from(width.saturating_sub(1)));
        format!("{tail}▏{}", safe(right))
    }
}

impl Review {
    fn draw(&mut self, ui: &mut Ui<'_, '_>, content: Rect) {
        let [hint, area] =
            Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(content);
        ui.text(
            hint,
            "Preview only · ↑↓ Scroll · No permissions granted",
            ui.palette.muted,
        );
        let mut lines = Vec::new();
        let mut line = 0;
        for section in &self.sections {
            if !lines.is_empty() {
                lines.push(((line, 0), "", ui.palette.body));
                line += 1;
            }
            lines.push(((line, 0), section.title, ui.palette.accent));
            line += 1;
            for text in &section.lines {
                for (byte, part) in wrap(text, area.width) {
                    lines.push(((line, byte), part, ui.palette.body));
                }
                line += 1;
            }
        }
        let top = self.viewport.reflow(
            self.anchor,
            area.height,
            lines.iter().map(|&(start, _, _)| start),
        );
        for ((_, line, style), rect) in lines.into_iter().skip(top).zip(area.rows()) {
            ui.text(rect, line, style);
        }
        ui.tree.add(
            Id::Dialog,
            Node::new(
                Id::Draft(Control::Review),
                Role::Document,
                "Checked preview",
                area,
            )
            .bind(NAVIGATION, true),
        );
    }
}
