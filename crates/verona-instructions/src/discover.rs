//! Owned by #60: Discover and load AGENTS.md and CLAUDE.md.
//!
//! Discovery decides which instruction files apply to a working directory,
//! and in what order. It reads a file only to see that an
//! `AGENTS.override.md` is blank, and asks the [`FileGate`] first.
//!
//! # Order
//!
//! 1. User-level files from the configuration directory, if one is given.
//! 2. Project files, walking from the project root down to the working
//!    directory: outermost directory first, closest directory last.
//!
//! Within one directory both files are included, `AGENTS.md` first and
//! `CLAUDE.md` second (see [`INSTRUCTION_FILE_NAMES`]). Because later text
//! is read as more specific, `CLAUDE.md` takes precedence over `AGENTS.md`
//! in the same directory, and a closer directory takes precedence over an
//! outer one. The loader can reverse the two families with its precedence setting.
//! With compatibility enabled, an `AGENTS.override.md` takes the AGENTS
//! position unless it is blank. One that cannot be read is recorded as
//! skipped, and the `AGENTS.md` it replaces stays unused (#1213). Claude
//! project files can also live in `.claude`, and `CLAUDE.local.md` follows
//! the other Claude files at its level. See [`crate::layouts`] for the
//! recognized sources.
//!
//! # Project root
//!
//! The root is the explicit root when one is given and it contains the
//! working directory. Otherwise it is the closest ancestor of the working
//! directory that holds a `.git` entry. With neither, only the working
//! directory itself is searched. When the search for `.git` fails at a
//! directory, it stops with [`DiscoverError::GitLookup`], because a directory
//! further up could be the root of another repository (#1482).
//!
//! # Symbolic links
//!
//! Directories are found by resolving the working directory and walking its
//! path components, never by traversing the file system, so a symlink loop
//! cannot make discovery spin. A file that is a symlink loop, a dangling
//! link, or not a regular file is recorded as skipped. Two names that
//! resolve to the same file are loaded once, under the first name found.

use std::io::{self, BufRead};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use verona_types::{AbsolutePath, ConfigRoot, layout::GIT_MARKER};

use crate::imports::InstructionSettings;
use crate::layouts::{CLAUDE_PROJECT_FILES, HarnessHomes};
use crate::snapshot::{FileGate, Verdict};

/// The cross-tool instruction file name.
pub const AGENTS_MD: &str = "AGENTS.md";

/// The Claude Code instruction file name.
pub const CLAUDE_MD: &str = "CLAUDE.md";

/// The instruction file names looked for in each directory, in the order
/// they are loaded. A later file takes precedence over an earlier one.
pub const INSTRUCTION_FILE_NAMES: [&str; 2] = [AGENTS_MD, CLAUDE_MD];

/// Where an instruction file came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstructionScope {
    /// The user's configuration directory.
    User,
    /// A directory between the project root and the working directory, or
    /// below the root for a file loaded later in the session.
    Project,
}

impl InstructionScope {
    /// The scope's name as written in provenance headers.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// An instruction file that exists and is a regular file, or an import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The file's path as discovered: under resolved directories for a file of
    /// the project, and under the directory that the host named for one of the
    /// user. An import has its path as the importing file spells it, joined to
    /// that file's directory.
    pub path: PathBuf,
    /// Where the file came from. An import has the scope of the file that
    /// names it.
    pub scope: InstructionScope,
    /// The resolved path of the file whose `@` import names this one. `None`
    /// for a file that discovery found.
    pub importer: Option<PathBuf>,
}

impl Candidate {
    /// A file that discovery found.
    pub(crate) fn found(path: PathBuf, scope: InstructionScope) -> Self {
        Self {
            path,
            scope,
            importer: None,
        }
    }
}

/// An instruction file, an import or an entry of `external_imports` that could
/// not be used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedFile {
    /// The path that was probed. An import from `~` without a home directory
    /// has none, so this is the import as written. An entry of
    /// `external_imports` is always as written.
    pub path: PathBuf,
    /// Where the file would have come from.
    pub scope: InstructionScope,
    /// Why it was skipped, such as a symlink loop or a read error.
    pub reason: String,
}

/// The result of discovery: files to load, in order, and files skipped.
#[derive(Debug, Default)]
pub(crate) struct Discovery {
    /// Files to load, in load order. Each directly discovered spelling retains
    /// its own import scope even when another discovery root already supplied
    /// the same physical bytes.
    pub(crate) roots: Vec<Candidate>,
    /// Instruction file names that exist but cannot be loaded.
    pub(crate) skipped: Vec<SkippedFile>,
}

impl Discovery {
    /// Finds the instruction files of the project directories `dirs`, in load
    /// order. Later names for one file are kept among the roots. `gate` decides
    /// whether an override may be opened to see that it is blank.
    pub(crate) fn in_dirs(
        dirs: &[PathBuf],
        settings: &InstructionSettings,
        gate: &dyn FileGate,
    ) -> Self {
        let mut discovery = Self::default();
        for dir in dirs {
            probe_project(dir, settings, gate, &mut discovery);
        }
        discovery
    }
}

