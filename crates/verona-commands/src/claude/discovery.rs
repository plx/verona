//! Discover project and personal Claude definitions with path-specific diagnostics (#238, #1370, #1372).

use super::{Imported, Sources, agent, command};
use crate::discover::{Cause, Kind, LocatedAgent, LocatedCommand, Origin, Problem, Search};
use std::path::{Path, PathBuf};
use verona_config::boundary::DiscoveryGate;
use verona_types::{ConfigRoot, layout::CLAUDE_DIR};

/// Imported files and path-specific diagnostics. Ordering is project first,
/// in the order of the searched directories, then personal. Within each of these
/// the files closest to it come first, and those at one level are sorted by path.
/// Each file is here once, under the first path that leads to it.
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

/// Imports Markdown commands from the project's and user's Claude `commands/`
/// directories, with their subdirectories.
/// `personal` is the Claude configuration directory, ordinarily `~/.claude`.
#[must_use]
pub fn discover_commands(
    project: &ConfigRoot,
    personal: Option<&Path>,
    sources: &Sources,
    gate: &DiscoveryGate<'_>,
) -> Report<LocatedCommand> {
    collect(
        project,
        &[project.as_path().to_owned()],
        personal,
        "commands",
        Kind::ClaudeCommand,
        gate,
        |origin, base, path, text| {
            #[expect(
                clippy::map_err_ignore,
                reason = "each path starts with the directory that was searched, so this cannot fail"
            )]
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
/// directory. It reads their subdirectories too, which have no part in a
/// profile's name.
///
/// A caller that selects the first profile with a name passes the directory
/// that wins first. For Claude Code that is the one closest to the working
/// directory. Each project file must resolve inside `project`.
/// <https://code.claude.com/docs/en/sub-agents#choose-the-subagent-scope>
#[must_use]
pub fn discover_agents(
    project: &ConfigRoot,
    directories: &[PathBuf],
    personal: Option<&Path>,
    sources: &Sources,
    gate: &DiscoveryGate<'_>,
) -> Report<LocatedAgent> {
    collect(
        project,
        directories,
        personal,
        "agents",
        Kind::ClaudeAgent,
        gate,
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
    project: &ConfigRoot,
    directories: &[PathBuf],
    personal: Option<&Path>,
    subdir: &str,
    kind: Kind,
    gate: &DiscoveryGate<'_>,
    mut parse: impl FnMut(Origin, &Path, &Path, &str) -> Result<Imported<T>, Cause>,
) -> Report<T> {
    let mut definitions = Vec::new();
    let mut warnings = Vec::new();
    let mut search = Search::new(kind, gate);
    let local = directories.iter().map(|directory| {
        let directory = directory.join(CLAUDE_DIR).join(subdir);
        (Origin::Project, project.as_path(), directory)
    });
    for (origin, boundary, base) in
        local.chain(personal.map(|dir| (Origin::User, dir, dir.join(subdir))))
    {
        search.scan(boundary, &base, |path, text| {
            let imported = parse(origin, &base, path, text)?;
            definitions.push(imported.value);
            warnings.extend(imported.warnings.into_iter().map(|message| Warning {
                path: path.to_owned(),
                message,
            }));
            Ok(())
        });
    }
    Report {
        definitions,
        warnings,
        problems: search.problems,
    }
}
