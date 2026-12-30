//! Explicit per-session Git worktrees (#216).
//!
//! A worktree starts detached at the source checkout's committed HEAD. Its
//! absolute path is part of the initial project assignment (spec 3.7–3.8),
//! so a cold load selects the same directory without ambient Git discovery.

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::Command,
};

use serde::{Deserialize, Serialize};
use verona_model::{
    id::{Seq, SessionId},
    session::{RecordedWorkingDirectory, WorkingDirectoryNotUtf8},
    state::SessionState,
};
use verona_process::RunError;
use verona_store::{
    journal::{Journal, JournalError},
    layout::ProjectStore,
    sessions::{SessionError, SessionStart},
};
use verona_types::{AbsolutePath, error::ErrorChain};

use crate::{
    git::{GitCommandError, InspectError, command, open_for_status},
    oid::GitOid,
};

/// Why a session worktree could not be created or removed.
#[derive(Debug, thiserror::Error)]
pub enum WorktreeError {
    /// A checkout could not be opened, or its HEAD could not be read.
    #[error(transparent)]
    Inspect(#[from] InspectError),
    /// The repository has no working tree.
    #[error("expected a Git checkout")]
    NotACheckout,
    /// The project data directory is inside the source checkout or its Git
    /// directory.
    #[error("session worktrees require a separate project data directory")]
    Overlap,
    /// The worktree's path cannot be recorded in the session.
    #[error("expected a UTF-8 worktree path")]
    NotUtf8,
    /// The directory that holds the worktrees is reached through a link.
    #[error("unexpected worktree parent")]
    UnexpectedParent,
    /// The session already has events.
    #[error("session already exists")]
    SessionExists,
    /// The worktree's directory could not be created. It may already exist.
    #[error("reserving the session worktree")]
    Reserve(#[source] io::Error),
    /// Any other file operation failed.
    #[error("accessing session worktree files")]
    Io(#[from] io::Error),
    /// The session could not be reserved, read or created.
    #[error(transparent)]
    Session(#[from] SessionError),
    /// Creating the session failed after its journal changed, so its
    /// worktree stays in place.
    #[error("session journal changed, worktree retained")]
    Retained(#[source] SessionError),
    /// Creating the session failed, and its journal could then not be read to
    /// see whether it has the session. The worktree stays in place. The read
    /// failure is the source, so the message has the creation failure with
    /// its causes (#791).
    #[error(
        "session creation failed ({}), cannot tell whether the session exists, worktree retained",
        ErrorChain::new(creation)
    )]
    Uncertain {
        /// Why the session could not be created.
        creation: SessionError,
        /// Why its journal could not be read.
        source: Box<JournalError>,
    },
    /// Creating the session failed, and then so did removing its worktree.
    /// The cleanup failure is the source, so the message has the creation
    /// failure with its causes.
    #[error(
        "session creation failed ({}), cleanup failed",
        ErrorChain::new(creation)
    )]
    Cleanup {
        /// Why the session could not be created.
        creation: SessionError,
        /// Why its worktree could not be removed.
        source: Box<Self>,
    },
    /// Git could not be started, or its output could not be read.
    #[error("running Git for a session worktree")]
    RunGit(#[from] RunError),
    /// Git ran and reported a failure.
    #[error(transparent)]
    Git(#[from] GitCommandError),
    /// The session has an operation that has not settled.
    #[error("session has outstanding operations")]
    OutstandingOperations,
    /// The session's recorded directory is not its managed worktree.
    #[error("session has no managed worktree at this location")]
    NotManaged,
    /// The worktree is now reached through a link.
    #[error("worktree path has changed")]
    PathChanged,
    /// The directory is not a worktree that Git linked to a repository.
    #[error("expected a linked Git worktree")]
    NotLinked,
    /// Verona's record in the worktree's Git directory could not be opened,
    /// for example because another checkout replaced the worktree.
    #[error("missing session worktree record")]
    MissingRecord(#[source] io::Error),
    /// Verona's record of the worktree could not be written or read as JSON.
    #[error("encoding or decoding the session worktree record")]
    Record(#[from] serde_json::Error),
    /// The record names another session or directory.
    #[error("worktree belongs to another session")]
    OtherSession,
    /// The worktree has a branch, or a commit other than its first.
    #[error("worktree HEAD has changed")]
    HeadChanged,
    /// The index hides some files from Git's status.
    #[error("worktree has unchecked index entries")]
    UncheckedEntries,
    /// The worktree has tracked, untracked or ignored changes.
    #[error("worktree contains changes")]
    Changed,
}

/// Create a new session backed by its own detached Git checkout.
///
/// The project data directory must be outside the source checkout. This
/// preserves the project assignment, configuration and title in `start`,
/// replacing only its working directory. Pass the recorded path to the
/// session's tools and execution environment. The caller must have permission
/// to check out this repository.
///
/// # Errors
///
/// Returns an error for an existing session or destination, an unborn HEAD,
/// an unavailable Git checkout or a failed journal commit. If a journal
/// failure leaves the session empty, clean up the newly created worktree
/// when it is still safe to do so.
pub fn create_session(
    store: &ProjectStore,
    checkout: &Path,
    id: SessionId,
    mut start: SessionStart,
) -> Result<SessionState, WorktreeError> {
    let source = open_for_status(checkout)?;
    let source_root = source
        .workdir()
        .ok_or(WorktreeError::NotACheckout)?
        .canonicalize()?;
    let base = GitOid::from(source.head_id().map_err(InspectError::Head)?.detach());
    let directory = destination(store, id)?;
    let root = directory.as_path().to_owned();
    if root.starts_with(&source_root) || root.starts_with(source.common_dir().canonicalize()?) {
        return Err(WorktreeError::Overlap);
    }
    let recorded = RecordedWorkingDirectory::try_from(directory)
        .map_err(|WorkingDirectoryNotUtf8| WorktreeError::NotUtf8)?;
    start.project.working_directory = Some(recorded);
    let writer = store.reserve_session(id)?;
    if store.head(&id).map_err(SessionError::from)? != Seq::ZERO {
        return Err(WorktreeError::SessionExists);
    }
    let parent = root.parent().ok_or(WorktreeError::UnexpectedParent)?;
    fs::create_dir_all(parent)?;
    if parent.canonicalize()? != parent {
        return Err(WorktreeError::UnexpectedParent);
    }

    // Reserve an empty destination exclusively. Never reuse a directory
    // left by an interrupted creation or populated by another writer.
    fs::create_dir(&root).map_err(WorktreeError::Reserve)?;
    let mut add = git(&source_root);
    add.args(["worktree", "add", "--quiet", "--detach"])
        .arg(&root)
        .arg(base.to_string());
    if let Err(error) = run(add) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "only an empty directory goes, and the failure of Git is the one to report"
        )]
        let _ = fs::remove_dir(&root); // only succeeds if empty
        return Err(error);
    }
    let repo = linked_checkout(&root)?;
    let owner = Owner { id, root, base };
    let marker = fs::File::create_new(repo.git_dir().join(MARKER))?;
    serde_json::to_writer(&marker, &owner)?;
    marker.sync_all()?;

    match writer.create(start) {
        Ok(state) => Ok(state),
        Err(error) => {
            // A failed commit can have an uncertain outcome. Never remove
            // a checkout already assigned in a session's journal.
            match store.head(&id) {
                Ok(Seq::ZERO) => {}
                Ok(_) => return Err(WorktreeError::Retained(error)),
                Err(source) => {
                    return Err(WorktreeError::Uncertain {
                        creation: error,
                        source: Box::new(source),
                    });
                }
            }
            match remove_owned(&owner.root, id) {
                Ok(()) => Err(error.into()),
                Err(cleanup) => Err(WorktreeError::Cleanup {
                    creation: error,
                    source: Box::new(cleanup),
                }),
            }
        }
    }
}

/// Remove a session's clean managed worktree on explicit request.
///
/// Stop all users of the workspace and preserve any changes first. This
/// acquires the session writer lease but cannot coordinate external editors.
/// The journal retains its historical assignment. Removal never switches the
/// session to a different checkout or deletes a branch.
///
/// # Errors
///
/// Refuses an active writer, an outstanding operation, an unrelated or
/// replaced checkout, a changed HEAD, or tracked, untracked or ignored
/// changes. Git's own worktree checks apply as well.
pub fn remove(store: &ProjectStore, id: SessionId) -> Result<(), WorktreeError> {
    let _lease = store.reserve_session(id)?;
    let state = store.load_session(id)?;
    if state.operations.outstanding().next().is_some() {
        return Err(WorktreeError::OutstandingOperations);
    }
    let root = destination(store, id)?;
    if state.session.working_directory().as_ref() != Some(&root) {
        return Err(WorktreeError::NotManaged);
    }
    remove_owned(root.as_path(), id)
}

fn destination(store: &ProjectStore, id: SessionId) -> io::Result<AbsolutePath> {
    store
        .dir()
        .canonicalize()?
        .join("session-worktrees")
        .join(id.to_string())
        .try_into()
        .map_err(io::Error::other)
}

// Kept in Git's per-worktree administration directory. A different
// checkout created later at the same pathname cannot inherit this record.
const MARKER: &str = "verona-session.json";

#[derive(Serialize, Deserialize)]
struct Owner {
    id: SessionId,
    root: PathBuf,
    base: GitOid,
}

fn linked_checkout(root: &Path) -> Result<gix::Repository, WorktreeError> {
    if root.canonicalize()? != root {
        return Err(WorktreeError::PathChanged);
    }
    let repo = open_for_status(root)?;
    let linked = repo
        .workdir()
        .ok_or(WorktreeError::NotACheckout)?
        .canonicalize()?
        == root
        && repo.git_dir().canonicalize()?.parent()
            == Some(&repo.common_dir().canonicalize()?.join("worktrees"));
    if linked {
        Ok(repo)
    } else {
        Err(WorktreeError::NotLinked)
    }
}

fn remove_owned(root: &Path, id: SessionId) -> Result<(), WorktreeError> {
    let repo = linked_checkout(root)?;
    let owner: Owner = serde_json::from_reader(
        fs::File::open(repo.git_dir().join(MARKER)).map_err(WorktreeError::MissingRecord)?,
    )?;
    if owner.id != id || owner.root != root {
        return Err(WorktreeError::OtherSession);
    }
    if repo.head_name().map_err(InspectError::Head)?.is_some()
        || repo.head_id().map_err(InspectError::Head)? != owner.base.object_id()
    {
        return Err(WorktreeError::HeadChanged);
    }

    // A clean status alone misses ignored files and index entries marked
    // assume-unchanged or skip-worktree. Only ordinary cached entries (H)
    // are eligible for automatic cleanup.
    let mut list = git(root);
    list.args(["ls-files", "-v", "-z"]);
    let files = run(list)?;
    let checked = files
        .split(|b| *b == 0)
        .all(|entry| entry.is_empty() || entry.starts_with(b"H "));
    if !checked {
        return Err(WorktreeError::UncheckedEntries);
    }
    let mut status = git(root);
    status.args([
        "status",
        "--porcelain=v1",
        "-z",
        "--ignored",
        "--untracked-files=all",
        "--ignore-submodules=none",
    ]);
    if !run(status)?.is_empty() {
        return Err(WorktreeError::Changed);
    }
    // Operate from the common Git directory so Git can safely remove the
    // linked checkout, even if the source was itself a linked worktree.
    let mut remove = git(repo.common_dir());
    remove.args(["worktree", "remove"]).arg(root);
    run(remove)?;
    Ok(())
}

fn git(cwd: &Path) -> Command {
    let mut cmd = command(cwd);
    cmd.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "submodule.recurse=false",
    ]);
    cmd
}

fn run(cmd: Command) -> Result<Vec<u8>, WorktreeError> {
    let output = crate::git::output(cmd)?;
    Ok(crate::git::checked_output(output, "worktree")?)
}

#[test]
fn a_failed_cleanup_shows_the_creation_failure_and_then_its_own_cause() {
    let error = WorktreeError::Cleanup {
        creation: SessionError::Lease(io::Error::other("disk full")),
        source: Box::new(WorktreeError::Changed),
    };
    assert_eq!(
        ErrorChain::new(&error).to_string(),
        "session creation failed (session writer lease: disk full), cleanup failed: \
         worktree contains changes"
    );
}

/// The marker of a version before #783, when `base` was a string.
#[test]
fn an_earlier_marker_keeps_its_bytes() {
    let json = concat!(
        r#"{"id":"ses_0123456789abcdef0123456789abcdef","#,
        r#""root":"/data/session-worktrees/ses_0123456789abcdef0123456789abcdef","#,
        r#""base":"4b825dc642cb6eb9a060e54bf8d69288fbee4904"}"#,
    );
    let owner: Owner = serde_json::from_str(json).unwrap();
    assert_eq!(serde_json::to_string(&owner).unwrap(), json);
}
