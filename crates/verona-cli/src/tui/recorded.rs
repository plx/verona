//! Settings and the preceding transition at the applied history pin (#1639).
//!
//! To offer this dialog from a history panel, publish a button with
//! `Id::Recorded(Control::Open)`. Keep the caller's browser intact. Following
//! a layer visits its Journal event and Back returns to the same dialog.

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use ratatui::{
    layout::{Constraint, Layout, Rect},
    widgets::Block,
};
use verona_core::{api::SessionReader, controls::ModelOverride};
use verona_model::{id::Seq, refs::EventRef};
use verona_types::RoleId;

use super::{
    Action, App, Browser, Completion, Focus, Id, Item, KeyCode, Node, Panel, Request, Role, Row,
    Ui,
    history::{Position, Reads, Ticket, origins},
    journal::Journal,
};
use crate::inspect::settings::{RecordedLayer, Settings, name, read};

const READING: &str = "Reading settings…";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Control {
    Open,
    Toggle,
    Origin,
    Close,
}

pub(super) fn button(ui: &mut Ui<'_, '_>, line: Rect) -> Rect {
    let [remaining, button] =
        Layout::horizontal([Constraint::Fill(1), Constraint::Length(13)]).areas(line);
    ui.button(
        Id::Window,
        Id::Recorded(Control::Open),
        " b Recorded",
        button,
        false,
    );
    remaining
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Entry {
    Summary,
    Approvals,
    Override(RoleId),
    Layer(EventRef, Option<Seq>),
    Changes,
}

fn model(pin: Option<&ModelOverride>) -> Result<String> {
    let Some(pin) = pin else {
        return Ok("none".into());
    };
    let text = format!("{}/{}", pin.provider, pin.model);
    Ok(match pin.effort {
        Some(effort) => format!("{text} ({})", name(effort)?),
        None => text,
    })
}

fn layer_row(
    layer: &RecordedLayer,
    positions: &BTreeMap<EventRef, Seq>,
    prefix: &str,
) -> Result<Row> {
    let seq = positions.get(&layer.applied_by).copied();
    let at = seq.map_or_else(|| "unavailable".into(), |n| format!("#{n}"));
    let source = layer
        .source
        .as_ref()
        .map_or_else(|| "none".into(), ToString::to_string);
    Ok(Row::new(
        Item::Recorded(Entry::Layer(layer.applied_by, seq)),
        &format!("{prefix}{at} · {}", name(layer.layer)?),
        [
            format!("Event  {}", layer.applied_by.event_id),
            format!("Values  {}", layer.values_ref),
            format!("Source  {source}"),
        ],
    ))
}

fn recorded(view: &Settings, positions: &BTreeMap<EventRef, Seq>) -> Result<Vec<Row>> {
    let overrides = match view.model_overrides.get(&view.role) {
        Some(pin) => format!("Model override  {}", model(Some(pin))?),
        None if view.model_overrides.is_empty() => "Model overrides  none".into(),
        None => format!("Overrides for other roles  {}", view.model_overrides.len()),
    };
    let modes = view.approval_modes;
    let mut rows = vec![
        Row::new(
            Item::Recorded(Entry::Summary),
            &format!("Settings at #{}", view.as_of_seq),
            [
                format!("Role  {}", view.role),
                format!("Permission  {}", name(view.permission_mode)?),
                overrides,
                if view.layers.is_empty() {
                    "No layers recorded yet".into()
                } else {
                    format!("Applied layers  {}", view.layers.len())
                },
            ],
        ),
        Row::new(
            Item::Recorded(Entry::Approvals),
            "Approval modes",
            [
                format!("Tools  {}", name(modes.tool_permission)?),
                format!("Lifecycle  {}", name(modes.lifecycle_proposal)?),
                format!("Disposition  {}", name(modes.disposition)?),
                format!("Signal  {}", name(modes.signal_resolution)?),
            ],
        ),
    ];
    for (role, pin) in &view.model_overrides {
        rows.push(Row::new(
            Item::Recorded(Entry::Override(role.clone())),
            &format!("Override · {role}"),
            [model(Some(pin))?],
        ));
    }
    for layer in &view.layers {
        rows.push(layer_row(layer, positions, "")?);
    }
    Ok(rows)
}

fn changes(
    before: &Settings,
    after: &Settings,
    positions: &BTreeMap<EventRef, Seq>,
) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    let mut detail = vec![
        if before.role == after.role {
            "Role unchanged".into()
        } else {
            format!("Role  {} → {}", before.role, after.role)
        },
        if before.permission_mode == after.permission_mode {
            "Permission unchanged".into()
        } else {
            format!(
                "Permission  {} → {}",
                name(before.permission_mode)?,
                name(after.permission_mode)?
            )
        },
    ];
    let old = &before.model_overrides;
    let new = &after.model_overrides;
    for role in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
        if old.get(role) != new.get(role) {
            let line = format!(
                "{role}  {} → {}",
                model(old.get(role))?,
                model(new.get(role))?
            );
            if rows.is_empty() {
                detail.push(format!("Override  {line}"));
            }
            rows.push(Row::new(
                Item::Recorded(Entry::Override(role.clone())),
                &format!("Override · {role}"),
                [line],
            ));
        }
    }
    if rows.is_empty() {
        detail.push("Overrides unchanged".into());
    } else if rows.len() > 1 {
        detail.push(format!("Overrides changed  {}", rows.len()));
    }
    // SessionState retains applied layers in journal order. Only ConfigApplied
    // appends to it, including explicit user changes with no conversation row.
    let reference = |layer: &RecordedLayer| (layer.layer, layer.applied_by, layer.values_ref);
    if !before.layers.iter().map(reference).eq(after
        .layers
        .iter()
        .take(before.layers.len())
        .map(reference))
    {
        detail.push("Layer comparison unavailable".into());
    } else if before.layers.len() == after.layers.len() {
        detail.push("Layers unchanged".into());
    } else {
        for layer in &after.layers[before.layers.len()..] {
            let row = layer_row(layer, positions, "Added ")?;
            detail.push(row.label.clone());
            rows.push(row);
        }
    }
    rows.insert(
        0,
        Row::new(
            Item::Recorded(Entry::Changes),
            &format!("#{} → #{}", before.as_of_seq, after.as_of_seq),
            detail,
        ),
    );
    Ok(rows)
}

