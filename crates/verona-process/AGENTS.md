# Agent notes: verona-process

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the process tree: `wrap`, `Leader`, `terminate` and
  `main_process_exited` (`crates/verona-process/src/tree.rs`) for Tokio
  children, and the blocking `run` (`crates/verona-process/src/blocking.rs`),
  which `stop_runs` (`crates/verona-process/src/running.rs`) shuts down.
  `verona-exec` builds its commands with `wrap`; credential helpers, the
  Monty version probe and checkpoint Git call `run`.
- Depends on nothing in the workspace, so that `verona-credentials`, which
  `verona-exec` depends on, can use it. Keep it that way.

## Rules

- A child's whole tree dies when it exits, times out or is dropped. Keep
  `run`'s kill after the main process exits and the group kill on drop
  (`KillGroupOnDrop`).
- Stop a group before you kill it: call `kill_group`, or `begin_kill` just
  before a wrapper's `start_kill` (`crates/verona-process/src/tree.rs`).
  macOS signals a group's processes one at a time, so a shell could see its
  child die first, and exit with 137 or run its next command (#863). There,
  if launchd is in the same session, `begin_kill` also kills the leader
  first, or it can end by `SIGHUP` (#1446).
- Call `finish_kill` or `kill_tree` after that, before the main process is
  reaped. On macOS they kill the processes that start during the kill
  (#1430). Wait for a tree's main process with `main_process_exited`, which
  does not reap it. Signal no group whose main process has been reaped.
- Record a command in `Runs` until its tree is killed, and drop the record
  before its main process is reaped. A reaped group's ID can be reused.
- Call `stop_runs` before the harness exits without waiting for its
  blocking threads, as `runtime::serve` in `verona-cli` does. It lasts for
  the rest of the process, so test it in a test binary of its own.
- Add no `pre_exec` hook where a child should keep `posix_spawn`: on macOS
  a forked child can abort before `exec` (#676). `Leader::Group` and `run`
  set the group with `CommandExt::process_group`; only `Leader::Session`
  uses a hook.
- A caller builds the `std::process::Command` it passes to `run` under
  `#[expect(clippy::disallowed_methods)]`, with a reason that names `run`.
- Output can be a key. Hold it in `OutputBuffer` until it is returned.
  `RunError`'s `Debug` shows only sizes; never log an `Output` or derive
  `Debug` over one.
- `run` bounds a real process on a blocking thread, so its deadlines read
  `std::time::Instant` under `#[expect(clippy::disallowed_methods)]`
  (#762).

## Tests

- `crates/verona-process/tests/` and the unit tests in
  `crates/verona-process/src/`, most on Unix only.
- `bazel test //crates/verona-process/...`
- `bazel build --config=lint //crates/verona-process/...`
- A change also passes `bazel test` on `//crates/verona-exec/...`,
  `//crates/verona-credentials/...` and `//crates/verona-checkpoint/...`,
  which cover the callers.

See also [REVIEW.md](REVIEW.md).
