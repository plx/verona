//! Explicit per-session Git worktrees (#216).
//!
//! A worktree starts detached at the source checkout's committed HEAD. Its
//! absolute path is part of the initial project assignment (spec 3.7–3.8),
//! so a cold load selects the same directory without ambient Git discovery.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use verona_model::{
    id::{Seq, SessionId},
    state::SessionState,
};
use verona_store::{journal::Journal, layout::ProjectStore, sessions::SessionStart};

use crate::git::{command, open_for_status};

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
) -> Result<SessionState> {
    let source = open_for_status(checkout)?;
    let source_root = source
        .workdir()
        .context("expected a Git checkout")?
        .canonicalize()?;
    let base = source.head_id()?.to_string();
    let root = destination(store, id)?;
    ensure!(
        !root.starts_with(&source_root) && !root.starts_with(source.common_dir().canonicalize()?),
        "session worktrees require a separate project data directory"
    );
    start.project.working_directory = Some(
        root.to_str()
            .context("expected a UTF-8 worktree path")?
            .into(),
    );
    let lease = store.try_session_writer(id)?;
    ensure!(
        store.head(&id.to_string())? == Seq::ZERO,
        "session already exists"
    );
    let parent = root.parent().context("expected worktree parent")?;
    fs::create_dir_all(parent)?;
    ensure!(
        parent.canonicalize()? == parent,
        "unexpected worktree parent"
    );

    // Reserve an empty destination exclusively. Never reuse a directory
    // left by an interrupted creation or populated by another writer.
    fs::create_dir(&root).context("reserving the session worktree")?;
    if let Err(error) = run(git(&source_root)
        .args(["worktree", "add", "--quiet", "--detach"])
        .arg(&root)
        .arg(&base))
    {
        let _ = fs::remove_dir(&root); // only succeeds if empty
        return Err(error);
    }
    let repo = linked_checkout(&root)?;
    let owner = Owner { id, root, base };
    let marker = fs::File::create_new(repo.git_dir().join(MARKER))?;
    serde_json::to_writer(&marker, &owner)?;
    marker.sync_all()?;

    // The ordinary session entry point takes this lease itself and
    // atomically checks the empty journal again at commit.
    drop(lease);
    match store.create_session(id, start) {
        Ok(state) => Ok(state),
        Err(error) => {
            // A failed commit can have an uncertain outcome. Never remove
            // a checkout already assigned in a session's journal.
            let Ok(_lease) = store.try_session_writer(id) else {
                return Err(error).context("writer active, session worktree retained");
            };
            if store.head(&id.to_string())? != Seq::ZERO {
                return Err(error).context("session journal changed, worktree retained");
            }
            remove_owned(&owner.root, id)
                .with_context(|| format!("session creation failed ({error}), cleanup failed"))?;
            Err(error.into())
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
pub fn remove(store: &ProjectStore, id: SessionId) -> Result<()> {
    let _lease = store.try_session_writer(id)?;
    let state = store.load_session(id)?;
    ensure!(
        state.operations.outstanding().next().is_none(),
        "session has outstanding operations"
    );
    let root = destination(store, id)?;
    ensure!(
        state.session.working_directory().map(Path::new) == Some(root.as_path()),
        "session has no managed worktree at this location"
    );
    remove_owned(&root, id)
}

fn destination(store: &ProjectStore, id: SessionId) -> Result<PathBuf> {
    Ok(store
        .dir()
        .canonicalize()?
        .join("session-worktrees")
        .join(id.to_string()))
}

// Kept in Git's per-worktree administration directory. A different
// checkout created later at the same pathname cannot inherit this record.
const MARKER: &str = "verona-session.json";

#[derive(Serialize, Deserialize)]
struct Owner {
    id: SessionId,
    root: PathBuf,
    base: String,
}

fn linked_checkout(root: &Path) -> Result<gix::Repository> {
    ensure!(root.canonicalize()? == root, "worktree path has changed");
    let repo = open_for_status(root)?;
    ensure!(
        repo.workdir()
            .context("expected a checkout")?
            .canonicalize()?
            == root
            && repo.git_dir().canonicalize()?.parent()
                == Some(&repo.common_dir().canonicalize()?.join("worktrees")),
        "expected a linked Git worktree"
    );
    Ok(repo)
}

fn remove_owned(root: &Path, id: SessionId) -> Result<()> {
    let repo = linked_checkout(root)?;
    let owner: Owner = serde_json::from_reader(
        fs::File::open(repo.git_dir().join(MARKER)).context("missing session worktree record")?,
    )?;
    ensure!(
        owner.id == id && owner.root == root,
        "worktree belongs to another session"
    );
    ensure!(
        repo.head_name()?.is_none()
            && repo.head_id()? == gix::ObjectId::from_hex(owner.base.as_bytes())?,
        "worktree HEAD has changed"
    );

    // A clean status alone misses ignored files and index entries marked
    // assume-unchanged or skip-worktree. Only ordinary cached entries (H)
    // are eligible for automatic cleanup.
    let files = run(git(root).args(["ls-files", "-v", "-z"]))?;
    ensure!(
        files
            .split(|b| *b == 0)
            .all(|entry| entry.is_empty() || entry.starts_with(b"H ")),
        "worktree has unchecked index entries"
    );
    ensure!(
        run(git(root).args([
            "status",
            "--porcelain=v1",
            "-z",
            "--ignored",
            "--untracked-files=all",
            "--ignore-submodules=none"
        ]))?
        .is_empty(),
        "worktree contains changes"
    );
    // Operate from the common Git directory so Git can safely remove the
    // linked checkout, even if the source was itself a linked worktree.
    run(git(repo.common_dir())
        .args(["worktree", "remove"])
        .arg(root))?;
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

fn run(cmd: &mut Command) -> Result<Vec<u8>> {
    let output = cmd.output().context("running Git for a session worktree")?;
    ensure!(
        output.status.success(),
        "Git worktree command failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}
