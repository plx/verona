//! Discover and open project sessions without a writer (#1636).

use anyhow::Result;
use ratatui::layout::{Constraint, Layout, Rect};
use tokio::task::JoinSet;
use verona_config::paths::ProjectDataPaths;
use verona_core::api::{ApiError, SessionReader};
use verona_model::{
    id::{ProjectId, Seq, SessionId},
    state::SessionStatus,
};
use verona_types::AbsolutePath;

use super::{Action, Browser, Completion, Focus, Id, Item, Row, Ui, safe};
use crate::{
    inspect,
    sessions::{find_current, project_paths},
};

/// The readable prefix can contain private text from a Git origin URL.
/// Show only the 16 hex digits emitted by `ProjectSource::project_id`. A
/// recorded `ProjectId` can be any string, so never fall back to its text.
pub(super) fn project_label(project: &ProjectId) -> String {
    let id = project.as_str();
    let digest = id.rsplit_once('-').map_or(id, |(_, suffix)| suffix);
    if digest.len() == 16 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        format!("Project …{digest}")
    } else {
        "Project unavailable".into()
    }
}

/// A reader pins neither a writer lease nor a live subscription. All of
/// the summary's counts describe precisely the head sampled on open.
pub(super) struct Opened {
    pub project: ProjectId,
    pub reader: SessionReader,
    pub head: Seq,
}

impl Opened {
    fn summary(&self) -> Row {
        let id = self.reader.id();
        let mut details = vec![
            format!("Journal head {}", self.head),
            format!("Session {id}"),
            project_label(&self.project),
        ];
        let title = if let Ok(state) = self.reader.state_at(self.head) {
            let status = if state.session.is_sealed() {
                "Sealed · history only"
            } else {
                "Active · read only"
            };
            details.push(status.to_owned());
            details.push(format!(
                "Model invocations {}",
                state.invocations.records().count()
            ));
            details.push(format!(
                "Tool operations {}",
                state.operations.records().count()
            ));
            state
                .session
                .title
                .unwrap_or_else(|| "Untitled session".into())
        } else {
            // A later unsupported event can prevent replay. Keep the reader
            // for history and never send decoder details to the terminal.
            details.push("Could not replay through this head.".into());
            "Summary unavailable".into()
        };
        Row::new(Item::Session(id), &title, details)
    }
}

struct Listing {
    rows: Vec<Row>,
    incomplete: bool,
}

fn list(project: &ProjectDataPaths) -> Result<Listing> {
    let found = find_current(project)?;
    let incomplete = !found.unreadable.is_empty();
    let mut rows = Vec::new();
    for record in found.rows {
        let id = record.session_id;
        let status = record.status.map_or("unknown", SessionStatus::as_str);
        let name = safe(record.title.as_deref().unwrap_or("Untitled session"));
        let note = if record.status == Some(SessionStatus::Sealed) {
            "Sealed · history only"
        } else {
            "Open to inspect without resuming"
        };
        rows.push(Row::new(
            Item::Session(id),
            &format!("{status}  {name}  {id}"),
            [
                format!("Journal head {}", record.head),
                format!("Session {id}"),
                note.into(),
            ],
        ));
    }
    for id in found.unfinished {
        rows.push(Row::new(
            Item::Session(id),
            &format!("Unfinished  {id}"),
            ["No committed events. Refresh if creation finishes."],
        ));
    }
    // A path or decoder diagnostic can include private data. Show exactly
    // which recording failed and how that affects the order.
    for (id, _) in found.unreadable {
        rows.push(Row::new(
            Item::Session(id),
            &format!("Unreadable  {id}"),
            ["Last use unknown. The newest session cannot be determined."],
        ));
    }
    Ok(Listing { rows, incomplete })
}

enum Data {
    List(Listing),
    Summary(Opened, Row),
}

fn load(project: &ProjectDataPaths, id: Option<SessionId>) -> Result<Data> {
    let Some(id) = id else {
        return list(project).map(Data::List);
    };
    let reader = inspect::session_reader(project, id)?;
    let head = reader.head()?;
    let opened = Opened {
        project: project.id().clone(),
        reader,
        head,
    };
    let row = opened.summary();
    Ok(Data::Summary(opened, row))
}

