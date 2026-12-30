//! Project-local session discovery, summaries and headless continuation (#294).

use anyhow::{Context, Result};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::Write, path::PathBuf};
use verona_config::{
    paths::{ProjectDataPaths, StorageLayout},
    personal::ProjectIdentity,
};
use verona_model::id::{Seq, SessionId};
use verona_model::state::SessionStatus;
use verona_store::{
    catalog::{Catalog, CatalogFact, CatalogIndexer, ModelIndexer, SessionRecord},
    journal::{Journal, SqliteJournal},
    layout::{ProjectStore, catalog_file, session_file, sessions_dir},
    projections::open_if_created,
    schema::StoreOptions,
};
use verona_types::escape::Escaped;

use crate::{Exit, args::LoggingArgs, output::write_json};

#[derive(Debug, Args)]
pub(crate) struct SessionsArgs {
    /// Select the project containing this working directory.
    #[arg(short = 'C', long, global = true, value_name = "DIR")]
    cwd: Option<PathBuf>,
    /// Print JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// List sessions by most recent use.
    List {
        /// Include sessions with this lifecycle status.
        #[arg(long)]
        status: Option<Status>,
        /// Match a case-insensitive substring of the recorded title.
        #[arg(long)]
        title: Option<String>,
        /// Return at most this many sessions.
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Show the recorded project, history frontier and activity counts.
    Show { id: SessionId },
    /// Continue an active session with a new prompt.
    Resume {
        /// Select a session by its recorded ID.
        #[arg(required_unless_present = "latest", conflicts_with = "latest")]
        id: Option<SessionId>,
        /// Select the most recently used active session.
        #[arg(long)]
        latest: bool,
        /// The next prompt. Omit it or pass - to read standard input.
        #[arg(long, allow_hyphen_values = true)]
        prompt: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Status {
    Active,
    Sealed,
}

impl From<Status> for SessionStatus {
    fn from(status: Status) -> Self {
        match status {
            Status::Active => Self::Active,
            Status::Sealed => Self::Sealed,
        }
    }
}

fn record(row: &SessionRecord) -> Value {
    json!({
        "session":row.session_id, "title":row.title,
        "status":row.status.map(SessionStatus::as_str), "head":row.head,
        "created_at_ms":row.created_at,
        "last_used_at_ms":row.last_used_at, "working_directory":row.working_dir,
    })
}

pub(crate) fn project_paths(cwd: &verona_types::AbsolutePath) -> Result<ProjectDataPaths> {
    Ok(StorageLayout::from_env()?.project_data(&ProjectIdentity::resolve(cwd)?)?)
}

pub(crate) fn run(args: &SessionsArgs, logging: &LoggingArgs) -> Result<Exit> {
    let cwd = crate::settings::working_directory(args.cwd.as_deref())?;
    let project = project_paths(&cwd)?;
    match &args.command {
        Some(Action::Show { id }) => {
            show(&project, *id, args.json, &mut std::io::stdout().lock())?;
            return Ok(Exit::Success);
        }
        Some(Action::Resume {
            id: Some(id),
            prompt,
            ..
        }) => {
            return crate::run::resume(
                *id,
                cwd.into_path_buf(),
                prompt.clone(),
                args.json,
                logging,
            );
        }
        _ => {}
    }
    let mut rows = find_current(&project)?.newest_first()?;
    if let Some(Action::Resume { prompt, .. }) = &args.command {
        let id = rows
            .iter()
            .find(|r| r.status == Some(SessionStatus::Active))
            .context("this project has no active sessions")?
            .session_id;
        return crate::run::resume(id, cwd.into_path_buf(), prompt.clone(), args.json, logging);
    }
    if let Some(Action::List {
        status,
        title,
        limit,
    }) = &args.command
    {
        let needle = title.as_deref().map(str::to_lowercase);
        rows.retain(|r| {
            status.is_none_or(|s| r.status == Some(s.into()))
                && needle.as_ref().is_none_or(|t| {
                    r.title
                        .as_ref()
                        .is_some_and(|s| s.to_lowercase().contains(t))
                })
        });
        if let Some(n) = limit {
            rows.truncate(*n);
        }
    }
    let mut out = std::io::stdout().lock();
    if args.json {
        write_json(&mut out, &rows.iter().map(record).collect::<Vec<_>>())?;
    } else {
        for r in rows {
            writeln!(
                out,
                "{}  {}  {}",
                r.session_id,
                r.status.map_or("unknown", SessionStatus::as_str),
                Escaped::line(r.title.as_deref().unwrap_or_default())
            )?;
        }
    }
    Ok(Exit::Success)
}

/// A project's sessions as their journals stand.
pub(crate) struct CurrentSessions {
    /// The sessions with events, the most recently used first.
    pub(crate) rows: Vec<SessionRecord>,
    /// The sessions that could not be read, so their last use is unknown.
    pub(crate) unreadable: Vec<(SessionId, anyhow::Error)>,
    /// Journal files with no committed events. Excluded from command searches.
    pub(crate) unfinished: Vec<SessionId>,
}

impl CurrentSessions {
    /// Every session, the most recently used first. Fails if one could not
    /// be read, because it may be the newest.
    pub(crate) fn newest_first(self) -> Result<Vec<SessionRecord>> {
        match self.unreadable.into_iter().next() {
            Some((id, error)) => Err(error.context(format!("reading session {id}"))),
            None => Ok(self.rows),
        }
    }

    /// The IDs of every session in the order to search them, with those that
    /// could not be read last.
    pub(crate) fn search_order(self) -> Vec<SessionId> {
        let readable = self.rows.into_iter().map(|row| row.session_id);
        readable
            .chain(self.unreadable.into_iter().map(|(id, _)| id))
            .collect()
    }
}

/// Finds a project's sessions for a read-only command.
///
/// A committed journal is authoritative even if its later catalog update
/// failed. Reconcile into memory so the command can run on a read-only
/// project and leaves the catalog as it is.
pub(crate) fn find_current(project: &ProjectDataPaths) -> Result<CurrentSessions> {
    let mut found = CurrentSessions {
        rows: Vec::new(),
        unreadable: Vec::new(),
        unfinished: Vec::new(),
    };
    let sessions = sessions_dir(project.dir());
    let reading_sessions = || format!("reading {}", sessions.display());
    if !sessions.try_exists().with_context(reading_sessions)? {
        return Ok(found);
    }
    let options = StoreOptions::default();
    let catalog = catalog_file(project.dir());
    let reading_catalog = || format!("reading the catalog in {}", project.dir().display());
    let mut cached = BTreeMap::new();
    if catalog.try_exists().with_context(reading_catalog)? {
        let records = open_if_created(&catalog, &options)
            .map_err(anyhow::Error::from)
            // The catalog has no tables yet if another process is creating it
            // or was killed while it did. It lists nothing then, and the scan
            // below still finds every session.
            .and_then(|conn| Ok(conn.as_ref().map(Catalog::read_sessions).transpose()?))
            .with_context(reading_catalog)?;
        cached.extend(records.into_iter().flatten().map(|r| (r.session_id, r)));
    }
    for id in ProjectStore::session_ids_in(project.dir()).with_context(reading_sessions)? {
        match read_current(project, id, cached.remove(&id), &options) {
            Ok(Some(row)) => found.rows.push(row),
            Ok(None) => found.unfinished.push(id),
            Err(error) => found.unreadable.push((id, error)),
        }
    }
    found
        .rows
        .sort_by_key(|r| std::cmp::Reverse((r.last_used_at, r.session_id)));
    Ok(found)
}

/// Brings the catalog's row for one session up to its journal's head, or
/// returns `None` for a session without events or one whose creation never
/// finished.
fn read_current(
    project: &ProjectDataPaths,
    id: SessionId,
    cached: Option<SessionRecord>,
    options: &StoreOptions,
) -> Result<Option<SessionRecord>> {
    let file = session_file(&id);
    let Some(journal) = SqliteJournal::open_if_created(&project.dir().join(&file), options)? else {
        return Ok(None);
    };
    let head = journal.head(&id)?;
    if head == Seq::ZERO {
        return Ok(None);
    }
    let mut row = cached.filter(|r| r.head <= head).unwrap_or(SessionRecord {
        session_id: id,
        file,
        head: Seq::ZERO,
        created_at: None,
        last_used_at: None,
        status: None,
        title: None,
        working_dir: None,
    });
    if row.head != head {
        for event in journal.read(&id, row.head)? {
            anyhow::ensure!(
                row.head.next() == Some(event.seq),
                "gap in journal for session {id}"
            );
            for fact in ModelIndexer
                .facts(&event)
                .map_err(anyhow::Error::from_boxed)?
            {
                match fact {
                    CatalogFact::Status(s) => row.status = Some(s),
                    CatalogFact::Title(t) => row.title = Some(t),
                    CatalogFact::WorkingDir(d) => row.working_dir = Some(d),
                    CatalogFact::ClearWorkingDir => row.working_dir = None,
                    CatalogFact::Link { .. } => {} // Links do not affect the list columns.
                }
            }
            row.head = event.seq;
            row.created_at.get_or_insert(event.recorded_at);
            row.last_used_at = Some(event.recorded_at);
        }
    }
    Ok(Some(row))
}

fn show(
    project: &ProjectDataPaths,
    id: SessionId,
    json_output: bool,
    out: &mut impl Write,
) -> Result<()> {
    let state = crate::inspect::state_at(project, id, None)?;
    let status = if state.session.is_sealed() {
        SessionStatus::Sealed
    } else {
        SessionStatus::Active
    };
    let project = state.session.project.map(|p| p.assigned);
    let invocations = state.invocations.records().count();
    let operations = state.operations.records().count();
    if json_output {
        let summary = json!({
            "session":id, "title":state.session.title, "status":status.as_str(), "head":state.applied_through_seq,
            "last_used_at_ms":state.last_recorded_at, "project":project, "sealed":state.session.sealed.map(|s|s.sealed),
            "revision":state.head_revision_id, "epoch":state.epoch_id, "invocations":invocations,"operations":operations
        });
        write_json(out, &summary)?;
    } else {
        writeln!(
            out,
            "{id}  {status}  {}",
            Escaped::line(state.session.title.as_deref().unwrap_or_default())
        )?;
        writeln!(
            out,
            "Journal head {}\nModel invocations {invocations}\nTool operations {operations}",
            state.applied_through_seq.unwrap_or_default()
        )?;
        if let Some(dir) = project.and_then(|p| p.working_directory) {
            writeln!(out, "Directory {}", Escaped::line(dir.as_str()))?;
        }
    }
    Ok(())
}
