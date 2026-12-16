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
  anything, and never removes a skipped or excluded file. A path joins the
  workspace root only after `tree::relative` accepts it: normal
  components only, and no `.git`. Today `Snapshot.skipped` is
  deserialized without that check ({{KEY:workspace-paths}}).
- A capture failure keeps its cause. `Workspace::capture` returns `Option`
  by design, because a missing reference means drift is unknown (spec
  8.7), but the error is logged or exposed, not dropped. Today
  `Evidence::capture` calls `.ok()`, and one oversized untracked file with
  a non-UTF-8 name fails every capture ({{KEY:checkpoint-non-utf8}}).
  Skipped names stay exact, because `restore_files` protects them.
  ([spec](../../docs/spec/data-model.md))
- `git::inspect` tells "no repository" apart from a repository it cannot
  read. Today both fail alike, and the CLI tells the model "not in a git
  repository" ({{KEY:false-facts}}).
- Stored descriptors still decode: the `Snapshot` JSON in the object store
  (`tree`, `skipped` and `exclusions`) and the worktree marker
  `verona-session.json`. `Evidence::snapshot` checks a descriptor against
  its `WorkspaceRef` before using it.
- `worktree::remove` deletes only a session's own clean worktree: it takes
  the writer lease and refuses outstanding operations, a moved HEAD and
  tracked, untracked or ignored changes. A missing worktree is reported,
  never replaced by the source checkout. ([README](README.md))