pub(super) struct Reply {
    generation: u64,
    id: Option<SessionId>,
    project: Option<ProjectId>,
    result: Result<Data>,
}

pub(super) struct Sessions {
    list: Browser,
    summary: Browser,
    opened: Option<Opened>,
    project: Option<ProjectId>,
    target: Option<SessionId>,
    back_to: Option<SessionId>,
    listed: bool,
    incomplete: bool,
    generation: u64,
    busy: bool,
}

impl Sessions {
    pub(super) fn new(id: Option<SessionId>) -> Self {
        Self {
            list: Browser::new(Vec::new(), "Reading sessions…"),
            summary: Browser::new(Vec::new(), "Opening session…"),
            opened: None,
            project: None,
            target: id,
            back_to: id,
            listed: false,
            incomplete: false,
            generation: 0,
            busy: false,
        }
    }

    pub(super) fn browser(&self) -> &Browser {
        if self.target.is_some() {
            &self.summary
        } else {
            &self.list
        }
    }

    pub(super) fn browser_mut(&mut self) -> &mut Browser {
        if self.target.is_some() {
            &mut self.summary
        } else {
            &mut self.list
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.busy
    }

    pub(super) fn in_summary(&self) -> bool {
        self.target.is_some()
    }

    pub(super) fn opened(&self) -> Option<&Opened> {
        self.opened.as_ref()
    }

    /// Bind Resume to both identities as observed on the read worker, even
    /// for a row whose summary cannot be decoded (#1647).
    pub(super) fn selected_recording(&self) -> Option<(SessionId, &ProjectId)> {
        let session = if let Some(id) = self.target {
            id
        } else {
            let Item::Session(id) = self.list.selected()?.id else {
                return None;
            };
            id
        };
        Some((session, self.project.as_ref()?))
    }

    /// Select the recording that just opened, even when Start was invoked
    /// from another summary. Read its summary from this writer's reader.
    /// Returning to the list must discover the new recording too (#1646).
    pub(super) fn show_writer(&mut self, opened: Opened, jobs: &mut JoinSet<Result<Completion>>) {
        let id = Some(opened.reader.id());
        let generation = self.generation + 1;
        *self = Self {
            generation,
            busy: true,
            ..Self::new(id)
        };
        jobs.spawn_blocking(move || {
            let row = opened.summary();
            Ok(Completion::Sessions(Box::new(Reply {
                generation,
                id,
                project: Some(opened.project.clone()),
                result: Ok(Data::Summary(opened, row)),
            })))
        });
    }

    pub(super) fn title(&self) -> &'static str {
        if self.in_summary() {
            "Summary"
        } else {
            "Sessions"
        }
    }

    /// At most one running read. While it runs keep only the most recent
    /// intention, including Back or opening the same ID a second time.
    pub(super) fn refresh(&mut self, cwd: &AbsolutePath, jobs: &mut JoinSet<Result<Completion>>) {
        self.generation += 1;
        if !self.busy {
            self.busy = true;
            let id = self.target;
            let generation = self.generation;
            let project = cwd.clone();
            jobs.spawn_blocking(move || {
                let (project, result) = match project_paths(&project) {
                    Ok(paths) => (Some(paths.id().clone()), load(&paths, id)),
                    Err(error) => (None, Err(error)),
                };
                Ok(Completion::Sessions(Box::new(Reply {
                    generation,
                    id,
                    project,
                    result,
                })))
            });
        }
    }

    pub(super) fn act(
        &mut self,
        id: &Id,
        cwd: &AbsolutePath,
        jobs: &mut JoinSet<Result<Completion>>,
    ) {
        match id {
            Id::Open => {
                let Some(Item::Session(session)) = self.list.selected().map(|row| &row.id) else {
                    return;
                };
                self.target = Some(*session);
                self.summary = Browser::new(Vec::new(), "Opening session…");
            }
            Id::Back => {
                self.opened = None;
                self.target = None;
                if self.listed {
                    self.generation += 1;
                    return;
                }
            }
            _ => {}
        }
        self.refresh(cwd, jobs);
    }

