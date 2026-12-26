//! Discover local command definitions in the user and project directories (#180, #1276, #1370, #1372).

use crate::agent::{Agent, AgentError};
use crate::claude::ClaudeImportError;
use crate::command::{Command, CommandError};
use std::{
    collections::{HashSet, VecDeque},
    fs, io,
    path::{Path, PathBuf},
};
use thiserror::Error;
use verona_config::{
    boundary::{DiscoveryGate, Located, PathBoundary},
    canonical::CanonicalPath,
    load::PROJECT_DIR,
    paths::StorageLayout,
};
use verona_types::{ConfigRoot, escape::Escaped};

/// How far below its directory a search goes. A file directly in the directory
/// is at level 0.
pub const MAX_LEVELS: usize = 8;

/// How many files and directories, of any kind, one search looks at below its
/// directory.
pub const MAX_ENTRIES: usize = 10_000;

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
    /// The path is a link to a directory of agents. A search enters only real ones, so
    /// it cannot leave the directory or go in a circle.
    #[error("a linked directory is not searched")]
    LinkedDirectory,
    /// The directory is more than [`MAX_LEVELS`] below the searched one.
    #[error("a directory more than {MAX_LEVELS} levels down is not searched")]
    TooDeep,
    /// The search ends before this directory, because it would look at more
    /// than [`MAX_ENTRIES`] files and directories.
    #[error("the search ends here, at its limit of {MAX_ENTRIES} files and directories")]
    TooMany,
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
            Self::LinkedDirectory | Self::TooDeep | Self::TooMany => self.to_string(),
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
                "the field disallowedTools names a tool, or some uses of one, that Verona cannot deny".into()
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
/// names coincide. Missing optional directories are skipped. Each definition
/// must pass the host's `gate` before its text is read.
#[must_use]
pub fn discover(
    layout: &StorageLayout,
    project: &ConfigRoot,
    gate: &DiscoveryGate<'_>,
) -> Discovery {
    let mut commands = Vec::new();
    let directories = [project.as_path().to_owned()];
    let problems = files(
        layout,
        project,
        &directories,
        "commands",
        gate,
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
    project: &ConfigRoot,
    directories: &[PathBuf],
    gate: &DiscoveryGate<'_>,
) -> AgentDiscovery {
    let mut agents = Vec::new();
    let problems = files(
        layout,
        project,
        directories,
        "agents",
        gate,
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
    project: &ConfigRoot,
    directories: &[PathBuf],
    subdir: &str,
    gate: &DiscoveryGate<'_>,
    mut load: impl FnMut(Origin, &Path, &str) -> Result<(), Cause>,
) -> Vec<Problem> {
    let mut search = Search::new(Kind::Native, gate);
    let local = directories.iter().map(|directory| {
        let directory = directory.join(PROJECT_DIR).join(subdir);
        (Origin::Project, project.as_path(), directory)
    });
    let user = layout.config_dir();
    for (origin, boundary, directory) in
        local.chain(std::iter::once((Origin::User, user, user.join(subdir))))
    {
        search.scan(boundary, &directory, |path, text| load(origin, path, text));
    }
    search.problems
}

/// What a search looks for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Verona's own files, which are directly in the directory. The file name is
    /// the name of the definition.
    Native,
    /// Claude Code's commands, also in subdirectories. The path is the name.
    ClaudeCommand,
    /// Claude Code's agents, also in subdirectories. The name is in the file, so
    /// two paths to one file are one agent.
    ClaudeAgent,
}

/// A search for Markdown definitions through several directories, the one that
/// wins first. It loads each file once, even if two of the directories are the
/// same one or if links lead to the file from several places.
pub(crate) struct Search<'a> {
    /// What could not be loaded or searched.
    pub(crate) problems: Vec<Problem>,
    kind: Kind,
    gate: &'a DiscoveryGate<'a>,
    /// Each directory searched so far, and the boundary for its files.
    searched: Vec<(PathBuf, CanonicalPath)>,
    /// Each file read so far, with its path below the searched directory if
    /// that gives the name. A file whose path is no valid name is not here.
    loaded: HashSet<(CanonicalPath, Option<PathBuf>)>,
}

impl<'a> Search<'a> {
    pub(crate) fn new(kind: Kind, gate: &'a DiscoveryGate<'a>) -> Self {
        Self {
            problems: Vec::new(),
            kind,
            gate,
            searched: Vec::new(),
            loaded: HashSet::new(),
        }
    }

