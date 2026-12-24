//! Discover local command definitions in the user and project directories (#180, #1276, #1370).

use crate::agent::{Agent, AgentError};
use crate::claude::ClaudeImportError;
use crate::command::{Command, CommandError};
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use thiserror::Error;
use verona_config::{
    boundary::{Located, PathBoundary},
    load::PROJECT_DIR,
    paths::StorageLayout,
};
use verona_types::escape::Escaped;

/// Configured source of a command file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Verona's user configuration directory.
    User,
    /// The current project's `.verona` directory.
    Project,
}

/// A loaded command and its physical source.
#[derive(Debug)]
pub struct LocatedCommand {
    /// Scope of its configuration directory.
    pub origin: Origin,
    /// Path from which this definition was discovered.
    pub path: PathBuf,
    /// The parsed command.
    pub command: Command,
}

/// The commands successfully loaded and path-specific problems encountered.
#[derive(Debug, Default)]
pub struct Discovery {
    /// Deterministic project-first ordering, then by filename within each directory.
    pub commands: Vec<LocatedCommand>,
    /// Invalid definitions and unreadable configuration locations.
    pub problems: Vec<Problem>,
}

/// One command file or directory could not be read. The message is only its
/// path, on one line.
#[derive(Debug, Error)]
#[error("{}", Escaped::line(path.display()))]
pub struct Problem {
    /// Original discovery path.
    pub path: PathBuf,
    /// Underlying input or filesystem error.
    #[source]
    pub cause: Cause,
}

