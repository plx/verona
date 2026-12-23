//! Working-tree selection, exclusion priority and recorded omissions (#190).
//!
//! The ignore files that [`GitCheckpoints::with_ignore_files`] names exclude
//! paths from a checkpoint, `.veronaignore` alone unless the host says
//! otherwise (#869). A path is left out when any one of them excludes it.
//! Selection reads only the ones at the checkout root, together with
//! `.worktreeinclude` beside them.
//!
//! What the model may see is another question, with a list of ignore files of
//! its own that the file tools honor in every directory and above the root
//! (`verona_tools_fs::visibility::PathVisibility`). What a snapshot excludes
//! decides what a later restore leaves alone, so it comes from the checkout
//! alone, whatever lies above it. A file excluded only by a nested ignore file
//! is still captured, and the tools keep the model away from it either way
//! (#745).
//!
//! The patterns ignore case where those of the file tools do, so a checkpoint
//! leaves out a path that differs from its pattern only in case (#1339). Both
//! crates match with [`IgnorePatterns`]. Git lists the paths. It spells a
//! tracked one as its index does, which can differ in case from the name on
//! the disk, and it applies its own `core.ignoreCase` to the patterns in
//! `.gitignore`. Case always counts for `.worktreeinclude`.
//!
//! Selection asks nothing of the links in a path, so it does not use
//! [`verona_types::links`]: it stores a link as a link and skips a path whose
//! parent is one.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use verona_config::ignore_patterns::{IgnorePatterns, ignores_case_in};
use verona_types::{IgnoreFileName, layout::GIT_MARKER};

use super::{CheckpointError, CheckpointPath, GitCheckpoints, metadata, tree};

pub(super) struct Selection {
    pub(super) files: BTreeMap<CheckpointPath, u32>,
    pub(super) skipped: Vec<CheckpointPath>,
    pub(super) excluded: BTreeSet<CheckpointPath>,
    /// What the ignore files excluded from `files`. A restore asks this and
    /// does not read them again. If they changed in between, a file in `files`
    /// could count as hidden, and the restore would remove it as an addition.
    pub(super) exclusions: Exclusions,
}

impl GitCheckpoints {
    pub(super) fn select(&self, record_exclusions: bool) -> Result<Selection, CheckpointError> {
        let exclusions = self.exclusions()?;
        let include = patterns(&self.root, ".worktreeinclude", false)?;
        let git = metadata(&self.root.join(GIT_MARKER))?.is_some();
        let tracked = if git {
            self.paths(true, &["--cached"])?
        } else {
            BTreeSet::new()
        };
        let mut paths = self.paths(git, &["--others", "--exclude-standard"])?;
        let mut excluded = BTreeSet::new();
        if record_exclusions || !include.is_empty() {
            for path in self.paths(git, &["--others", "--ignored", "--exclude-standard"])? {
                if !include.is_empty() && matches(&include, &path) {
                    paths.insert(path);
                } else if record_exclusions {
                    excluded.insert(path);
                }
            }
        }
        paths.extend(tracked.iter().cloned());
        let mut selected = Selection {
            files: BTreeMap::new(),
            skipped: Vec::new(),
            excluded,
            exclusions,
        };
        for path in paths {
            if selected.exclusions.exclude(&path) {
                if record_exclusions {
                    selected.excluded.insert(path);
                }
                continue;
            }
            if !self.plain_parents(&path)? {
                continue;
            }
            let Some(meta) = metadata(&self.root.join(&path))? else {
                // A tracked deletion belongs in neither the tree nor the
                // size-limit report.
                continue;
            };
            if meta.is_dir() {
                // A Git link belongs to the nested checkout.
                continue;
            }
            if !meta.is_file() && !meta.is_symlink() {
                return Err(CheckpointError::UnsupportedFile { path: path.into() });
            }
            if !tracked.contains(&path) && meta.len() > self.limit {
                selected.skipped.push(path);
            } else {
                selected.files.insert(path, mode(&meta));
            }
        }
        Ok(selected)
    }

    /// What the ignore files exclude now.
    fn exclusions(&self) -> Result<Exclusions, CheckpointError> {
        self.exclusions_where(|file| {
            self.ignores_case || ignores_case_in(&self.root, file.as_str())
        })
    }

    /// What the ignore files exclude when case counts, as it did for every
    /// checkpoint before #1339.
    pub(super) fn exclusions_with_case(&self) -> Result<Exclusions, CheckpointError> {
        self.exclusions_where(|_| false)
    }

    fn exclusions_where(
        &self,
        ignores_case: impl Fn(&IgnoreFileName) -> bool,
    ) -> Result<Exclusions, CheckpointError> {
        self.ignore_files
            .iter()
            .map(|file| patterns(&self.root, file.as_str(), ignores_case(file)))
            .collect::<Result<_, _>>()
            .map(Exclusions)
    }

    fn paths(
        &self,
        checkout: bool,
        flags: &[&str],
    ) -> Result<BTreeSet<CheckpointPath>, CheckpointError> {
        let mut command = tree::git(&self.root);
        if !checkout {
            // Don't discover a containing checkout when the supplied root
            // is a plain directory. Still respect standard Git ignore rules.
            command
                .env("GIT_DIR", &self.database)
                .env("GIT_WORK_TREE", &self.root);
        }
        command.args(["ls-files", "-z"]).args(flags);
        let bytes = tree::run(command)?;
        bytes
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty() && !p.ends_with(b"/"))
            .map(tree::relative)
            .collect()
    }

    // A tracked directory might since have been replaced with a symlink.
    // Never open an old index path through it or through a nested checkout.
    pub(super) fn plain_parents(&self, relative: &Path) -> Result<bool, CheckpointError> {
        let mut parent = self.root.clone();
        let mut parts = relative.iter().peekable();
        while let Some(name) = parts.next() {
            if parts.peek().is_none() {
                break;
            }
            parent.push(name);
            if !metadata(&parent)?.is_some_and(|m| m.is_dir())
                || metadata(&parent.join(GIT_MARKER))?.is_some()
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// The patterns of each ignore file.
pub(super) struct Exclusions(Vec<IgnorePatterns>);

impl Exclusions {
    /// Whether any one file excludes `path`.
    pub(super) fn exclude(&self, path: &Path) -> bool {
        self.0.iter().any(|file| matches(file, path))
    }
}

/// The patterns in the ignore file `name` at `root`, none when there is no
/// such file.
fn patterns(
    root: &Path,
    name: &str,
    ignores_case: bool,
) -> Result<IgnorePatterns, CheckpointError> {
    let path = root.join(name);
    let mut text = Vec::new();
    if let Some(meta) = metadata(&path)? {
        if !meta.is_file() {
            return Err(CheckpointError::IgnoreFile { name: name.into() });
        }
        text = fs::read(&path).map_err(|source| CheckpointError::Inspect { path, source })?;
    }
    IgnorePatterns::parse(root, &text, ignores_case).map_err(|source| {
        CheckpointError::IgnoreRules {
            name: name.into(),
            source,
        }
    })
}

/// Whether `patterns` match the file `path`, relative to the root. The deepest
/// name with a match decides, the file's own first and then those of the
/// directories above it.
fn matches(patterns: &IgnorePatterns, path: &Path) -> bool {
    path.ancestors()
        .enumerate()
        .find_map(|(above, name)| patterns.excludes(name, above > 0))
        .unwrap_or(false)
}

fn mode(meta: &fs::Metadata) -> u32 {
    if meta.is_symlink() {
        return tree::SYMLINK;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o100 != 0 {
            return tree::EXECUTABLE;
        }
    }
    tree::REGULAR
}
