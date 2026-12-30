# Review notes: verona-process

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-process`.

- The crate depends on nothing in the workspace
  (`crates/verona-process/Cargo.toml`): `verona-credentials` runs its helpers
  through it, and `verona-exec` depends on `verona-credentials`.
- A child from `wrap` kills its whole tree when dropped, unless the tree was
  already killed through the child (`terminate`, `start_kill` or `kill`). Its
  `wait` and `try_wait` kill what is left of the tree before they reap the main
  process, and after that no method of it signals the group. `run` kills what
  is left of the group once the main process exits or the timeout passes, then
  reads output for at most `DRAIN_GRACE`. If the system has already reaped the
  main process, `run` and `stop_runs` signal nothing (#1544). A change keeps
  `tests/run.rs` and `tests/tree.rs` passing and adds a test that fails
  without it.
- Code that sends `SIGKILL` to a group sends `SIGSTOP` first, through
  `kill_group` or `begin_kill` (`crates/verona-process/src/tree.rs`). On macOS
  that also kills the leader before the rest, but only in launchd's session: in
  any other, the leader's early exit lets a process that ignores `SIGHUP` run
  on. Linux signals a group as one, so its tests also pass without either step
  (#863, #1446).
- A kill is over only when `late_kills` (`crates/verona-process/src/tree.rs`)
  has ended, through `finish_kill` or `GroupChild::kill_tree`. On macOS it
  signals again until it finds no process to signal twice in a row, and it is an
  error if that takes too long. It sends no `SIGSTOP` until the main process has
  exited, and nothing once that has been reaped, because the group's ID can then
  be another's. Code that waits for a tree's main process before it kills the
  tree uses `main_process_exited`, which does not reap it (#1430).
- `stop_runs` kills every tree that `run` has running or is starting, and
  `run` starts nothing after it. A tree is forgotten after `run` has killed
  it and before its main process is reaped, so a reused group ID is never
  signalled (`crates/verona-process/src/running.rs`).
- A host that can exit while a thread is in `run` calls `stop_runs` first.
- The crate does not change what its host does with `SIGCHLD` to make a wait
  succeed. The crate documentation says when a status is lost on Linux and on
  macOS, and what a host does about it (#1540).
- `Leader::Group` and `run` set the process group with
  `CommandExt::process_group`, so the standard library keeps `posix_spawn`.
  A new `pre_exec` hook, or a setting that makes the standard library `fork`,
  needs a reason: on macOS a forked child can abort before `exec` (#676).
- Neither `RunError` nor anything that holds an `Output` shows its bytes in
  `Debug` or `Display`: a credential helper's output is a key, and the caller
  zeroizes it. `run` wipes what it does not return: captured bytes stay in
  `OutputBuffer` (`crates/verona-process/src/blocking.rs`) until nothing can
  fail any more, and that buffer never grows through `Vec`, which would leave
  the old allocation unwiped.
- Code in another crate that spawns a child process other than through this
  crate or `verona-exec` is a review flag.
