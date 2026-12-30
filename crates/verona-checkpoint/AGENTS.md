# Agent notes: verona-checkpoint

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns file checkpoints in the private `file-checkpoints.git`
  (`GitCheckpoints`), session worktrees, the model's `Workspace` evidence
  (`Evidence`) and `git::inspect`.
- Owns what a snapshot excludes, not what the model may see (`PathVisibility`,
  `crates/verona-tools-fs/src/visibility.rs`). `GitCheckpoints::select`
  reads the ignore files from `with_ignore_files` only at the checkout root,
  on purpose: what a snapshot excludes decides what a restore leaves alone.
- Match an ignore file with `IgnorePatterns`
  (`crates/verona-config/src/ignore_patterns.rs`), as the file tools do, so
  that both follow one rule for case. Exclude what any `Reading` of it does.
  Never let a `!` line bring back a file in an excluded directory. The property
  test in `crates/verona-core/src/checkpoints/tests/hidden.rs` compares the two.

## Rules

- Start every Git child from `git::command`. Keep its cleared environment
  (only `PATH`, `HOME`, `XDG_CONFIG_HOME` and `SystemRoot` pass) and its
  macOS launch through `/usr/bin/env`, which avoids a `fork` crash
  (PR #710). Run it with `git::output`, which kills its process group
  through `verona_process::run`.
- Never change the working repository's index, objects or refs, and never
  restore with a Git checkout or reset.
- Join a stored path to the workspace only as a `CheckpointPath`, which
  `tree::relative` and the decoding of `Snapshot.skipped` both check.
- Compare paths in a restore by `DiskNames::stored`
  (`crates/verona-checkpoint/src/snapshot/spelling.rs`). Two spellings can be
  one file.
- Keep the cause of a failed capture in `Evidence::capture_error`, and of a
  missing path list in `Evidence::paths_error`, so `verona-core` can log it.
- Pass each path that `Evidence` gives the model through `VisiblePaths`.
- Return `Ok(None)` from `git::inspect` (`crates/verona-checkpoint/src/git.rs`)
  only when discovery finds no repository. Return any other failure as the
  `InspectError` variant for its step, with the Git error as its source.
- Stored `Snapshot` JSON and `verona-session.json` markers still decode and
  keep their bytes.

## Types

- `WorkspaceRef` (`crates/verona-model/src/workspace.rs`) carries a
  capture. Its `reference` is the text of a `GitOid`.
- Hold a Git object id in a public or stored type as a `GitOid`
  (`crates/verona-checkpoint/src/oid.rs`), and a file's Git mode as a
  `FileMode` (`crates/verona-checkpoint/src/snapshot/tree.rs`). Private code
  that only calls `gix` may keep its `ObjectId`.

## Tests

- `crates/verona-checkpoint/tests/` needs `git` on `PATH`. The launcher
  test in `crates/verona-checkpoint/src/git.rs` runs only on macOS.
- `bazel test //crates/verona-checkpoint/...`
- `bazel build --config=lint //crates/verona-checkpoint/...`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md),
[README.md](README.md).
