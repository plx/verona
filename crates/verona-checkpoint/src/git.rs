//! Read-only Git checkout summaries for prompts and clients (#191).

use std::{fmt, path::Path};

use anyhow::{Context, Result, ensure};
use gix::{
    diff::index::Change,
    status::{Item, UntrackedFiles, index_worktree::iter::Summary},
};
use serde::Serialize;

/// Counts of file changes on one side of the Git index. A replacement of a file's kind counts as a modification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct DiffSummary {
    /// Files added on this side.
    pub added: usize,
    /// Files whose contents, type or mode changed.
    pub modified: usize,
    /// Files removed on this side.
    pub deleted: usize,
}

impl DiffSummary {
    /// Total changed paths on this side of the index.
    #[must_use]
    pub const fn total(self) -> usize {
        self.added + self.modified + self.deleted
    }
}

/// Branch, commit and change counts for one working tree, including linked worktrees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitSummary {
    /// Current local branch. Absent for detached HEAD.
    pub branch: Option<String>,
    /// Full current commit ID. Absent on an unborn branch.
    pub commit: Option<String>,
    /// Changes from the HEAD tree to the index.
    pub staged: DiffSummary,
    /// Changes from the index to tracked working tree files.
    pub unstaged: DiffSummary,
    /// Individual nonignored, untracked files.
    pub untracked: usize,
    /// Paths with unmerged index stages.
    pub conflicts: usize,
}

impl GitSummary {
    /// Whether all tracked changes, untracked files and conflicts are absent.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.staged.total() == 0
            && self.unstaged.total() == 0
            && self.untracked == 0
            && self.conflicts == 0
    }
}

impl fmt::Display for GitSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} staged (+{} ~{} -{}), {} unstaged (+{} ~{} -{}), {} untracked, {} conflicted",
            self.staged.total(),
            self.staged.added,
            self.staged.modified,
            self.staged.deleted,
            self.unstaged.total(),
            self.unstaged.added,
            self.unstaged.modified,
            self.unstaged.deleted,
            self.untracked,
            self.conflicts
        )
    }
}

/// Inspect a checkout from its root or any subdirectory. This reads the index without writing refreshed timestamps. Rename detection is disabled so moves count as a removed and an added path.
///
/// # Errors
/// Returns an error outside a working tree and when Git metadata cannot be read.
pub fn inspect(directory: &Path) -> Result<GitSummary> {
    // Prompt construction runs before checkout approval. Disable repository-controlled programs, including filters and filesystem monitors.
    let repo = gix::open::Options::isolated()
        .filter_config_section(|_| false)
        .discover(directory)
        .context("discovering Git checkout")?;
    ensure!(
        repo.workdir().is_some(),
        "Git repository has no working tree"
    );
    let head = repo.head().context("reading Git HEAD")?;
    let mut result = GitSummary {
        branch: head.referent_name().map(|name| name.shorten().to_string()),
        commit: head.id().map(|id| id.to_string()),
        staged: DiffSummary::default(),
        unstaged: DiffSummary::default(),
        untracked: 0,
        conflicts: 0,
    };
    let status = repo
        .status(gix::progress::Discard)?
        .untracked_files(UntrackedFiles::Files)
        .tree_index_track_renames(gix::status::tree_index::TrackRenames::Disabled)
        .index_worktree_rewrites(None)
        .into_iter([])?;
    for item in status {
        match item? {
            Item::TreeIndex(change) => match change {
                Change::Addition { .. } => result.staged.added += 1,
                Change::Deletion { .. } => result.staged.deleted += 1,
                Change::Modification { .. } => result.staged.modified += 1,
                Change::Rewrite { copy, .. } => {
                    result.staged.added += 1;
                    result.staged.deleted += usize::from(!copy);
                }
            },
            Item::IndexWorktree(change) => match change.summary() {
                Some(Summary::Added) => result.untracked += 1,
                Some(Summary::Modified | Summary::TypeChange) => result.unstaged.modified += 1,
                Some(Summary::Removed) => result.unstaged.deleted += 1,
                Some(Summary::Renamed) => {
                    result.unstaged.added += 1;
                    result.unstaged.deleted += 1;
                }
                Some(Summary::IntentToAdd | Summary::Copied) => result.unstaged.added += 1,
                Some(Summary::Conflict) => result.conflicts += 1,
                None => {}
            },
        }
    }
    Ok(result)
}
