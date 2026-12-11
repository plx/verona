//! Discover local command definitions in the user and project directories (#180).

use crate::command::{self, Command};
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use thiserror::Error;
use verona_config::{load::PROJECT_DIR, paths::StorageLayout};

/// Configured source of a command file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// One command file or directory could not be read.
#[derive(Debug, Error)]
#[error("{}: {cause}", path.display())]
pub struct Problem {
    /// Original discovery path.
    pub path: PathBuf,
    /// Underlying input or filesystem error.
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
    Definition(#[from] command::Error),
    /// The source resolves outside the user configuration or project boundary.
    #[error("command source resolves outside its discovery boundary")]
    Outside,
    /// The source cannot be read as a regular Markdown file.
    #[error("expected a regular command file")]
    NotFile,
}

/// Discovers immediate Markdown files in `.verona/commands` and the user
/// config's `commands` directory. Both definitions retain their source when
/// names coincide. Missing optional directories are skipped.
#[must_use]
pub fn discover(layout: &StorageLayout, project: &Path) -> Discovery {
    let mut result = Discovery::default();
    for (origin, boundary, directory) in [
        (
            Origin::Project,
            project,
            project.join(PROJECT_DIR).join("commands"),
        ),
        (
            Origin::User,
            layout.config_dir(),
            layout.config_dir().join("commands"),
        ),
    ] {
        if let Err(cause) = scan(&mut result, origin, boundary, &directory) {
            result.problems.push(Problem {
                path: directory,
                cause,
            });
        }
    }
    result
}

fn scan(
    result: &mut Discovery,
    origin: Origin,
    boundary: &Path,
    directory: &Path,
) -> Result<(), Cause> {
    let resolved = match directory.canonicalize() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    let boundary = boundary.canonicalize()?;
    if !resolved.starts_with(&boundary) {
        return Err(Cause::Outside);
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(&resolved)? {
        match entry {
            Ok(entry) => {
                let path = directory.join(entry.file_name());
                if path.extension().is_some_and(|e| e == "md") {
                    paths.push(path);
                }
            }
            Err(err) => result.problems.push(Problem {
                path: directory.to_owned(),
                cause: err.into(),
            }),
        }
    }
    paths.sort();
    for path in paths {
        match read(&path, &boundary) {
            Ok(command) => result.commands.push(LocatedCommand {
                origin,
                path,
                command,
            }),
            Err(cause) => result.problems.push(Problem { path, cause }),
        }
    }
    Ok(())
}

fn read(path: &Path, boundary: &Path) -> Result<Command, Cause> {
    let file = path.canonicalize()?;
    if !file.starts_with(boundary) {
        return Err(Cause::Outside);
    }
    if !file.metadata()?.is_file() {
        return Err(Cause::NotFile);
    }
    Ok(Command::parse(path, &fs::read_to_string(file)?)?)
}
