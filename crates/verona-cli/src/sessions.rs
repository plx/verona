//! Project-local session discovery, summaries and headless continuation (#294).

use anyhow::{Context, Result};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};
use std::{
    io::Write,
    path::{Path, PathBuf},
};
use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
use verona_model::id::SessionId;
use verona_store::{
    catalog::{Catalog, SessionRecord},
    layout::CATALOG_FILE,
    projections::open_read_only,
    schema::StoreOptions,
};

use crate::{Exit, args::LoggingArgs};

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
impl Status {
    fn name(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Sealed => "sealed",
        }
    }
}

fn record(row: &SessionRecord) -> Value {
    json!({
        "session":row.session_id, "title":row.title, "status":row.status, "head":row.head,
        "created_at_ms":row.created_at.map(|t|t.0),
        "last_used_at_ms":row.last_used_at.map(|t|t.0), "working_directory":row.working_dir,
    })
}

pub(crate) fn run(args: &SessionsArgs, logging: &LoggingArgs) -> Result<Exit> {
    let cwd = crate::settings::working_directory(args.cwd.as_deref())?;
    let project = StorageLayout::from_env()?.project_data(&ProjectIdentity::resolve(&cwd)?);
    match &args.command {
        Some(Action::Show { id }) => {
            show(project.dir(), *id, args.json, &mut std::io::stdout().lock())?;
            return Ok(Exit::Success);
        }
        Some(Action::Resume {
            id: Some(id),
            prompt,
            ..
        }) => {
            return crate::run::resume(*id, cwd, prompt.clone(), args.json, logging);
        }
        _ => {}
    }
    let file = project.dir().join(CATALOG_FILE);
    let mut rows = if file.try_exists()? {
        Catalog::read_sessions(&open_read_only(&file, &StoreOptions::default())?)?
    } else {
        Vec::new()
    };
    rows.retain(|r| r.created_at.is_some());
    rows.sort_by_key(|r| std::cmp::Reverse((r.last_used_at, r.session_id)));
    if let Some(Action::Resume { prompt, .. }) = &args.command {
        let id = rows
            .iter()
            .find(|r| r.status.as_deref() == Some("active"))
            .context("this project has no active sessions")?
            .session_id;
        return crate::run::resume(id, cwd, prompt.clone(), args.json, logging);
    }
    if let Some(Action::List {
        status,
        title,
        limit,
    }) = &args.command
    {
        let needle = title.as_deref().map(str::to_lowercase);
        rows.retain(|r| {
            status.is_none_or(|s| r.status.as_deref() == Some(s.name()))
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
        writeln!(
            out,
            "{}",
            json!(rows.iter().map(record).collect::<Vec<_>>())
        )?;
    } else {
        for r in rows {
            writeln!(
                out,
                "{}  {}  {}",
                r.session_id,
                r.status.as_deref().unwrap_or("unknown"),
                r.title.as_deref().unwrap_or_default()
            )?;
        }
    }
    Ok(Exit::Success)
}

fn show(project: &Path, id: SessionId, json_output: bool, out: &mut impl Write) -> Result<()> {
    let state = crate::inspect::state_at(project, id, None)?;
    let status = if state.session.is_sealed() {
        "sealed"
    } else {
        "active"
    };
    let project = state.session.project.map(|p| p.assigned);
    let invocations = state.invocations.records().count();
    let operations = state.operations.records().count();
    if json_output {
        let summary = json!({
            "session":id, "title":state.session.title, "status":status, "head":state.applied_through_seq,
            "last_used_at_ms":state.last_recorded_at, "project":project, "sealed":state.session.sealed.map(|s|s.sealed),
            "revision":state.head_revision_id, "epoch":state.epoch_id, "invocations":invocations,"operations":operations
        });
        writeln!(out, "{summary}")?;
    } else {
        writeln!(
            out,
            "{id}  {status}  {}",
            state.session.title.as_deref().unwrap_or_default()
        )?;
        writeln!(
            out,
            "Journal head {}\nModel invocations {invocations}\nTool operations {operations}",
            state.applied_through_seq.unwrap_or_default()
        )?;
        if let Some(dir) = project.and_then(|p| p.working_directory) {
            writeln!(out, "Directory {dir}")?;
        }
    }
    Ok(())
}