struct Projection {
    values: Vec<Row>,
    changes: Vec<Row>,
}

impl Projection {
    fn read(reader: &SessionReader, at: Seq) -> Result<Self> {
        let view = read(reader, at)?;
        let positions = origins(reader, at, view.layers.iter().map(|layer| layer.applied_by))?;
        let values = recorded(&view, &positions)?;
        let changes = if at.get() == 1 {
            vec![Row::new(
                Item::Recorded(Entry::Changes),
                "No previous event",
                ["#1 begins the recording"],
            )]
        } else {
            let previous = Seq::new(at.get() - 1);
            match read(reader, previous) {
                Ok(before) => changes(&before, &view, &positions)?,
                // absent-ok: preserve readable current values without quoting
                // private decoder details from an unavailable comparison.
                Err(_) => vec![Row::new(
                    Item::Recorded(Entry::Changes),
                    &format!("#{previous} → #{at}"),
                    ["Previous settings unavailable"],
                )],
            }
        };
        Ok(Self { values, changes })
    }
}

pub(super) struct Reply {
    ticket: Ticket<()>,
    result: Result<Projection>,
}

struct Dialog {
    position: Position,
    caller: Panel,
    saved: Option<Journal>,
    values: Browser,
    changes: Browser,
    prior: Option<(Browser, Browser)>,
    comparing: bool,
}

impl Dialog {
    /// Keep one pair of return anchors across any number of overlapping
    /// appends. Only the empty browsers can be drawn or activated meanwhile.
    fn reload(&mut self) {
        if self.prior.is_none() {
            let hold = |browser: &mut Browser| {
                let mut loading = Browser::new(Vec::new(), READING);
                loading.inherit_filter(browser);
                std::mem::replace(browser, loading)
            };
            self.prior = Some((hold(&mut self.values), hold(&mut self.changes)));
        }
    }

