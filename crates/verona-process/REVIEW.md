# Review notes: verona-process

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-process`.

- The crate depends on nothing in the workspace
  (`crates/verona-process/Cargo.toml`): `verona-credentials` runs its helpers
  through it, and `verona-exec` depends on `verona-credentials`.
- A child from `wrap` kills its whole tree when dropped, including after it
  has exited on its own, unless the tree was already killed through the child
  (`terminate` or `start_kill`). `run` kills what is left of the group once
  the main process exits or the timeout passes, then reads output for at most
  `DRAIN_GRACE`. A change keeps `tests/run.rs` and `tests/tree.rs` passing and
  adds a test that fails without it.
- Code that sends `SIGKILL` to a group sends `SIGSTOP` first, through
  `kill_group` or `begin_kill` (`crates/verona-process/src/tree.rs`). On macOS
  that also kills the leader before the rest, but only in launchd's session: in
  any other, the leader's early exit lets a process that ignores `SIGHUP` run
  on. Linux signals a group as one, so its tests also pass without either step
  (#863, #1446).
- `stop_runs` kills every tree that `run` has running or is starting, and
  `run` starts nothing after it. A tree is forgotten after `run` has killed
  it and before its main process is reaped, so a reused group ID is never
  signalled (`crates/verona-process/src/running.rs`).
- A host that can exit while a thread is in `run` calls `stop_runs` first.
- `Leader::Group` and `run` set the process group with
  `CommandExt::process_group`, so the standard library keeps `posix_spawn`.
  A new `pre_exec` hook, or a setting that makes the standard library `fork`,
  needs a reason: on macOS a forked child can abort before `exec` (#676).
- Neither `RunError` nor anything that holds an `Output` shows its bytes in
  `Debug` or `Display`: a credential helper's output is a key, and the caller
  zeroizes it.
- Code in another crate that spawns a child process other than through this
  crate or `verona-exec` is a review flag.
