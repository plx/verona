# Agent notes: verona-script

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the runtime contract (`Runtime`, `Suspension`, `Limits`,
  `Snapshot` in `crates/verona-script/src/lib.rs`), the Monty backend
  (`crates/verona-script/src/monty/`, feature `monty`), typed stubs
  (`ToolStubs`) and the `run_script` and `script_tools` definitions.
- A runtime only describes host calls and holds no tool handles. The
  engine looks up, authorizes, journals and runs each call (`with_scripts`
  and `script_target`, `crates/verona-core/src/scheduler/scripts.rs`).
- The workspace dependency turns default features off: a workspace crate
  that needs Monty names `features = ["monty"]`.

## Rules

- Limits only shrink: `Limits::limited_by` and `Runtime::restore` never
  widen a saved allowance, and Verona counts host calls itself.
- A change to the snapshot layout or MAC inputs
  (`crates/verona-script/src/monty/snapshot.rs`) bumps the `+verona.N`
  suffix in `version`, so older bytes are refused, not misread.
- Keep snapshot key material in `monty::SnapshotKey`. Runtime clones
  share the same allocation. Only the snapshot hasher reads the key.
- Use `ToolRegistry::iter_without_modes` for script stubs. Native modes
  need their own result handling.
- `ToolStubs::from_registry` hashes origin, local name, definition and
  declaration, and epochs freeze the result. A PR that changes any of them
  or the output of `render::declaration` says so.
- `Runtime` methods block; call them on a blocking thread, as `advance`
  (`crates/verona-script/src/tools.rs`) does.
- Every child process has a deadline. Run one with `verona_process::run`,
  as `MontyRuntime::new` runs the worker's `--version`.

## Types

- Pass the qualified `ToolName` to `check_call`. Look up a local name
  with `ToolStubs::get` and a Python function with `checked_name`.
- Keep `ToolStubs::fingerprint` as a `StubFingerprint` until recording its
  bare hex in the epoch. Typed snapshots use the same 32 digest bytes.

## Tests

- `crates/verona-script/tests/runtime.rs` checks the contract offline.
  `crates/verona-script/tests/monty.rs` needs feature `monty`, and its
  ignored tests a worker in `VERONA_TEST_MONTY`, which
  `:monty_with_worker_test` sets. Unit tests sit in `src/`.
- `bazel test //crates/verona-script/...`
- `bazel build --config=lint //crates/verona-script/...`
- After a change to `crates/verona-script/src/monty/` or the engine's
  script path, also run
  `bazel test //crates/verona-core:scripts_with_worker_test`.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md),
[README.md](README.md).
