//! Explicit, offline package command previews (#1642).
//!
//! One host read can run at a time. A pending replacement belongs to the
//! current draft only. Every edit and cancellation retires its generation.

mod draft;
mod host;
#[cfg(test)]
pub(super) mod tests;

use std::collections::BTreeMap;

use anyhow::Result;
use crossterm::event::Event;
use ratatui::layout::{Constraint, Layout, Rect};
use tokio::task::JoinSet;
use verona_config::packages::PackageFile;
use verona_types::{AbsolutePath, resource::ResourceLabel};

use super::{Action, Browser, Completion, Id, Item, Panel, Ui};
use draft::{Draft, Transition};
use host::{Catalog, Contract, Outcome, Selection};

type Jobs = JoinSet<Result<Completion>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Control {
    Open,
    Input,
    Previous,
    Next,
    Format,
    Placement,
    Clear,
    Omit,
    Null,
    Check,
    Back,
    Review,
}

struct Ticket {
    project: AbsolutePath,
    root: PackageFile,
    serial: u64,
    selection: Option<Selection>,
}

struct Work {
    ticket: Ticket,
    text: String,
}

pub(super) struct Reply {
    ticket: Ticket,
    outcome: Outcome,
}

pub(super) struct Preview {
    pub(super) root: Option<PackageFile>,
    pub(super) browser: Browser,
    contracts: BTreeMap<ResourceLabel, Contract>,
    draft: Option<Draft>,
    serial: u64,
    running: bool,
    queued: Option<Work>,
}

impl Preview {
    pub(super) fn new() -> Self {
        Self {
            root: None,
            browser: Browser::new(Vec::new(), "Use --packages DIR"),
            contracts: BTreeMap::new(),
            draft: None,
            serial: 0,
            running: false,
            queued: None,
        }
    }

    fn invalidate(&mut self) {
        self.serial += 1;
        self.queued = None;
    }

    pub(super) fn open(&mut self, panel: Panel, project: Option<&AbsolutePath>, jobs: &mut Jobs) {
        self.invalidate();
        self.draft = None;
        self.contracts.clear();
        if panel != Panel::Preview {
            self.browser = Browser::new(Vec::new(), "Use --packages DIR");
            return;
        }
        if self.root.is_none() {
            self.browser.replace(Vec::new(), "Use --packages DIR");
            return;
        }
        // The project can finish opening after the user has begun a filter.
        self.browser.replace(Vec::new(), "Reading packages…");
        self.request(project, jobs);
    }

    fn request(&mut self, project: Option<&AbsolutePath>, jobs: &mut Jobs) {
        let (Some(project), Some(root)) = (project, self.root.as_ref()) else {
            return;
        };
        self.queued = Some(Work {
            ticket: Ticket {
                project: project.clone(),
                root: root.clone(),
                serial: self.serial,
                selection: self.draft.as_ref().map(|draft| draft.selection.clone()),
            },
            text: self
                .draft
                .as_ref()
                .map_or_else(String::new, Draft::document),
        });
        self.start(jobs);
    }

    fn start(&mut self, jobs: &mut Jobs) {
        if self.running {
            return;
        }
        let Some(Work { ticket, text }) = self.queued.take() else {
            return;
        };
        self.running = true;
        jobs.spawn_blocking(move || {
            let outcome = host::read(
                &ticket.project,
                &ticket.root,
                ticket.selection.as_ref(),
                &text,
            )
            // A failed scan may identify a protected path or an invalid private file.
            .unwrap_or(Outcome::Unavailable);
            Ok(Completion::Preview(Box::new(Reply { ticket, outcome })))
        });
    }

    pub(super) fn complete(
        &mut self,
        reply: Reply,
        project: Option<&AbsolutePath>,
        jobs: &mut Jobs,
    ) {
        self.running = false;
        self.start(jobs);
        let ticket = reply.ticket;
        if ticket.serial != self.serial
            || Some(&ticket.project) != project
            || Some(&ticket.root) != self.root.as_ref()
            || ticket.selection.as_ref() != self.draft.as_ref().map(|d| &d.selection)
        {
            return;
        }
        if let Some(draft) = self.draft.as_mut() {
            if matches!(reply.outcome, Outcome::Unavailable) {
                self.browser.replace(Vec::new(), "Reload with p");
                self.contracts.clear();
            }
            draft.receive(reply.outcome);
        } else {
            let (rows, contracts) = match reply.outcome {
                Outcome::List(Catalog { rows, contracts }) => (rows, contracts),
                // Indistinguishable empty, hidden, invalid and inaccessible roots.
                _ => (Vec::new(), BTreeMap::new()),
            };
            self.browser.replace(rows, "No visible commands");
            self.contracts = contracts;
        }
    }

    pub(super) fn begin(&mut self, label: &ResourceLabel) {
        if let Some(contract) = self.contracts.get(label) {
            self.draft = Some(Draft::new(contract.clone()));
            self.invalidate();
        }
    }

    pub(super) fn modal(&self) -> bool {
        self.draft.is_some()
    }

    pub(super) fn binding(&self, event: &Event) -> Option<(Id, Action)> {
        self.draft.as_ref()?.binding(event)
    }

    pub(super) fn edit(&mut self, event: &Event) {
        if self.draft.as_mut().is_some_and(|draft| draft.edit(event)) {
            self.invalidate();
        }
    }

    pub(super) fn act(
        &mut self,
        control: Control,
        action: Action,
        project: Option<&AbsolutePath>,
        jobs: &mut Jobs,
    ) {
        if control == Control::Open {
            if let Some(Item::Package(label)) = self.browser.selected().map(|row| row.id.clone()) {
                self.begin(&label);
            }
            return;
        }
        let Some(draft) = self.draft.as_mut() else {
            return;
        };
        match draft.act(control, action) {
            Transition::Dismiss => {
                self.invalidate();
                self.draft = None;
            }
            Transition::Check => {
                self.invalidate();
                self.request(project, jobs);
            }
            Transition::Edited => self.invalidate(),
            Transition::Keep => {}
        }
    }

    pub(super) fn draw(&mut self, ui: &mut Ui<'_, '_>, area: Rect) {
        if let Some(draft) = &mut self.draft {
            draft.draw(ui, area);
        }
    }

    pub(super) fn status(&self, ui: &mut Ui<'_, '_>, status: Rect) {
        let (label, area) = if self.browser.selected().is_some() {
            let [edit, rest] =
                Layout::horizontal([Constraint::Length(20), Constraint::Fill(1)]).areas(status);
            ui.button(
                Id::Window,
                Id::Draft(Control::Open),
                "  Enter Edit draft",
                edit,
                false,
            );
            ("  p Reload   / Filter   Tab Details", rest)
        } else if self.root.is_some() {
            ("  p Reload   / Filter   g Guide", status)
        } else {
            ("  Use verona tui --packages DIR to select a source", status)
        };
        ui.text(area, label, ui.palette.bar);
        ui.tree.add(
            Id::Window,
            super::Node::new(Id::Status, super::Role::Status, label, area),
        );
    }
}