    /// Return false to schedule the newer request after discarding a stale one.
    pub(super) fn complete(&mut self, reply: Reply) -> bool {
        self.busy = false;
        if reply.generation != self.generation || reply.id != self.target {
            return false;
        }
        if self.project != reply.project {
            self.listed = false;
        }
        self.project = reply.project;
        match reply.result {
            Ok(Data::List(listing)) => {
                self.listed = true;
                self.incomplete = listing.incomplete;
                self.list.replace(listing.rows, "No sessions yet");
                if let Some(id) = self.back_to.take()
                    && self.list.focus() == Focus::List
                    && !self.list.filtered()
                {
                    self.list.act(&Id::Row(Item::Session(id)), Action::Focus);
                }
            }
            Ok(Data::Summary(opened, row)) => {
                self.opened = Some(opened);
                self.summary.replace(vec![row], "No summary");
            }
            // Project paths, storage errors and private payloads stay out
            // of cells, filters, semantic labels and diagnostics.
            Err(error) => {
                if let Some(id) = self.target {
                    self.opened = None;
                    let label =
                        if matches!(error.downcast_ref::<ApiError>(), Some(ApiError::Missing(_))) {
                            "Unfinished session"
                        } else {
                            "Missing or unreadable"
                        };
                    self.summary.replace(
                        vec![Row::new(
                            Item::Session(id),
                            label,
                            [
                                format!("Session {id}"),
                                "Refresh or return to the list.".into(),
                            ],
                        )],
                        label,
                    );
                } else {
                    self.incomplete = false;
                    self.list.replace(Vec::new(), "Cannot list sessions");
                }
            }
        }
        true
    }

