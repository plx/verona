# Agent notes: verona-checkpoint

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns file checkpoints in the private `file-checkpoints.git`
  (`GitCheckpoints`), session worktrees, the model's `Workspace` evidence
  (`Evidence`) and `git::inspect`.
- Does not own the agent ignore file (`DEFAULT_AGENT_IGNORE_FILE`,
  `crates/verona-tools-fs/src/ignore.rs`). Today `GitCheckpoints::select`
  spells `.veronaignore` itself and reads only the root file (#745).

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
- Keep the cause of a capture failure. Today `Evidence::capture` calls
  `.ok()`, and one large untracked file with a non-UTF-8 name fails every
  capture (#737).
- `git::inspect` tells "no repository" apart from a repository it cannot
  read. Today both are errors, and the CLI tells the model it is not in a
  git repository (#740).
- Public functions return a `thiserror` type. Today they return
  `anyhow::Result` (#790).
- Stored `Snapshot` JSON and `verona-session.json` markers still decode.

## Types

- `WorkspaceRef` (`crates/verona-model/src/workspace.rs`) carries a
  capture. Git object ids are `String` until #783 adds `GitOid`.

## Tests

- `crates/verona-checkpoint/tests/` needs `git` on `PATH`. The launcher
  test in `crates/verona-checkpoint/src/git.rs` runs only on macOS.
- `cargo test -p verona-checkpoint`
- `cargo clippy -p verona-checkpoint --all-targets -- -D warnings`

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md),
[README.md](README.md).
