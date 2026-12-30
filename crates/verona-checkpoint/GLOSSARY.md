# Glossary: verona-checkpoint

Shared terms and the Types table are in the
[root glossary](../../GLOSSARY.md); this file adds this crate's words.

## Terms

- **File checkpoint and snapshot**: a capture of workspace files, not a
  context checkpoint (see
  [Checkpoint](../../GLOSSARY.md#other-words-with-more-than-one-meaning)).
  `CheckpointStore::snapshot` returns a `Snapshot`, the reference to keep
  whole: `tree`, `skipped` and `exclusions`
  (`crates/verona-checkpoint/src/snapshot.rs`). Capturing, comparing and
  restoring are separate calls, and nothing restores files implicitly.
- **Checkpoint database**: `file-checkpoints.git`, a private Git object
  database in the project data directory, outside the workspace
  (`GitCheckpoints::open`, `crates/verona-checkpoint/src/snapshot.rs`). A
  capture uses a temporary index and leaves the working repository's index,
  objects, commits and branches alone.
- **Git object id**: `GitOid` (`crates/verona-checkpoint/src/oid.rs`), the
  full id of a commit, tree or blob. Its text is the lowercase hexadecimal that
  Git prints.
- **Tree**: `Snapshot.tree`, the `GitOid` of a tree in the checkpoint
  database. `WorkspaceRef.reference` (`crates/verona-model/src/workspace.rs`)
  carries its text, with `kind` set to `git_tree`.
- **File mode**: `FileMode`
  (`crates/verona-checkpoint/src/snapshot/tree.rs`), what a tree says a file
  is: regular, executable or a symbolic link. It is not the file's Unix
  permission bits.
- **Covered, skipped and excluded**: a covered file is in the tree. A
  skipped file is untracked and larger than the untracked limit,
  `DEFAULT_UNTRACKED_LIMIT` (10,000,000 bytes); `skipped` lists its
  workspace-relative path. An excluded file matched an ignore file at the
  workspace root (`.veronaignore`, or the ones `with_ignore_files` names), or
  Git's ignore rules without a `.worktreeinclude` match
  (`GitCheckpoints::select`,
  `crates/verona-checkpoint/src/snapshot/select.rs`); the private blob that
  `exclusions` names lists it. A restore leaves skipped and excluded files
  alone.
- **Workspace evidence**: `Evidence`
  (`crates/verona-checkpoint/src/journal.rs`) implements the model's
  `Workspace` trait: it takes a snapshot, stores the `Snapshot` as a JSON
  descriptor object, and returns a `WorkspaceRef`. On failure `capture`
  returns `None` and `capture_error` exposes the cause. `paths_error` does
  the same for the changed and skipped path lists, which hold only what
  `VisiblePaths` lets the model see. The descriptor stores skipped paths as
  UTF-8 strings or, for non-UTF-8 paths, `{"bytes":"<hex>"}` with lowercase hex
  digits.
- **Session worktree**: a detached Git worktree for one session, at
  `session-worktrees/<session_id>` in the project data directory
  (`worktree::create_session`, `crates/verona-checkpoint/src/worktree.rs`).
  Its absolute path is journaled as the session's working directory.
- **Git summary**: `GitSummary` (`crates/verona-checkpoint/src/git.rs`), the
  branch, commit and change counts of one checkout. `inspect` returns
  `Ok(None)` only when discovery finds no repository. The CLI's `git_state`
  (`crates/verona-cli/src/run/setup.rs`) maps that result to
  `GitFacts::NoRepository` and inspection errors to `GitFacts::Unavailable`.
  Each `InspectError` variant is the step that failed, so a diagnostic can
  name it without exposing the path or cause.
