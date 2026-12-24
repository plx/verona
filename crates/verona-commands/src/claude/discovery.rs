//! Discover project and personal Claude definitions with path-specific diagnostics (#238, #1370).

use super::{Imported, Sources, agent, command};
use crate::discover::{Cause, LocatedAgent, LocatedCommand, Origin, Problem, scan};
use std::path::{Path, PathBuf};
use verona_types::layout::CLAUDE_DIR;

/// Imported files and path-specific diagnostics. Ordering is project first,
/// in the order of the searched directories, then personal, with paths sorted
/// within each directory.
#[derive(Debug)]
pub struct Report<T> {
    /// Successfully converted definitions.
    pub definitions: Vec<T>,
    /// Accepted definitions containing fields Verona could not represent.
    pub warnings: Vec<Warning>,
    /// Definitions or directories that could not be loaded.
    pub problems: Vec<Problem>,
}

/// A compatibility diagnostic for one accepted definition.
#[derive(Debug)]
pub struct Warning {
    /// File containing the unsupported feature.
    pub path: PathBuf,
    /// Unmapped field or behavior.
    pub message: String,
}

/// Imports Markdown commands from the project's and user's Claude `commands/` directories.
/// `personal` is the Claude configuration directory, ordinarily `~/.claude`.
#[must_use]
pub fn discover_commands(
    project: &Path,
    personal: Option<&Path>,
    sources: &Sources,
) -> Report<LocatedCommand> {
    collect(
        project,
        &[project.to_owned()],
        personal,
        "commands",
        true,
        |origin, base, path, text| {
            let relative = path.strip_prefix(base).map_err(|_| Cause::Outside)?;
            let Imported { value, warnings } = command(relative, text, sources)?;
            Ok(Imported {
                value: LocatedCommand {
                    command: value,
                    origin,
                    path: path.to_owned(),
                },
                warnings,
            })
        },
    )
}

/// Imports Markdown subagent profiles from the `.claude/agents` directory of
/// each of the project's `directories` and from the user's Claude `agents/`
/// directory.
///
/// A caller that selects the first profile with a name passes the directory
/// that wins first. For Claude Code that is the one closest to the working
/// directory. Each project file must resolve inside `project`.
/// <https://code.claude.com/docs/en/sub-agents#choose-the-subagent-scope>
#[must_use]
pub fn discover_agents(
    project: &Path,
    directories: &[PathBuf],
    personal: Option<&Path>,
    sources: &Sources,
) -> Report<LocatedAgent> {
    collect(
        project,
        directories,
        personal,
        "agents",
        false,
        |origin, _, path, text| {
            let Imported { value, warnings } = agent(path, text, sources)?;
            Ok(Imported {
                value: LocatedAgent {
                    agent: value,
                    origin,
                    path: path.to_owned(),
                },
                warnings,
            })
        },
    )
}

fn collect<T>(
    project: &Path,
    directories: &[PathBuf],
    personal: Option<&Path>,
    subdir: &str,
    recursive: bool,
    mut parse: impl FnMut(Origin, &Path, &Path, &str) -> Result<Imported<T>, Cause>,
) -> Report<T> {
    let mut report = Report {
        definitions: Vec::new(),
        problems: Vec::new(),
        warnings: Vec::new(),
    };
    let local = directories.iter().map(|directory| {
        let directory = directory.join(CLAUDE_DIR).join(subdir);
        (Origin::Project, project, directory)
    });
    for (origin, boundary, base) in
        local.chain(personal.map(|dir| (Origin::User, dir, dir.join(subdir))))
    {
        let result = scan(
            &mut report.problems,
            boundary,
            &base,
            recursive,
            |path, text| {
                let imported = parse(origin, &base, path, text)?;
                report.definitions.push(imported.value);
                report
                    .warnings
                    .extend(imported.warnings.into_iter().map(|message| Warning {
                        path: path.to_owned(),
                        message,
                    }));
                Ok(())
            },
        );
        if let Err(cause) = result {
            report.problems.push(Problem { path: base, cause });
        }
    }
    report
}
