# Review notes: verona-checkpoint

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-checkpoint`.

- Every Git child starts from `git::command`. It clears the environment
  and passes on only `PATH`, `HOME`, `XDG_CONFIG_HOME` and `SystemRoot`,
  so a caller's `GIT_DIR`, `GIT_INDEX_FILE` or alternate object database
  never reaches Git. On macOS it starts Git through `/usr/bin/env`, so
  Rust does not fall back to `fork`, which crashed (PR #710).
- A capture uses a temporary index in `file-checkpoints.git` and leaves
  the working repository's index, objects, commits and branches alone. A
  restore writes files and never runs a Git checkout or reset. The
  checkpoint database stays outside the workspace
  (`GitCheckpoints::open`). ([README](README.md))
- `restore_files` checks every object and obstruction before it deletes
  anything, and never removes a skipped or excluded file. It leaves alone a
  captured file that is excluded now and was not by the rules of an earlier
  version, so that a checkpoint from before #1339, #1373 or #1475 still
  restores. A path joins the workspace root only as a `CheckpointPath`: normal
  components only, and no `.git`. `tree::relative` makes one from Git's names,
  and a stored `Snapshot.skipped` runs the same check when it is read.
- `restore_files` compares captured, current and excluded paths by the name
  that the disk has (`DiskNames::stored`, `src/snapshot/spelling.rs`), so two
  spellings of one file are one file where case is ignored. It never removes
  one of them to write the other. Where case counts, no path changes.
- On failure `Workspace::capture` returns `None`, so drift is unknown
  (spec 8.7). `Evidence::capture_error` exposes the cause and
  `Checkpoints::observe` (`crates/verona-core/src/checkpoints.rs`) logs a
  warning. If `changed_paths` or `skipped_paths` returns `None`,
  `Evidence::paths_error` has the cause and `Checkpoints::rewind` logs one.
  Both lists go to the model, so they leave out each path that `VisiblePaths`
  hides, judged by its exact name. A person may see `CheckpointStore`'s lists.
  `Snapshot.skipped` stores non-UTF-8 names as `{"bytes":"<hex>"}`.
  Skipped names stay exact, because `restore_files` protects them.
  ([spec](../../docs/spec/data-model.md))
- `git::inspect` (`src/git.rs`) returns `Ok(None)` only if discovery finds
  no repository. A bare repository, a failed status walk or an unreadable
  HEAD returns an error that the caller can report.
- Stored descriptors still decode: the `Snapshot` JSON in the object store
  (`tree`, `skipped` and `exclusions`) and the worktree marker
  `verona-session.json`. Their object ids are `GitOid`s, which refuse any
  other text and write back the text they read. `Evidence::snapshot` checks a
  descriptor against its `WorkspaceRef` before using it.
- `worktree::remove` deletes only a session's own clean worktree: it takes
  the writer lease and refuses outstanding operations, a moved HEAD and
  tracked, untracked or ignored changes. A missing worktree is reported,
  never replaced by the source checkout. ([README](README.md))