    /// Loads the files in `directory` that lead inside `boundary`. A directory
    /// that does not exist is no problem.
    pub(crate) fn scan(
        &mut self,
        boundary: &Path,
        directory: &Path,
        load: impl FnMut(&Path, &str) -> Result<(), Cause>,
    ) {
        if let Err(cause) = self.try_scan(boundary, directory, load) {
            self.problems.push(Problem {
                path: directory.to_owned(),
                cause,
            });
        }
    }

    fn try_scan(
        &mut self,
        boundary: &Path,
        directory: &Path,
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
        // If the home directory is the project, its files for Claude Code are
        // the project's and the user's. Search again only if this boundary
        // allows a file that the earlier one refused, or a different spelling
        // may pass the host's check. Only a successful check can consume a name.
        if self
            .searched
            .iter()
            .any(|(dir, wider)| dir == directory && boundary.path().is_within(wider))
        {
            return Ok(());
        }
        self.searched
            .push((directory.to_owned(), boundary.path().clone()));
        for path in self.files(directory) {
            #[expect(
                clippy::map_err_ignore,
                reason = "each path starts with the directory that was searched, so this cannot fail"
            )]
            let relative = path.strip_prefix(directory).map_err(|_| Cause::Outside)?;
            let relative = (self.kind != Kind::ClaudeAgent).then(|| relative.to_owned());
            let result = locate(&path, &boundary).and_then(|file| {
                let key = (file, relative);
                if self.loaded.contains(&key) {
                    return Ok(());
                }
                (self.gate)(&path, &key.0)?;
                let text = fs::read_to_string(&key.0).map_err(Cause::from);
                let result = text.and_then(|text| load(&path, &text));
                // Another path to the file can still have a valid name.
                if !matches!(
                    result,
                    Err(Cause::Claude(ClaudeImportError::Format(CommandError::Name)))
                ) {
                    self.loaded.insert(key);
                }
                result
            });
            if let Err(cause) = result {
                self.problems.push(Problem { path, cause });
            }
        }
        Ok(())
    }

    /// The Markdown files below `directory`. The ones closest to it come
    /// first, and those at one level are sorted by path. So a limit never
    /// costs a file that is higher up.
    ///
    /// The paths start with the name that `directory` was given, because
    /// problems report them under that name.
    fn files(&mut self, directory: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut left = MAX_ENTRIES;
        let mut directories = VecDeque::from([(directory.to_owned(), 0)]);
        while let Some((current, level)) = directories.pop_front() {
            let entries = match fs::read_dir(&current) {
                // One more than allowed shows that the limit is reached.
                Ok(entries) => entries.take(left + 1).collect::<Vec<_>>(),
                Err(err) => {
                    self.problem(current, err.into());
                    continue;
                }
            };
            let Some(rest) = left.checked_sub(entries.len()) else {
                self.problem(current, Cause::TooMany);
                break;
            };
            left = rest;
            let mut found = Vec::new();
            for entry in entries {
                match entry
                    .and_then(|entry| Ok((current.join(entry.file_name()), entry.file_type()?)))
                {
                    Ok(entry) => found.push(entry),
                    Err(err) => self.problem(current.clone(), err.into()),
                }
            }
            found.sort_by(|(a, _), (b, _)| a.cmp(b));
            for (path, file_type) in found {
                if self.kind != Kind::Native && file_type.is_dir() {
                    if level == MAX_LEVELS {
                        self.problem(path, Cause::TooDeep);
                    } else {
                        directories.push_back((path, level + 1));
                    }
                } else if path.extension().is_some_and(|e| e == "md") {
                    files.push(path);
                } else if self.kind == Kind::ClaudeAgent && file_type.is_symlink() && path.is_dir()
                {
                    self.problem(path, Cause::LinkedDirectory);
                }
            }
        }
        files
    }

    fn problem(&mut self, path: PathBuf, cause: Cause) {
        self.problems.push(Problem { path, cause });
    }
}

/// The regular file inside `boundary` that `path` leads to.
fn locate(path: &Path, boundary: &PathBoundary) -> Result<CanonicalPath, Cause> {
    let file = match boundary.locate(path)? {
        Located::Inside(file) => file,
        Located::Outside(_) => return Err(Cause::Outside),
        Located::Missing(err) => return Err(err.into()),
    };
    if !file.as_path().metadata()?.is_file() {
        return Err(Cause::NotFile);
    }
    Ok(file)
}
