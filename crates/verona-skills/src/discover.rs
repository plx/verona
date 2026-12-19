//! Discover skills beneath explicit project and user roots (#179).

use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
};

use thiserror::Error;
use verona_config::{load::PROJECT_DIR, paths::StorageLayout};

use crate::skill::Skill;
use verona_types::error::ErrorChain;

/// One directory of skill packages and the filesystem boundary for its links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
    /// Directory whose immediate children may contain SKILL.md files.
    pub directory: PathBuf,
    /// Host-selected directory that must contain each resolved source file.
    pub boundary: PathBuf,
}

/// Standard roots, ordered from the working directory up to the project root,
/// then Verona's user configuration and conventional per-user layouts.
///
/// # Errors
/// The working directory and project must exist, and the working directory must be in the project.
pub fn standard_roots(
    layout: &StorageLayout,
    project: &Path,
    cwd: &Path,
    home: Option<&Path>,
) -> io::Result<Vec<Root>> {
    let project = project.canonicalize()?;
    let cwd = cwd.canonicalize()?;
    if !cwd.starts_with(&project) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "working directory outside the skill discovery project",
        ));
    }
    let mut roots = Vec::new();
    for dir in cwd.ancestors().take_while(|p| p.starts_with(&project)) {
        for name in [PROJECT_DIR, ".agents", ".claude", ".codex"] {
            roots.push(Root {
                directory: dir.join(name).join("skills"),
                boundary: project.clone(),
            });
        }
    }
    roots.push(Root {
        directory: layout.config_dir().join("skills"),
        boundary: layout.config_dir().to_owned(),
    });
    if let Some(home) = home {
        for name in [".agents", ".claude", ".codex"] {
            roots.push(Root {
                directory: home.join(name).join("skills"),
                boundary: home.to_owned(),
            });
        }
    }
    Ok(roots)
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

/// One file or root that could not be loaded.
#[derive(Debug, Error)]
#[error("{}: {}", path.display(), ErrorChain::new(cause))]
pub struct Problem {
    /// Path of the failing entry.
    pub path: PathBuf,
    /// Why this entry was skipped.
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
    Format(#[from] crate::skill::Error),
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
#[must_use]
pub fn discover(roots: &[Root]) -> Discovery {
    let mut found = Discovery::default();
    let mut seen = HashSet::new();
    for root in roots {
        if let Err(cause) = scan_root(root, &mut seen, &mut found) {
            found.problems.push(Problem {
                path: root.directory.clone(),
                cause,
            });
        }
    }
    found
}

fn scan_root(root: &Root, seen: &mut HashSet<PathBuf>, found: &mut Discovery) -> Result<(), Cause> {
    let dir = match root.directory.canonicalize() {
        Ok(p) => p,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let boundary = root.boundary.canonicalize()?;
    if !dir.starts_with(&boundary) {
        return Err(Cause::Outside);
    }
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
        if let Err(problem) = scan_package(&package, root, &boundary, seen, found) {
            found.problems.push(problem);
        }
    }
    Ok(())
}

fn scan_package(
    package: &Path,
    root: &Root,
    boundary: &Path,
    seen: &mut HashSet<PathBuf>,
    found: &mut Discovery,
) -> Result<(), Problem> {
    let at_package = |cause| Problem {
        path: package.to_owned(),
        cause,
    };
    let physical = package
        .canonicalize()
        .map_err(|e| at_package(Cause::Io(e)))?;
    if !physical.is_dir() {
        return Ok(());
    }
    if !physical.starts_with(boundary) {
        return Err(at_package(Cause::Outside));
    }
    for name in ["SKILL.md", "skill.md"] {
        let path = package.join(name);
        let at_file = |cause| Problem {
            path: path.clone(),
            cause,
        };
        let canonical = match path.canonicalize() {
            Ok(p) => p,
            Err(e) if e.kind() == io::ErrorKind::NotFound && !path.is_symlink() => continue,
            Err(e) => return Err(at_file(Cause::Io(e))),
        };
        if !canonical.starts_with(boundary) {
            return Err(at_file(Cause::Outside));
        }
        if seen.contains(&canonical) {
            return Ok(());
        }
        if !canonical.is_file() {
            return Err(at_file(Cause::NotFile));
        }
        let directory = package
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| at_package(Cause::Name))?;
        let text = fs::read_to_string(&canonical).map_err(|e| at_file(Cause::Io(e)))?;
        let skill = Skill::parse(directory, &text).map_err(|e| at_file(Cause::Format(e)))?;
        seen.insert(canonical);
        found.skills.push(LocatedSkill {
            path,
            package_root: physical,
            root: root.clone(),
            skill,
            source: text,
        });
        break;
    }
    Ok(())
}
