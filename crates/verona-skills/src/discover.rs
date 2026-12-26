//! Discover skills beneath explicit project and user roots (#179).

use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
};

use thiserror::Error;

use crate::skill::{Skill, SkillError};
use verona_config::{
    boundary::{DiscoveryGate, Located, PathBoundary},
    canonical::CanonicalPath,
};

/// One directory of skill packages and the filesystem boundary for its links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
    /// Directory whose immediate children may contain SKILL.md files.
    pub directory: PathBuf,
    /// Host-selected directory that must contain each resolved source file.
    pub boundary: PathBuf,
}

/// An installed skill with its discovery path and origin.
#[derive(Debug)]
pub struct LocatedSkill {
    /// Path to the actual skill manifest as discovered.
    pub path: PathBuf,
    /// Physical package directory resolved inside the host's discovery boundary.
    pub package_root: PathBuf,
    /// Root from which the skill was discovered.
    pub root: Root,
    /// Validated skill content.
    pub skill: Skill,
    /// Exact source bytes, decoded as UTF-8 in the same read used for validation.
    pub source: String,
}

/// One file or root that could not be loaded. The message is only its path.
#[derive(Debug, Error)]
#[error("{}", path.display())]
pub struct Problem {
    /// Path of the failing entry.
    pub path: PathBuf,
    /// Why this entry was skipped.
    #[source]
    pub cause: Cause,
}

/// Reason for skipping a skill or search root.
#[derive(Debug, Error)]
pub enum Cause {
    /// A filesystem error.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The YAML or Agent Skills format is invalid.
    #[error(transparent)]
    Format(#[from] SkillError),
    /// A project-controlled link points outside the host-supplied boundary.
    #[error("skill source resolves outside its discovery boundary")]
    Outside,
    /// A manifest exists but is not a regular file.
    #[error("expected a regular SKILL.md file")]
    NotFile,
    /// The skill directory cannot provide a Unicode name.
    #[error("skill directory name is not valid Unicode")]
    Name,
}

/// Deterministic results, including failures alongside successfully parsed skills.
#[derive(Debug, Default)]
pub struct Discovery {
    /// Valid physical manifests, ordered by root and then directory name.
    pub skills: Vec<LocatedSkill>,
    /// Failures with their paths.
    pub problems: Vec<Problem>,
}

/// Scan immediate package directories. Missing optional roots and directories
/// without a SKILL.md are ignored. Other failures retain path provenance.
/// Identically named skills from distinct manifests remain distinguishable.
/// Each manifest must pass the host's `gate` before its text is read.
#[must_use]
pub fn discover(roots: &[Root], gate: &DiscoveryGate<'_>) -> Discovery {
    let mut found = Discovery::default();
    let mut seen = HashSet::new();
    for root in roots {
        if let Err(cause) = scan_root(root, gate, &mut seen, &mut found) {
            found.problems.push(Problem {
                path: root.directory.clone(),
                cause,
            });
        }
    }
    found
}

fn scan_root(
    root: &Root,
    gate: &DiscoveryGate<'_>,
    seen: &mut HashSet<CanonicalPath>,
    found: &mut Discovery,
) -> Result<(), Cause> {
    // Look before resolving the boundary: when there is nothing to scan, the
    // boundary need not exist either. A dangling link is no directory.
    if !root.directory.try_exists()? {
        return Ok(());
    }
    let boundary = PathBoundary::resolve(&root.boundary)?;
    let dir = match boundary.locate(&root.directory)? {
        Located::Inside(dir) => dir,
        Located::Outside(_) => return Err(Cause::Outside),
        Located::Missing(_) => return Ok(()),
    };
    let mut packages = Vec::new();
    for entry in fs::read_dir(&dir)? {
        match entry {
            Ok(entry) => packages.push(root.directory.join(entry.file_name())),
            Err(e) => found.problems.push(Problem {
                path: root.directory.clone(),
                cause: e.into(),
            }),
        }
    }
    packages.sort();
    for package in packages {
        if let Err(problem) = scan_package(&package, root, &boundary, gate, seen, found) {
            found.problems.push(problem);
        }
    }
    Ok(())
}

fn scan_package(
    package: &Path,
    root: &Root,
    boundary: &PathBoundary,
    gate: &DiscoveryGate<'_>,
    seen: &mut HashSet<CanonicalPath>,
    found: &mut Discovery,
) -> Result<(), Problem> {
    let at_package = |cause| Problem {
        path: package.to_owned(),
        cause,
    };
    let physical = match boundary
        .locate(package)
        .map_err(|e| at_package(Cause::Io(e)))?
    {
        // Only a directory is a package, so a link to any file is ignored.
        Located::Inside(path) | Located::Outside(path) if !path.as_path().is_dir() => return Ok(()),
        Located::Inside(path) => path,
        Located::Outside(_) => return Err(at_package(Cause::Outside)),
        Located::Missing(e) => return Err(at_package(Cause::Io(e))),
    };
    for name in ["SKILL.md", "skill.md"] {
        let path = package.join(name);
        let at_file = |cause| Problem {
            path: path.clone(),
            cause,
        };
        let canonical = match boundary.locate(&path).map_err(|e| at_file(Cause::Io(e)))? {
            Located::Inside(path) => path,
            Located::Outside(_) => return Err(at_file(Cause::Outside)),
            Located::Missing(_) => continue,
        };
        if seen.contains(&canonical) {
            return Ok(());
        }
        if !canonical.as_path().is_file() {
            return Err(at_file(Cause::NotFile));
        }
        let directory = package
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| at_package(Cause::Name))?;
        gate(&path, &canonical).map_err(|e| at_file(Cause::Io(e)))?;
        let text = fs::read_to_string(&canonical).map_err(|e| at_file(Cause::Io(e)))?;
        let skill = Skill::parse(directory, &text).map_err(|e| at_file(Cause::Format(e)))?;
        seen.insert(canonical);
        found.skills.push(LocatedSkill {
            path,
            package_root: physical.into_path_buf(),
            root: root.clone(),
            skill,
            source: text,
        });
        break;
    }
    Ok(())
}
