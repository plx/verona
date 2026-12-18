# Agent notes: verona-process

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the process tree: `wrap`, `Leader`, `terminate` and `main_process`
  (`crates/verona-process/src/tree.rs`) for Tokio children, and the
  blocking `run` (`crates/verona-process/src/blocking.rs`). `verona-exec`
  builds its commands with `wrap`; credential helpers, the Monty version
  probe and checkpoint Git call `run`.
- Depends on nothing in the workspace, so that `verona-credentials`, which
  `verona-exec` depends on, can use it. Keep it that way.

## Rules

- A child's whole tree dies when it exits, times out or is dropped. Keep
  `run`'s kill after the main process exits and the group kill on drop
  (`KillGroupOnDrop`).
- Add no `pre_exec` hook where a child should keep `posix_spawn`: on macOS
  a forked child can abort before `exec` (#676). `Leader::Group` and `run`
  set the group with `CommandExt::process_group`; only `Leader::Session`
  uses a hook.
- A caller builds the `std::process::Command` it passes to `run` under
  `#[expect(clippy::disallowed_methods)]`, with a reason that names `run`.
- Output can be a key, as a credential helper's is. `RunError`'s `Debug`
  shows only sizes; never log an `Output` or derive `Debug` over one.
- `run` bounds a real process on a blocking thread, so its deadlines read
  `std::time::Instant` under `#[expect(clippy::disallowed_methods)]`
  (#762).

## Tests

- `crates/verona-process/tests/run.rs` and
  `crates/verona-process/tests/tree.rs`, on Unix only.
- `cargo test -p verona-process`
- `cargo clippy -p verona-process --all-targets -- -D warnings`
- A change also passes `cargo test -p verona-exec`,
  `cargo test -p verona-credentials` and `cargo test -p verona-checkpoint`,
  which cover the callers.

See also [REVIEW.md](REVIEW.md).