    pub(super) fn footer(&self, ui: &mut Ui<'_, '_>, area: Rect, paste: bool) {
        let [primary, refresh, note] = Layout::horizontal([
            Constraint::Length(13),
            Constraint::Length(13),
            Constraint::Fill(1),
        ])
        .areas(area);
        ui.text(area, "", ui.palette.bar);
        if self.in_summary() {
            ui.button(Id::Window, Id::Back, " Esc Back", primary, false);
        } else if self.list.selected().is_some() {
            ui.button(Id::Window, Id::Open, " Enter Open", primary, false);
        }
        ui.button(Id::Window, Id::Refresh, " r Refresh", refresh, false);
        let label = if paste {
            "Paste ignored outside an editor"
        } else if self.busy {
            "Reading…"
        } else if self.opened.is_some() {
            "j Journal   e Resolved"
        } else if self.incomplete && !self.in_summary() {
            "Unreadable · newest unknown"
        } else {
            "↑↓ Move   / Filter   Tab Focus"
        };
        ui.text(note, label, ui.palette.bar);
        ui.tree.add(
            Id::Window,
            super::Node::new(Id::Status, super::Role::Status, label, note),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{KeyCode, Panel, tests::Client};
    use verona_model::id::{IdGen, SystemIdGen};

    #[test]
    fn project_labels_show_only_a_complete_digest() {
        for id in ["0123456789abcdef", "private-name-0123456789abcdef"] {
            assert_eq!(project_label(&id.into()), "Project …0123456789abcdef");
        }
        for id in [
            "",
            "private/name",
            "private-abc",
            "private-0123456789abcdeg",
            "private-00123456789abcdef",
        ] {
            assert_eq!(project_label(&id.into()), "Project unavailable");
        }
    }

    fn listing(x: SessionId, y: SessionId) -> Vec<Row> {
        vec![
            Row::new(Item::Session(x), "Alpha", ["first"]),
            Row::new(Item::Session(y), "Beta", ["second"]),
        ]
    }

    #[test]
    fn a_list_reply_cannot_end_an_in_progress_filter_edit() {
        let (x, y) = (SystemIdGen.next_id(), SystemIdGen.next_id());
        for result in [
            Ok(Data::List(Listing {
                rows: listing(x, y),
                incomplete: false,
            })),
            Err(anyhow::anyhow!("private details")),
        ] {
            let mut client = Client::new(60, 18);
            client.key(KeyCode::Char('s'));
            // Back from an explicit --session ID has a preferred row,
            // but the user can start searching before that list arrives.
            client.app.sessions.back_to = Some(y);
            client.key(KeyCode::Char('/'));
            client.key(KeyCode::Char('a'));
            let generation = client.app.sessions.generation;
            assert!(client.app.sessions.complete(Reply {
                generation,
                id: None,
                project: None,
                result,
            }));
            client.draw();
            assert_eq!(client.focus(), &Id::Filter);
            client.key(KeyCode::Char('q'));
            assert!(client.app.browser().selected().is_none());
            client.key(KeyCode::Esc);
            assert!(!client.app.browser().filtered());
        }
    }

    #[test]
    fn a_refresh_keeps_the_selection_and_filter_cancel_target_by_id() {
        let mut client = Client::new(60, 18);
        let (x, y) = (SystemIdGen.next_id(), SystemIdGen.next_id());
        client.app.sessions.list.replace(listing(x, y), "");
        client.key(KeyCode::Char('s'));
        client.click(5, 6);
        let expected = Id::Row(Item::Session(y));
        assert_eq!(client.focus(), &expected);
        client.key(KeyCode::Char('/'));
        client.key(KeyCode::Char('l'));
        let mut rows = listing(x, y);
        rows.reverse();
        client.app.sessions.list.replace(rows, "");
        client.draw();
        assert_eq!(
            client.app.browser().selected().unwrap().id,
            Item::Session(x)
        );
        client.key(KeyCode::Esc);
        assert_eq!(client.focus(), &expected);
        client.key(KeyCode::Char('g'));
        client.key(KeyCode::Char('s'));
        assert_eq!(client.focus(), &expected);
    }

    #[test]
    fn a_late_read_cannot_replace_a_newer_session_or_reopen_the_same_one() {
        let root = tempfile::tempdir().unwrap();
        let mut client = Client::new(96, 28);
        let (x, y) = (SystemIdGen.next_id(), SystemIdGen.next_id());
        client.app.project = Some(AbsolutePath::try_from(root.path().to_path_buf()).unwrap());
        client.app.panel = Panel::Sessions;
        client.app.sessions.list.replace(listing(x, y), "");
        client.app.sessions.listed = true;
        // Hold the single worker so that all requests remain in memory.
        client.app.sessions.busy = true;
        client.draw();
        client.key(KeyCode::Enter);
        let first = client.app.sessions.generation;
        assert_eq!(client.app.sessions.target, Some(x));
        client.key(KeyCode::Esc);
        client.key(KeyCode::Down);
        let button = client.tree().node(&Id::Open).unwrap().bounds;
        client.click(button.x, button.y);
        assert_eq!(client.app.sessions.target, Some(y));
        let stale = || Reply {
            generation: first,
            id: Some(x),
            project: None,
            result: Err(anyhow::anyhow!("private details")),
        };
        assert!(!client.app.sessions.complete(stale()));
        assert!(client.app.browser().selected().is_none());

        client.app.sessions.busy = true;
        client.key(KeyCode::Esc);
        assert_eq!(client.focus(), &Id::Row(Item::Session(y)));
        client.key(KeyCode::Up);
        client.key(KeyCode::Enter);
        for _ in 0..20 {
            client.key(KeyCode::Char('r'));
        }
        assert!(client.app.jobs.is_empty());
        assert_eq!(client.app.sessions.target, Some(x));
        assert!(!client.app.sessions.complete(stale()));
        assert!(client.app.browser().selected().is_none());
        let current = Reply {
            generation: client.app.sessions.generation,
            ..stale()
        };
        assert!(client.app.sessions.complete(current));
        client.draw();
        assert!(
            client
                .tree()
                .nodes
                .iter()
                .all(|n| !n.name.contains("private"))
        );
        assert!(client.line(5).contains("Missing"));
    }
}
