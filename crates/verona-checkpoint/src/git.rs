//! Git checkout summaries (#191, #1071) and isolated Git commands (#676).

use std::{
    env, fmt,
    path::Path,
    process::{Command, ExitStatus, Output, Stdio},
};

use gix::{
    diff::index::Change,
    status::{Item, UntrackedFiles, index_worktree::iter::Summary},
};
use serde::Serialize;

use crate::oid::GitOid;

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
    /// Current commit ID. Absent on an unborn branch.
    pub commit: Option<GitOid>,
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

/// Why [`inspect`] could not describe a checkout (#1071).
///
/// Each variant is one step of the inspection, so a caller can report which
/// one failed without the Git error's text, which can hold private paths.
#[derive(Debug, thiserror::Error)]
pub enum InspectError {
    /// The repository could not be located or opened.
    #[error("discovering Git checkout")]
    Discovery(#[source] gix::Error),
    /// The repository has no worktree.
    #[error("Git repository has no working tree")]
    NoWorktree,
    /// The current reference could not be resolved.
    #[error("reading Git HEAD")]
    Head(#[source] gix::Error),
    /// The options for walking the checkout could not be read.
    #[error("reading Git status options")]
    StatusOptions(#[source] gix::Error),
    /// The index, worktree and HEAD could not be compared.
    #[error("reading Git status")]
    Status(#[source] gix::Error),
}

/// A Git command that ran and reported a failure. The message gives Git's
/// exit status, even when Git wrote no diagnostic.
#[derive(Debug, thiserror::Error)]
#[error("Git {operation} command failed ({status}){}", self.detail())]
pub struct GitCommandError {
    operation: &'static str,
    status: ExitStatus,
    stderr: String,
}

impl GitCommandError {
    fn detail(&self) -> String {
        match self.stderr.trim() {
            "" => String::new(),
            stderr => format!(": {stderr}"),
        }
    }
}

/// Inspect a checkout from its root or any subdirectory. This reads the index without writing refreshed timestamps. Rename detection is disabled so moves count as a removed and an added path.
///
/// Returns `Ok(None)` only when discovery finds no repository at or above `directory`.
///
/// # Errors
/// Returns an error for every other failure: `directory` cannot be read, the repository cannot be opened (for example because of a bad Git configuration file or `core.excludesFile`), the repository is bare, HEAD cannot be read or the status walk fails.
pub fn inspect(directory: &Path) -> Result<Option<GitSummary>, InspectError> {
    let Some(repo) = discover_for_status(directory)? else {
        return Ok(None);
    };
    if repo.workdir().is_none() {
        return Err(InspectError::NoWorktree);
    }
    let head = repo.head().map_err(InspectError::Head)?;
    let mut result = GitSummary {
        branch: head.referent_name().map(|name| name.shorten().to_string()),
        commit: head.id().map(|id| id.detach().into()),
        staged: DiffSummary::default(),
        unstaged: DiffSummary::default(),
        untracked: 0,
        conflicts: 0,
    };
    let walk = repo
        .dirwalk_options()
        .map_err(InspectError::StatusOptions)?;
    let status = repo
        .status(gix::progress::Discard)
        .map_err(InspectError::Status)?
        .index_worktree_options_mut(|options| options.dirwalk_options = Some(walk))
        .untracked_files(UntrackedFiles::Files)
        .tree_index_track_renames(gix::status::tree_index::TrackRenames::Disabled)
        .index_worktree_rewrites(None)
        .into_iter([])
        .map_err(InspectError::Status)?;
    for item in status {
        match item.map_err(InspectError::Status)? {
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
    Ok(Some(result))
}

pub(crate) fn open_for_status(directory: &Path) -> Result<gix::Repository, InspectError> {
    let repo = status_open_options()
        .discover(directory)
        .map_err(InspectError::Discovery)?;
    with_excludes_file(repo)
}

/// Like [`open_for_status`], but `Ok(None)` when discovery finds no repository.
fn discover_for_status(directory: &Path) -> Result<Option<gix::Repository>, InspectError> {
    match status_open_options().discover(directory) {
        Ok(repo) => with_excludes_file(repo).map(Some),
        Err(error) if found_no_repository(&error) => Ok(None),
        Err(error) => Err(InspectError::Discovery(error)),
    }
}

/// Whether discovery failed only because no repository exists at or above
/// the starting directory. An untrusted repository, an unreadable start and
/// every failure to open a found repository are real errors.
fn found_no_repository(error: &gix::Error) -> bool {
    use gix::discover::upwards::Error;
    matches!(
        error.downcast_any_ref::<Error>(),
        Some(
            Error::NoGitRepository { .. }
                | Error::NoGitRepositoryWithinCeiling { .. }
                | Error::NoGitRepositoryWithinFs { .. }
        )
    )
}

fn status_open_options() -> gix::open::Options {
    // Loading ignore rules requires the host's Git configuration and its HOME
    // and XDG paths. Only our explicit override can supply a sensitive setting
    // to the status engine, so checkout-controlled programs remain disabled.
    let mut permissions = gix::open::Permissions::isolated();
    permissions.config.user = true;
    permissions.config.git = true;
    permissions.config.system = true;
    permissions.config.includes = true;
    permissions.env.home = gix::sec::Permission::Allow;
    permissions.env.xdg_config_home = gix::sec::Permission::Allow;
    gix::open::Options::default()
        .permissions(permissions)
        .filter_config_section(|meta| meta.source == gix::config::Source::Api)
}

/// Re-adds the host's `core.excludesFile` as an API setting, the only
/// source [`status_open_options`] lets the status engine read.
fn with_excludes_file(mut repo: gix::Repository) -> Result<gix::Repository, InspectError> {
    if let Some(path) = repo.config_snapshot().string("core.excludesFile") {
        let mut override_value = gix::bstr::BString::from("core.excludesFile=");
        override_value.extend_from_slice(&path);
        let mut config = repo.config_snapshot_mut();
        config
            .append_config([override_value], gix::config::Source::Api)
            .map_err(InspectError::StatusOptions)?;
        config.commit().map_err(InspectError::StatusOptions)?;
    }
    Ok(repo)
}

/// Never inherit a caller's `GIT_DIR`, `GIT_OBJECT_DIRECTORY`,
/// `GIT_INDEX_FILE`, alternate object databases or command-line config.
///
/// Standard input is the null device unless the caller replaces it, and
/// both output streams are piped for [`output`].
#[expect(
    clippy::disallowed_methods,
    reason = "builds the Git command that `output` runs through verona_process::run, which kills its process group"
)]
pub(crate) fn command(cwd: &Path) -> Command {
    // Clearing and restoring PATH with a bare executable makes Rust fall
    // back to fork. A macOS system callback can abort that child before
    // exec. Let the system launcher resolve Git in the same environment
    // and working directory, without a shell or a fixed Git installation.
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut launcher = Command::new("/usr/bin/env");
        launcher.arg("git");
        launcher
    };
    #[cfg(not(target_os = "macos"))]
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd).env_clear();
    // Copies these parent variables into Git's cleared environment as they
    // are. Verona does not interpret them, so they do not come from the
    // host's environment snapshot.
    #[expect(
        clippy::disallowed_methods,
        reason = "copies named parent variables into Git's cleared environment, which Verona does not interpret"
    )]
    for key in ["PATH", "HOME", "XDG_CONFIG_HOME", "SystemRoot"] {
        if let Some(value) = env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.env("GIT_OPTIONAL_LOCKS", "0").args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.precomposeUnicode=false",
    ]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// Run a command built with [`command`] until it exits, with no timeout,
/// and return its output.
///
/// Git leads a process group of its own, and anything it leaves running in
/// that group is killed when it exits. The group is set without a `pre_exec`
/// hook, so on macOS the standard library still starts the absolute launcher
/// with `posix_spawn`, not `fork` (#676).
pub(crate) fn output(cmd: Command) -> Result<Output, verona_process::RunError> {
    verona_process::run(cmd, None)
}

pub(crate) fn checked_output(
    output: Output,
    operation: &'static str,
) -> Result<Vec<u8>, GitCommandError> {
    if !output.status.success() {
        return Err(GitCommandError {
            operation,
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    Ok(output.stdout)
}

#[test]
fn silent_git_failure_includes_the_exit_status() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("first"), "before")?;
    std::fs::write(dir.path().join("second"), "after")?;
    let mut diff = command(dir.path());
    diff.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", dir.path().join("no-config"))
        .args(["diff", "--no-index", "--quiet", "--", "first", "second"]);
    let output = output(diff)?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stderr, b"");
    let status = output.status;
    let error = checked_output(output, "checkpoint").expect_err("different files");
    assert_eq!(
        error.to_string(),
        format!("Git checkpoint command failed ({status})")
    );
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn mac_git_uses_an_absolute_launcher_and_the_supplied_path()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir()?;
    let bin = root.path().join("test tools");
    std::fs::create_dir(&bin)?;
    symlink("/bin/echo", bin.join("git"))?;
    let mut git = command(root.path());
    assert!(Path::new(git.get_program()).is_absolute());
    assert_eq!(git.get_current_dir(), Some(root.path()));
    assert!(git.get_envs().all(|(key, _)| matches!(
        key.to_str(),
        Some("PATH" | "HOME" | "XDG_CONFIG_HOME" | "SystemRoot" | "GIT_OPTIONAL_LOCKS")
    )));

    // A relative search directory also checks that the launcher has already
    // switched to the requested working directory when it looks up Git.
    git.env("PATH", "test tools").arg("literal $HOME *");
    let output = output(git)?;
    assert!(output.status.success());
    assert_eq!(
        output.stdout,
        b"-c core.fsmonitor=false -c core.precomposeUnicode=false literal $HOME *\n"
    );
    Ok(())
}