/// An error that stops discovery as a whole.
#[derive(Debug, Error)]
pub enum DiscoverError {
    /// The working directory, root, or a path could not be resolved.
    #[error("cannot resolve {path}")]
    Resolve {
        /// The path that could not be resolved.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// Whether a directory holds a `.git` entry could not be found out, for
    /// example because of missing permission.
    #[error("cannot tell whether {dir} is the root of a Git repository")]
    GitLookup {
        /// The directory that was asked for the entry.
        dir: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
}

/// The directories that discovery searches for one working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchPlan {
    /// The resolved project root.
    pub root: PathBuf,
    /// The resolved working directory.
    pub cwd: PathBuf,
    /// The user configuration directory, if any, as the host named it. It is
    /// not resolved, so that a [`FileGate`] sees each link on the way.
    pub user_dir: Option<PathBuf>,
}

impl SearchPlan {
    /// Resolves the working directory and chooses the project root.
    ///
    /// `root` overrides git root detection when it contains `cwd`.
    ///
    /// # Errors
    ///
    /// Returns [`DiscoverError::Resolve`] if `cwd` cannot be resolved, for
    /// example because it does not exist, and [`DiscoverError::GitLookup`] if
    /// the search for the git root fails at a directory.
    pub fn new(
        cwd: &Path,
        root: Option<&Path>,
        user_dir: Option<&Path>,
    ) -> Result<Self, DiscoverError> {
        let cwd = resolve(cwd)?;
        let explicit = root
            // absent-ok: a root that does not resolve does not contain `cwd`.
            .and_then(|root| std::fs::canonicalize(root).ok())
            .filter(|root| cwd.starts_with(root));
        let root = match explicit {
            Some(root) => root,
            None => closest_git_root(cwd.ancestors())?
                .unwrap_or(&cwd)
                .to_owned(),
        };
        Ok(Self {
            root,
            cwd,
            user_dir: user_dir.map(Path::to_path_buf),
        })
    }

    /// The project directories from the root down to the working directory,
    /// outermost first.
    #[must_use]
    pub fn project_dirs(&self) -> Vec<PathBuf> {
        self.dirs_down_to(&self.cwd)
    }

    /// The directories from the root down to `dir`, a resolved directory,
    /// outermost first. There are none when `dir` is outside the root.
    pub(crate) fn dirs_down_to(&self, dir: &Path) -> Vec<PathBuf> {
        let Ok(rest) = dir.strip_prefix(&self.root) else {
            return Vec::new();
        };
        let mut dir = self.root.clone();
        let mut dirs = vec![dir.clone()];
        for component in rest.components() {
            if let Component::Normal(part) = component {
                dir.push(part);
                dirs.push(dir.clone());
            }
        }
        dirs
    }

    /// Finds the instruction files for this plan, in load order. `gate` decides
    /// whether an override may be opened to see that it is blank.
    pub(crate) fn discover(
        &self,
        settings: &InstructionSettings,
        homes: &HarnessHomes,
        gate: &dyn FileGate,
    ) -> Discovery {
        let mut discovery = Discovery::default();
        for family in settings.precedence.file_names() {
            let user = match family {
                AGENTS_MD if settings.sources.codex => {
                    let codex = homes.codex.as_deref();
                    codex.map(|dir| (dir, agents_name(dir, InstructionScope::User, gate)))
                }
                CLAUDE_MD if settings.sources.claude => {
                    homes.claude.as_deref().map(|dir| (dir, CLAUDE_MD))
                }
                _ => None,
            };
            if let Some((dir, name)) = user {
                probe_names(dir, InstructionScope::User, [name], &mut discovery);
            }
        }
        if let Some(user_dir) = &self.user_dir {
            let names = settings
                .precedence
                .file_names()
                .into_iter()
                .filter(|n| *n != CLAUDE_MD || settings.sources.claude);
            probe_names(user_dir, InstructionScope::User, names, &mut discovery);
        }
        for dir in self.project_dirs() {
            probe_project(&dir, settings, gate, &mut discovery);
        }
        discovery
    }

    /// The directories whose instruction files apply to `path`, a file or
    /// directory: from the root down to it, outermost first.
    ///
    /// `path` may name a file that does not exist yet. Relative paths are
    /// taken from the working directory. A path outside the root has none.
    ///
    /// # Errors
    ///
    /// Returns [`DiscoverError::Resolve`] if no ancestor of `path` can be
    /// resolved.
    pub(crate) fn dirs_for(&self, path: &Path) -> Result<Vec<PathBuf>, DiscoverError> {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.cwd.join(path)
        };
        let resolved = resolve_lenient(&absolute)?;
        let dir = if resolved.is_dir() {
            resolved.as_path()
        } else {
            resolved.parent().unwrap_or(&resolved)
        };
        Ok(self.dirs_down_to(dir))
    }
}

