//! Owned by #60: Discover and load AGENTS.md and CLAUDE.md.
//!
//! Discovery decides which instruction files apply to a working directory,
//! and in what order, without reading their contents.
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
//! With compatibility enabled, a nonblank `AGENTS.override.md` takes the
//! AGENTS position. Claude project files can also live in `.claude`, and
//! `CLAUDE.local.md` follows the other Claude files at its level. See
//! [`crate::layouts`] for the recognized sources.
//!
//! # Project root
//!
//! The root is the explicit root when one is given and it contains the
//! working directory. Otherwise it is the closest ancestor of the working
//! directory that holds a `.git` entry. With neither, only the working
//! directory itself is searched.
//!
//! # Symbolic links
//!
//! Directories are found by resolving the working directory and walking its
//! path components, never by traversing the file system, so a symlink loop
//! cannot make discovery spin. A file that is a symlink loop, a dangling
//! link, or not a regular file is recorded as skipped. Two names that
//! resolve to the same file are loaded once, under the first name found.

use std::collections::HashSet;
use std::io::{self, BufRead};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::imports::{InstructionSettings, Precedence};
use crate::layouts::{CLAUDE_PROJECT_FILES, HarnessHomes, HarnessSources};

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

/// An instruction file that exists and is a regular file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The file's path as discovered, under resolved directories.
    pub path: PathBuf,
    /// Where the file came from.
    pub scope: InstructionScope,
}

/// An instruction file name that exists but could not be used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedFile {
    /// The path that was probed.
    pub path: PathBuf,
    /// Where the file would have come from.
    pub scope: InstructionScope,
    /// Why it was skipped, such as a symlink loop or a read error.
    pub reason: String,
}

/// The result of discovery: files to load, in order, and files skipped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Discovery {
    /// Each directly discovered spelling retains its own import scope even
    /// when another discovery root already supplied the same physical bytes.
    pub(crate) roots: Vec<Candidate>,
    /// Directory whose instruction layouts matched a closest-directory search.
    pub(crate) matched_dir: Option<PathBuf>,
    /// Files to load, in load order.
    pub(crate) files: Vec<Candidate>,
    /// Instruction file names that exist but cannot be loaded.
    pub(crate) skipped: Vec<SkippedFile>,
}

impl Discovery {
    /// Files to load, in load order.
    #[must_use]
    pub fn files(&self) -> &[Candidate] {
        &self.files
    }

    /// Instruction file names that exist but cannot be loaded.
    #[must_use]
    pub fn skipped(&self) -> &[SkippedFile] {
        &self.skipped
    }
}

/// An error that stops discovery as a whole.
#[derive(Debug, Error)]
pub enum DiscoverError {
    /// The working directory, root, or a path could not be resolved.
    #[error("cannot resolve {path}: {source}")]
    Resolve {
        /// The path that could not be resolved.
        path: PathBuf,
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
    /// The user configuration directory, if any, resolved when it exists.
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
    /// example because it does not exist.
    pub fn new(
        cwd: &Path,
        root: Option<&Path>,
        user_dir: Option<&Path>,
    ) -> Result<Self, DiscoverError> {
        let cwd = resolve(cwd)?;
        let explicit = root
            .and_then(|root| std::fs::canonicalize(root).ok())
            .filter(|root| cwd.starts_with(root));
        let root = explicit
            .or_else(|| find_git_root(&cwd))
            .unwrap_or_else(|| cwd.clone());
        let user_dir =
            user_dir.map(|dir| std::fs::canonicalize(dir).unwrap_or_else(|_| dir.into()));
        Ok(Self {
            root,
            cwd,
            user_dir,
        })
    }

    /// The project directories from the root down to the working directory,
    /// outermost first.
    #[must_use]
    pub fn project_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = vec![self.root.clone()];
        if let Ok(rest) = self.cwd.strip_prefix(&self.root) {
            let mut dir = self.root.clone();
            for component in rest.components() {
                if let Component::Normal(part) = component {
                    dir.push(part);
                    dirs.push(dir.clone());
                }
            }
        }
        dirs
    }

    /// Finds the instruction files for this plan, in load order.
    #[must_use]
    pub fn discover(&self) -> Discovery {
        self.discover_ordered(&InstructionSettings::default(), &HarnessHomes::default())
    }

    pub(crate) fn discover_ordered(
        &self,
        settings: &InstructionSettings,
        homes: &HarnessHomes,
    ) -> Discovery {
        let mut seen = HashSet::new();
        let mut discovery = Discovery::default();
        for family in settings.precedence.file_names() {
            let user = match family {
                AGENTS_MD if settings.sources.codex => {
                    homes.codex.as_deref().map(|dir| (dir, agents_name(dir)))
                }
                CLAUDE_MD if settings.sources.claude => {
                    homes.claude.as_deref().map(|dir| (dir, CLAUDE_MD))
                }
                _ => None,
            };
            if let Some((dir, name)) = user {
                probe_names(
                    dir,
                    InstructionScope::User,
                    [name],
                    &mut seen,
                    &mut discovery,
                );
            }
        }
        if let Some(user_dir) = &self.user_dir {
            let names = settings
                .precedence
                .file_names()
                .into_iter()
                .filter(|n| *n != CLAUDE_MD || settings.sources.claude);
            probe_names(
                user_dir,
                InstructionScope::User,
                names,
                &mut seen,
                &mut discovery,
            );
        }
        for dir in self.project_dirs() {
            probe_project(
                &dir,
                settings.precedence,
                settings.sources,
                &mut seen,
                &mut discovery,
            );
        }
        discovery
    }

