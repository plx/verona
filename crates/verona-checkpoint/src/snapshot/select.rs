//! Working-tree selection, exclusion priority and recorded omissions (#190).
//!
//! The agent ignore file excludes paths from a checkpoint. Selection reads
//! only the one at the checkout root, named [`DEFAULT_AGENT_IGNORE_FILE`],
//! together with `.worktreeinclude` beside it. That differs on purpose from
//! the file tools, which honor agent ignore files in every directory and
//! above the root, under a name the host can configure
//! (`verona_tools_fs::ignore::IgnoreOptions`). What a snapshot excludes
//! decides what a later restore leaves alone, so it comes from the checkout
//! alone, the same way at capture and at restore, whatever a session's tool
//! settings are or whatever lies above the checkout. A file excluded only by
//! a nested agent ignore file is still captured; the tools keep the agent
//! away from it either way (#745).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use verona_tools_fs::ignore::DEFAULT_AGENT_IGNORE_FILE;
use verona_types::layout::GIT_MARKER;

use super::{CheckpointError, CheckpointPath, GitCheckpoints, metadata, tree};

pub(super) struct Selection {
    pub(super) files: BTreeMap<CheckpointPath, u32>,
    pub(super) skipped: Vec<CheckpointPath>,
    pub(super) excluded: BTreeSet<CheckpointPath>,
}

impl GitCheckpoints {
    pub(super) fn select(&self, record_exclusions: bool) -> Result<Selection, CheckpointError> {
        let exclude = patterns(&self.root, DEFAULT_AGENT_IGNORE_FILE)?;
        let include = patterns(&self.root, ".worktreeinclude")?;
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
        };
        for path in paths {
            if matches(&exclude, &path) {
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

fn patterns(root: &Path, name: &'static str) -> Result<Gitignore, CheckpointError> {
    let path = root.join(name);
    let mut builder = GitignoreBuilder::new(root);
    if let Some(meta) = metadata(&path)? {
        if !meta.is_file() {
            return Err(CheckpointError::IgnoreFile { name });
        }
        if let Some(error) = builder.add(&path) {
            return Err(error.into());
        }
    }
    Ok(builder.build()?)
}

fn matches(patterns: &Gitignore, path: &Path) -> bool {
    patterns
        .matched_path_or_any_parents(path, false)
        .is_ignore()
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