    fn install(&mut self, result: Result<Projection>) {
        if let Some((mut values, mut changes)) = self.prior.take() {
            values.inherit_filter(&self.values);
            changes.inherit_filter(&self.changes);
            self.values = values;
            self.changes = changes;
        }
        if let Ok(projection) = result {
            self.values.replace(projection.values, "No settings");
            self.changes.replace(projection.changes, "No changes");
        } else {
            // Store errors can contain private paths. Leave the pin and
            // navigation intact for recovery at another event.
            self.values.replace(Vec::new(), "Settings unavailable");
            self.changes.replace(Vec::new(), "Settings unavailable");
        }
    }

    fn browser(&self) -> &Browser {
        if self.comparing {
            &self.changes
        } else {
            &self.values
        }
    }

    fn browser_mut(&mut self) -> &mut Browser {
        if self.comparing {
            &mut self.changes
        } else {
            &mut self.values
        }
    }

    fn origin(&self) -> Option<Seq> {
        match self.browser().selected()?.id {
            Item::Recorded(Entry::Layer(_, seq)) => seq,
            _ => None,
        }
    }

    fn draw(&mut self, ui: &mut Ui<'_, '_>, area: Rect) {
        const LABEL: &str = "Changes since previous event";
        let title = format!(
            "Recorded settings   N {}   H {}",
            self.position.applied, self.position.head
        );
        let border = Block::bordered()
            .title(format!(" {title} "))
            .style(ui.palette.accent);
        let inside = border.inner(area);
        ui.frame.render_widget(border, area);
        ui.tree.isolate(&title, area);
        let [bar, body, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
        ])
        .areas(inside);
        let [toggle, close] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(11)]).areas(bar);
        let mark = if self.comparing { 'x' } else { ' ' };
        ui.text(
            toggle,
            &format!(" x  [{mark}] {LABEL}"),
            ui.palette.bar.bold(),
        );
        let mut node = Node::new(Id::Recorded(Control::Toggle), Role::Checkbox, LABEL, toggle)
            .bind(&[Action::Toggle], false);
        node.checked = Some(self.comparing);
        ui.tree.add(Id::Dialog, node);
        ui.button(
            Id::Dialog,
            Id::Recorded(Control::Close),
            " Esc Close",
            close,
            false,
        );

        let label = if self.comparing {
            "Changes"
        } else {
            "Recorded"
        };
        self.browser_mut().draw(ui, body, label);
        if self.browser().focus() == Focus::Filter {
            ui.text(footer, " Enter Apply   Esc Cancel", ui.palette.bar);
        } else if let Some(seq) = self.origin() {
            ui.button(
                Id::Dialog,
                Id::Recorded(Control::Origin),
                &format!(" o Open event #{seq} in Journal"),
                footer,
                false,
            );
        } else {
            ui.text(footer, " ↑↓ Move   Tab Focus   / Filter", ui.palette.muted);
        }
    }
}

#[derive(Default)]
pub(super) struct Recorded {
    reads: Reads<()>,
    dialog: Option<Box<Dialog>>,
}

impl Recorded {
    /// Includes the temporary Journal visit with a return to this dialog.
    pub(super) fn active(&self) -> bool {
        self.dialog.is_some()
    }

    pub(super) fn visible(&self) -> bool {
        self.dialog.as_ref().is_some_and(|d| d.saved.is_none())
    }

    pub(super) fn browser(&self) -> Option<&Browser> {
        self.dialog
            .as_ref()
            .filter(|d| d.saved.is_none())
            .map(|d| d.browser())
    }

    pub(super) fn browser_mut(&mut self) -> Option<&mut Browser> {
        self.dialog
            .as_mut()
            .filter(|d| d.saved.is_none())
            .map(|d| d.browser_mut())
    }

    pub(super) fn draw(&mut self, ui: &mut Ui<'_, '_>, area: Rect) -> bool {
        if let Some(dialog) = &mut self.dialog
            && dialog.saved.is_none()
        {
            dialog.draw(ui, area);
            return true;
        }
        false
    }