/// Why a command source was skipped.
#[derive(Debug, Error)]
pub enum Cause {
    /// I/O failure reading a source or the directory containing it.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// File was readable but its definition was invalid.
    #[error(transparent)]
    Definition(#[from] CommandError),
    /// A named agent file has invalid metadata or prompt.
    #[error(transparent)]
    Agent(#[from] AgentError),
    /// A Claude command or subagent includes malformed or unsupported behavior.
    #[error(transparent)]
    Claude(#[from] ClaudeImportError),
    /// The source resolves outside the user configuration or project boundary.
    #[error("command source resolves outside its discovery boundary")]
    Outside,
    /// The source cannot be read as a regular Markdown file.
    #[error("expected a regular command file")]
    NotFile,
}

impl Cause {
    /// Why the source was skipped, without the value of any field.
    ///
    /// The error's own message can quote a value, such as the name of a model,
    /// or show an excerpt of the file. This text has only the names of fields
    /// and a line number. A field's name is still text from the file, so escape
    /// it for a terminal.
    #[must_use]
    pub fn without_values(&self) -> String {
        match self {
            Self::Io(error) => error.to_string(),
            Self::Outside => "resolves outside the project or user directory that holds it".into(),
            Self::NotFile => "not a regular file".into(),
            Self::Definition(error)
            | Self::Agent(AgentError::Format(error))
            | Self::Claude(ClaudeImportError::Format(error)) => match error {
                CommandError::Name => "the file name is not a valid name".into(),
                CommandError::Delimiter(_) => error.to_string(),
                CommandError::Yaml(error) => yaml_without_values(error),
                CommandError::Empty(field) => empty(field),
                CommandError::Contract(_) => "invalid field result_contract".into(),
                CommandError::Template(_) => "invalid template".into(),
            },
            Self::Agent(AgentError::Yaml(error)) | Self::Claude(ClaudeImportError::Yaml(error)) => {
                yaml_without_values(error)
            }
            Self::Agent(AgentError::Empty(field)) => empty(field),
            Self::Claude(ClaudeImportError::Field(field)) => {
                format!("missing or invalid field {field}")
            }
            Self::Claude(ClaudeImportError::Unsupported(names)) => {
                format!("Verona does not support {}", names.join(", "))
            }
            Self::Claude(ClaudeImportError::Model(_)) => {
                "the field model names a model that Verona does not know".into()
            }
            Self::Claude(ClaudeImportError::DeniedTool(_)) => {
                "the field disallowedTools names a tool that Verona does not know".into()
            }
            // The message names the unrecognized field and the limit.
            Self::Claude(error @ ClaudeImportError::Misspelled { .. }) => error.to_string(),
        }
    }
}

fn empty(field: &str) -> String {
    format!("{field} must contain non-whitespace text")
}

fn yaml_without_values(error: &serde_saphyr::Error) -> String {
    use serde_saphyr::Error;
    let reason = match error.without_snippet() {
        Error::SerdeUnknownField { field, .. } => format!("unrecognized field {field}"),
        // Its location is the whole front matter.
        Error::SerdeMissingField { field, .. } => return format!("missing field {field}"),
        // The repeated name can belong to a mapping inside a value.
        Error::DuplicateMappingKey { .. } => "repeated field".into(),
        // Other messages can quote a value.
        _ => "invalid front matter".into(),
    };
    match error.location() {
        // The front matter starts on the second line of the file.
        Some(at) => format!("{reason} at line {}", at.line() + 1),
        None => reason,
    }
}

/// Discovers immediate Markdown files in `.verona/commands` and the user
/// config's `commands` directory. Both definitions retain their source when
/// names coincide. Missing optional directories are skipped.
#[must_use]
pub fn discover(layout: &StorageLayout, project: &Path) -> Discovery {
    let mut commands = Vec::new();
    let directories = [project.to_owned()];
    let problems = files(
        layout,
        project,
        &directories,
        "commands",
        |origin, path, text| {
            commands.push(LocatedCommand {
                origin,
                path: path.to_owned(),
                command: Command::parse(path, text)?,
            });
            Ok(())
        },
    );
    Discovery { commands, problems }
}

/// A named agent profile with its source for listing and selecting definitions.
#[derive(Debug)]
pub struct LocatedAgent {
    /// Project or user source.
    pub origin: Origin,
    /// Discovered path to the definition.
    pub path: PathBuf,
    /// Parsed profile.
    pub agent: Agent,
}

/// All discovered profiles and the individual files that failed to load.
#[derive(Debug, Default)]
pub struct AgentDiscovery {
    /// Project profiles first, in the order of the searched directories, then
    /// user profiles, sorted by filename within each directory.
    pub agents: Vec<LocatedAgent>,
    /// Failures are retained independently of accepted profiles.
    pub problems: Vec<Problem>,
}

/// Reads Markdown agent profiles in the `.verona/agents` directory of each of
/// the project's `directories` and in the user config's `agents` directory.
///
/// A caller that selects the first profile with a name passes the directory
/// that wins first. Each file must resolve inside `project`, or inside the user
/// config, as for commands.
#[must_use]
pub fn discover_agents(
    layout: &StorageLayout,
    project: &Path,
    directories: &[PathBuf],
) -> AgentDiscovery {
    let mut agents = Vec::new();
    let problems = files(
        layout,
        project,
        directories,
        "agents",
        |origin, path, text| {
            agents.push(LocatedAgent {
                origin,
                path: path.to_owned(),
                agent: Agent::parse(path, text)?,
            });
            Ok(())
        },
    );
    AgentDiscovery { agents, problems }
}

fn files(
    layout: &StorageLayout,
    project: &Path,
    directories: &[PathBuf],
    subdir: &str,
    mut load: impl FnMut(Origin, &Path, &str) -> Result<(), Cause>,
) -> Vec<Problem> {
    let mut problems = Vec::new();
    let local = directories.iter().map(|directory| {
        let directory = directory.join(PROJECT_DIR).join(subdir);
        (Origin::Project, project, directory)
    });
    let user = layout.config_dir();
    for (origin, boundary, directory) in
        local.chain(std::iter::once((Origin::User, user, user.join(subdir))))
    {
        if let Err(cause) = scan(&mut problems, boundary, &directory, false, |path, text| {
            load(origin, path, text)
        }) {
            problems.push(Problem {
                path: directory,
                cause,
            });
        }
    }
    problems
}

pub(crate) fn scan(
    problems: &mut Vec<Problem>,
    boundary: &Path,
    directory: &Path,
    recursive: bool,
    mut load: impl FnMut(&Path, &str) -> Result<(), Cause>,
) -> Result<(), Cause> {
    // Look before resolving the boundary: when there is nothing to scan, the
    // boundary need not exist either. A dangling link is no directory.
    if !directory.try_exists()? {
        return Ok(());
    }
    let boundary = PathBoundary::resolve(boundary)?;
    match boundary.locate(directory)? {
        Located::Inside(_) => {}
        Located::Outside(_) => return Err(Cause::Outside),
        Located::Missing(_) => return Ok(()),
    }
    // List the directory by the name it was given, because problems report
    // paths under that name. `read` checks every file found there.
    let mut paths = Vec::new();
    let mut directories = vec![directory.to_owned()];
    while let Some(current) = directories.pop() {
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(err) => {
                problems.push(Problem {
                    path: current,
                    cause: err.into(),
                });
                continue;
            }
        };
        for entry in entries {
            match entry {
                Ok(entry) => {
                    let path = current.join(entry.file_name());
                    if recursive && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                        directories.push(path);
                    } else if path.extension().is_some_and(|e| e == "md") {
                        paths.push(path);
                    }
                }
                Err(err) => problems.push(Problem {
                    path: current.clone(),
                    cause: err.into(),
                }),
            }
        }
    }
    paths.sort();
    for path in paths {
        if let Err(cause) = read(&path, &boundary).and_then(|text| load(&path, &text)) {
            problems.push(Problem { path, cause });
        }
    }
    Ok(())
}

fn read(path: &Path, boundary: &PathBoundary) -> Result<String, Cause> {
    let file = match boundary.locate(path)? {
        Located::Inside(file) => file,
        Located::Outside(_) => return Err(Cause::Outside),
        Located::Missing(err) => return Err(err.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(Cause::NotFile);
    }
    Ok(fs::read_to_string(file)?)
}
