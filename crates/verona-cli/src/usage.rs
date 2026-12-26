//! Read-only reports of recorded token counts and catalog-priced usage (#264).

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use clap::Args;
use verona_catalog::{
    model::Catalog,
    usage::{SessionUsage, UsageTotals},
};
use verona_config::{paths::StorageLayout, personal::ProjectIdentity};
use verona_core::{
    api::{ApiError, SessionReader},
    session::SessionEnv,
};
use verona_model::id::{ObjectRef, ProjectId, SessionId};
use verona_store::{
    journal::SqliteJournal,
    layout::{OBJECTS_DIR, ProjectStore, session_file, sessions_dir},
    objects::{FsObjectStore, ObjectStore},
    schema::StoreOptions,
};
use verona_telemetry::usage::UsageReport;
use verona_types::escape::Escaped;

use crate::{
    inspect::reading,
    output::write_json,
    settings::{
        self,
        catalog::{self, LoadError},
        providers::chat::Clients,
    },
};

#[derive(Debug, Args)]
pub(crate) struct UsageArgs {
    /// Include every stored project. The default is the current project.
    #[arg(long, conflicts_with_all = ["cwd", "session"])]
    all: bool,

    /// Resolve the project from this working directory.
    #[arg(short = 'C', long, value_name = "DIR")]
    cwd: Option<PathBuf>,

    /// Report only this session in the selected project.
    #[arg(long, value_name = "ID")]
    session: Option<SessionId>,

    /// Print the complete report as a JSON object.
    #[arg(long)]
    json: bool,
}

pub(crate) fn run(args: &UsageArgs, out: &mut impl Write) -> Result<()> {
    let layout = StorageLayout::from_env()?;
    let cwd = args.cwd.as_deref().unwrap_or(Path::new("."));
    let mut current = CurrentCatalog {
        layout: &layout,
        cwd,
        loaded: None,
    };
    let mut report = UsageReport::default();
    if args.all {
        let root = layout.project_data_root();
        let mut projects = Vec::new();
        match fs::read_dir(&root) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    if entry.file_type()?.is_dir() {
                        let id = entry.file_name().into_string().map_err(|_| {
                            anyhow::anyhow!("invalid project directory name in {}", root.display())
                        })?;
                        projects.push((ProjectId::new(id), entry.path()));
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("reading {}", root.display())),
        }
        projects.sort();
        for (id, path) in projects {
            add_project(&mut report, &mut current, &id, &path, None)?;
        }
    } else {
        let identity = ProjectIdentity::resolve(cwd)?;
        let project = layout.project_data(&identity)?;
        add_project(
            &mut report,
            &mut current,
            project.id(),
            project.dir(),
            args.session,
        )?;
    }
    if args.json {
        write_json(out, &report)?;
    } else {
        write_text(out, &report)?;
    }
    Ok(())
}

/// The catalog that a new session uses, which prices a session from before
/// sessions recorded theirs. It is loaded for the first such session, so that
/// the report does not need valid settings otherwise.
struct CurrentCatalog<'a> {
    layout: &'a StorageLayout,
    cwd: &'a Path,
    loaded: Option<Catalog>,
}

impl CurrentCatalog<'_> {
    fn get(&mut self) -> Result<&Catalog> {
        let catalog = if let Some(catalog) = self.loaded.take() {
            catalog
        } else {
            let cwd = settings::working_directory(Some(self.cwd))?;
            let (_, host) = settings::load(&cwd, self.layout, &[])?;
            let chat = Clients::load(&host)?;
            catalog::load(self.layout, &chat)
                .map_err(LoadError::with_file)?
                .catalog
        };
        Ok(self.loaded.insert(catalog))
    }
}

fn add_project(
    report: &mut UsageReport,
    current: &mut CurrentCatalog<'_>,
    project: &ProjectId,
    path: &Path,
    selected: Option<SessionId>,
) -> Result<()> {
    let dir = sessions_dir(path);
    let listing = || format!("reading {}", dir.display());
    let sessions = if let Some(id) = selected {
        let exists = path.join(session_file(&id)).try_exists();
        ensure!(
            exists.with_context(|| reading(path, id))?,
            "session {id} was not found in project {project}"
        );
        vec![id]
    } else if dir.try_exists().with_context(listing)? {
        ProjectStore::session_ids_in(path).with_context(listing)?
    } else {
        return Ok(());
    };
    let objects = Arc::new(FsObjectStore::existing(path.join(OBJECTS_DIR)));
    let mut last_catalog: Option<(ObjectRef, Catalog)> = None;
    let unpriced = Catalog::default();
    for id in sessions {
        let result = read_session(path, id, &objects);
        // A writer creates and initializes the database before its
        // session-created transaction commits. Until then, or if it was
        // killed on the way, there is no session to aggregate.
        if matches!(result, Err(ApiError::Missing(_))) && selected.is_none() {
            continue;
        }
        let (usage, version) = result.with_context(|| reading(path, id))?;
        let prices = if let Some(version) = version {
            let cached = match last_catalog.take() {
                Some(cached) if cached.0 == version => cached,
                _ => {
                    let object = objects
                        .get(version.as_digest())
                        .with_context(|| format!("reading catalog {version} for session {id}"))?;
                    let frozen = Catalog::thaw(&object.bytes)
                        .with_context(|| format!("decoding catalog {version} for session {id}"))?;
                    (version, frozen)
                }
            };
            &last_catalog.insert(cached).1
        } else if usage.invocations.is_empty() {
            // Such as a session whose process was killed before it recorded
            // its settings. There is nothing to price.
            &unpriced
        } else {
            current.get()?
        };
        report.add_session(project, id, &usage, prices)?;
    }
    Ok(())
}

fn read_session(
    path: &Path,
    id: SessionId,
    objects: &Arc<FsObjectStore>,
) -> Result<(SessionUsage, Option<ObjectRef>), ApiError> {
    let db =
        SqliteJournal::open_if_created(&path.join(session_file(&id)), &StoreOptions::default())?
            .ok_or(ApiError::Missing(id))?;
    let env = SessionEnv::new(Arc::new(db), Arc::<FsObjectStore>::clone(objects));
    SessionReader::open(&env, id)?.usage_and_catalog_version()
}

fn write_text(out: &mut impl Write, report: &UsageReport) -> io::Result<()> {
    writeln!(
        out,
        "Group\tInvocations\tInput\tOutput\tCache read\tCache write\tReasoning\tUSD"
    )?;
    let mut row = |name: &str, t: &UsageTotals| {
        let cost = t
            .cost_usd
            .map_or_else(|| "unknown".to_owned(), |usd| format!("{usd:.6}"));
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{cost}",
            Escaped::line(name),
            t.invocations,
            t.input_tokens,
            t.output_tokens,
            t.cache_read_tokens,
            t.cache_write_tokens,
            t.reasoning_tokens
        )
    };
    row("Total", &report.total)?;
    for (id, project) in &report.projects {
        row(&format!("Project {id}"), &project.total)?;
        for (session, usage) in &project.sessions {
            row(&format!("  Session {session}"), usage)?;
        }
    }
    for (role, usage) in &report.roles {
        row(&format!("Role {role}"), usage)?;
    }
    for (provider, usage) in &report.providers {
        row(&format!("Provider {provider}"), usage)?;
        for (model, usage) in &report.models[provider] {
            row(&format!("  Model {model}"), usage)?;
        }
    }
    Ok(())
}