/// The config root for a session that works in `cwd`: the closest of `cwd` and
/// the directories above it that holds a `.git` entry, or `cwd` itself when
/// none does.
///
/// It reads `cwd` as it is spelled and resolves no link, so pass a canonical
/// path.
///
/// # Errors
///
/// Returns [`DiscoverError::GitLookup`] if the search fails at a directory.
/// It does not go on to the next one: the settings, hooks and trust of another
/// repository would then apply (#1482).
pub fn config_root(cwd: &AbsolutePath) -> Result<ConfigRoot, DiscoverError> {
    let git = closest_git_root(cwd.ancestors())?;
    Ok(ConfigRoot::new(git.unwrap_or_else(|| cwd.clone())))
}

/// The first of `dirs`, a directory and those above it, that is a git root.
fn closest_git_root<P: AsRef<Path>>(
    dirs: impl Iterator<Item = P>,
) -> Result<Option<P>, DiscoverError> {
    for dir in dirs {
        if is_git_root(dir.as_ref())? {
            return Ok(Some(dir));
        }
    }
    Ok(None)
}

/// Whether `dir` holds a `.git` entry, either a directory or a worktree's
/// `.git` file. A path that does not exist or is no directory holds none.
fn is_git_root(dir: &Path) -> Result<bool, DiscoverError> {
    match std::fs::symlink_metadata(dir.join(GIT_MARKER)) {
        Ok(_) => Ok(true),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(source) => Err(DiscoverError::GitLookup {
            dir: dir.to_path_buf(),
            source,
        }),
    }
}

/// Resolves a path that must exist.
fn resolve(path: &Path) -> Result<PathBuf, DiscoverError> {
    std::fs::canonicalize(path).map_err(|source| DiscoverError::Resolve {
        path: path.to_path_buf(),
        source,
    })
}

/// Resolves the longest existing ancestor of `path` and appends the rest.
fn resolve_lenient(path: &Path) -> Result<PathBuf, DiscoverError> {
    let mut rest = Vec::new();
    let mut current = path;
    loop {
        if let Ok(resolved) = std::fs::canonicalize(current) {
            let mut out = resolved;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return Ok(out);
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                current = parent;
            }
            _ => return resolve(path),
        }
    }
}

/// What a probe of one instruction file name found.
enum Probe {
    Absent,
    File,
    Skip(String),
}

fn probe(path: &Path) -> Probe {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => match std::fs::canonicalize(path) {
            Ok(_) => Probe::File,
            Err(err) => Probe::Skip(err.to_string()),
        },
        Ok(_) => Probe::Skip("not a regular file".to_owned()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if std::fs::symlink_metadata(path).is_ok() {
                Probe::Skip("dangling symbolic link".to_owned())
            } else {
                Probe::Absent
            }
        }
        Err(err) => Probe::Skip(err.to_string()),
    }
}

/// The name that takes the AGENTS position in `dir`.
///
/// An override that cannot be inspected or read still takes it, and so does
/// one that `gate` skips, because a session must not follow the `AGENTS.md`
/// that the user replaced. The caller then finds the same problem in the
/// override and reports it.
fn agents_name(dir: &Path, scope: InstructionScope, gate: &dyn FileGate) -> &'static str {
    let path = dir.join("AGENTS.override.md");
    match probe(&path) {
        Probe::Absent => AGENTS_MD,
        Probe::File => {
            let file = Candidate::found(path, scope);
            let opened = gate.verdict(&file) == Verdict::Load;
            if opened && matches!(is_blank(&file.path), Ok(true)) {
                AGENTS_MD
            } else {
                "AGENTS.override.md"
            }
        }
        Probe::Skip(_) => "AGENTS.override.md",
    }
}

fn is_blank(path: &Path) -> io::Result<bool> {
    let mut reader = io::BufReader::new(std::fs::File::open(path)?);
    loop {
        let bytes = reader.fill_buf()?;
        if bytes.is_empty() {
            return Ok(true);
        }
        if bytes.iter().any(|b| !b.is_ascii_whitespace()) {
            return Ok(false);
        }
        let len = bytes.len();
        reader.consume(len);
    }
}

fn probe_project(
    dir: &Path,
    settings: &InstructionSettings,
    gate: &dyn FileGate,
    out: &mut Discovery,
) {
    let sources = settings.sources;
    let mut names = Vec::new();
    for family in settings.precedence.file_names() {
        if family == AGENTS_MD {
            names.push(if sources.codex {
                agents_name(dir, InstructionScope::Project, gate)
            } else {
                AGENTS_MD
            });
            if sources.claude {
                names.push(".claude/AGENTS.md");
            }
        } else if sources.claude {
            names.extend(
                CLAUDE_PROJECT_FILES
                    .iter()
                    .copied()
                    .filter(|name| !name.ends_with(AGENTS_MD)),
            );
        }
    }
    probe_names(dir, InstructionScope::Project, names, out);
}

/// Records every name that is there, also a second one for the same file.
fn probe_names(
    dir: &Path,
    scope: InstructionScope,
    names: impl IntoIterator<Item = &'static str>,
    out: &mut Discovery,
) {
    for name in names {
        let path = dir.join(name);
        match probe(&path) {
            Probe::Absent => {}
            Probe::File => out.roots.push(Candidate::found(path, scope)),
            Probe::Skip(reason) => out.skipped.push(SkippedFile {
                path,
                scope,
                reason,
            }),
        }
    }
}