    pub(super) fn key(&self, key: KeyCode) -> Option<(Id, Action)> {
        if key == KeyCode::Char('b') {
            return Some((Id::Recorded(Control::Open), Action::Activate));
        }
        if !self.visible() {
            return None;
        }
        Some(match key {
            KeyCode::Char('x') => (Id::Recorded(Control::Toggle), Action::Toggle),
            KeyCode::Char('o') => (Id::Recorded(Control::Origin), Action::Activate),
            KeyCode::Esc => (Id::Recorded(Control::Close), Action::Activate),
            _ => return None,
        })
    }

    pub(super) fn close(&mut self) {
        self.reads.cancel();
        self.dialog = None;
    }

    pub(super) fn sync(&mut self, position: Option<&Position>, panel: Panel) {
        let Some(dialog) = &self.dialog else { return };
        let owner = if dialog.saved.is_some() {
            Panel::Journal
        } else {
            dialog.caller
        };
        if position != Some(&dialog.position) || panel != owner {
            self.close();
        }
    }
}

impl App {
    fn open_recorded(&mut self) {
        let Some(position) = self.history.position() else {
            return;
        };
        self.recorded.dialog = Some(Box::new(Dialog {
            position: position.clone(),
            caller: self.panel,
            saved: None,
            values: Browser::new(Vec::new(), READING),
            changes: Browser::new(Vec::new(), READING),
            prior: None,
            comparing: false,
        }));
        self.recorded.reads.request_at_pin(position, ());
        self.start_recorded_read();
    }

    /// An append can arrive while a filter edit or a read is in flight.
    /// A fixed pin only needs a new header. Following needs a new projection.
    pub(super) fn observe_recorded_head(&mut self) {
        let (Some(position), Some(dialog)) = (self.history.position(), &mut self.recorded.dialog)
        else {
            return;
        };
        if dialog.position.same_pin(position) {
            dialog.position.head = position.head;
            return;
        }
        if !self.history.following() {
            return;
        }
        dialog.position.clone_from(position);
        dialog.reload();
        self.recorded.reads.request_at_pin(position, ());
        self.start_recorded_read();
    }

    fn start_recorded_read(&mut self) {
        if let Some((ticket, reader)) = self.recorded.reads.next(&self.history) {
            self.jobs.spawn_blocking(move || {
                let result = Projection::read(&reader, ticket.position.applied);
                Ok(Completion::Recorded(Box::new(Reply { ticket, result })))
            });
        }
    }

    pub(super) fn complete_recorded(&mut self, reply: Reply) {
        if self.recorded.reads.finish(&self.history, &reply.ticket)
            && let Some(dialog) = &mut self.recorded.dialog
        {
            dialog.install(reply.result);
        }
        self.start_recorded_read();
    }

    pub(super) fn recorded_action(&mut self, request: &Request) -> bool {
        if matches!(request.id, Id::Back | Id::Recorded(Control::Open))
            && let Some(dialog) = &mut self.recorded.dialog
            && let Some(saved) = dialog.saved.take()
        {
            self.panel = dialog.caller;
            self.swap_journal(saved);
            if self.panel == Panel::Resolved {
                // N may have advanced while only Journal was on screen.
                self.open_resolved();
            }
            return true;
        }
        match request.id {
            Id::Recorded(Control::Open) => self.open_recorded(),
            Id::Recorded(Control::Close) => self.recorded.close(),
            Id::Recorded(Control::Toggle) => {
                if let Some(dialog) = &mut self.recorded.dialog {
                    dialog.comparing = !dialog.comparing;
                }
            }
            Id::Recorded(Control::Origin) | Id::Row(Item::Recorded(Entry::Layer(_, Some(_))))
                if request.action == Action::Activate =>
            {
                if let Some(mut dialog) = self.recorded.dialog.take() {
                    if let Id::Row(id) = &request.id
                        && dialog.browser().selected().is_none_or(|row| &row.id != id)
                    {
                        dialog.browser_mut().act(&request.id, Action::Focus);
                    }
                    if let Some(seq) = dialog.origin() {
                        dialog.saved = Some(self.open_layer(seq));
                    }
                    self.recorded.dialog = Some(dialog);
                }
            }
            _ => return false,
        }
        true
    }
}