    /// Finds the instruction files in the directory closest to `path`,
    /// searching from `path` (or its parent, for a file) up to the root.
    ///
    /// `path` may name a file that does not exist yet. Relative paths are
    /// taken from the working directory. A path outside the root finds
    /// nothing. Only the closest directory with at least one instruction
    /// file is returned; files in `exclude` (resolved paths) are left out.
    /// Files skipped in the directories searched on the way are reported,
    /// except paths in `exclude`, so a broken instruction file is not
    /// silently ignored.
    ///
    /// # Errors
    ///
    /// Returns [`DiscoverError::Resolve`] if no ancestor of `path` can be
    /// resolved.
    pub fn discover_closest(
        &self,
        path: &Path,
        exclude: &HashSet<PathBuf>,
    ) -> Result<Discovery, DiscoverError> {
        self.closest_ordered(
            path,
            exclude,
            &InstructionSettings::default(),
            &HashSet::new(),
        )
    }

    pub(crate) fn closest_ordered(
        &self,
        path: &Path,
        exclude: &HashSet<PathBuf>,
        settings: &InstructionSettings,
        searched_dirs: &HashSet<PathBuf>,
    ) -> Result<Discovery, DiscoverError> {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.cwd.join(path)
        };
        let resolved = resolve_lenient(&absolute)?;
        if !resolved.starts_with(&self.root) {
            return Ok(Discovery::default());
        }
        let start = if resolved.is_dir() {
            resolved.as_path()
        } else {
            resolved.parent().unwrap_or(&resolved)
        };
        let mut seen = exclude.clone();
        let mut found = Discovery::default();
        for dir in start.ancestors() {
            if !dir.starts_with(&self.root) {
                break;
            }
            if searched_dirs.contains(dir) {
                continue;
            }
            if probe_project(
                dir,
                settings.precedence,
                settings.sources,
                &mut seen,
                &mut found,
            ) {
                found.matched_dir = Some(dir.to_owned());
                break;
            }
        }
        found
            .roots
            .retain(|c| !c.path.canonicalize().is_ok_and(|p| exclude.contains(&p)));
        found
            .skipped
            .retain(|skipped| !exclude.contains(&skipped.path));
        Ok(found)
    }
}

/// Finds the closest ancestor of `dir` (inclusive) that holds a `.git`
/// entry, either a directory or a worktree's `.git` file.
#[must_use]
pub fn find_git_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|dir| std::fs::symlink_metadata(dir.join(".git")).is_ok())
        .map(Path::to_path_buf)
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
    File(PathBuf),
    Skip(String),
}

fn probe(path: &Path) -> Probe {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => match std::fs::canonicalize(path) {
            Ok(resolved) => Probe::File(resolved),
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

fn agents_name(dir: &Path) -> &'static str {
    let path = dir.join("AGENTS.override.md");
    if path.is_file()
        && std::fs::File::open(path)
            .and_then(|f| {
                let mut reader = io::BufReader::new(f);
                loop {
                    let bytes = reader.fill_buf()?;
                    if bytes.is_empty() {
                        return Ok(false);
                    }
                    if bytes.iter().any(|b| !b.is_ascii_whitespace()) {
                        return Ok(true);
                    }
                    let len = bytes.len();
                    reader.consume(len);
                }
            })
            .unwrap_or(false)
    {
        "AGENTS.override.md"
    } else {
        AGENTS_MD
    }
}

fn probe_project(
    dir: &Path,
    precedence: Precedence,
    sources: HarnessSources,
    seen: &mut HashSet<PathBuf>,
    out: &mut Discovery,
) -> bool {
    let mut names = Vec::new();
    for family in precedence.file_names() {
        if family == AGENTS_MD {
            names.push(if sources.codex {
                agents_name(dir)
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
    probe_names(dir, InstructionScope::Project, names, seen, out)
}

/// Record every root traversal but keep one content candidate per canonical path.
fn probe_names(
    dir: &Path,
    scope: InstructionScope,
    names: impl IntoIterator<Item = &'static str>,
    seen: &mut HashSet<PathBuf>,
    out: &mut Discovery,
) -> bool {
    let mut any = false;
    for name in names {
        let path = dir.join(name);
        match probe(&path) {
            Probe::Absent => {}
            Probe::File(resolved) => {
                let root = Candidate { path, scope };
                out.roots.push(root.clone());
                if seen.insert(resolved) {
                    out.files.push(root);
                    any = true;
                }
            }
            Probe::Skip(reason) => out.skipped.push(SkippedFile {
                path,
                scope,
                reason,
            }),
        }
    }
    any
}
