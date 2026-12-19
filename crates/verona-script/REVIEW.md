# Review notes: verona-script

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-script`.

- A runtime only describes host calls. `run_script` and `script_tools` hold no
  tool handles, and the engine looks up, authorizes, journals and runs each
  call in a `Batch`. A static check against the stubs never replaces the host's
  check, and scripts cannot reach the tools that `script_target`
  (`crates/verona-core/src/scheduler/scripts.rs`) leaves out.
  ([README](README.md))
- Limits only shrink. `Limits::limited_by` and `Runtime::restore` with a
  ceiling never widen a saved allowance, time suspended in the host is not
  counted, and Verona counts host calls itself, because Monty's
  `max_suspensions` also counts name lookups and waits (`open`,
  `src/monty/worker.rs`).
- A Monty snapshot is the dump, a JSON `State` sidecar, a length footer and a
  keyed BLAKE3 MAC over the runtime, the version, the payload and, for typed
  snapshots, the stub binding (`src/monty/snapshot.rs`). A change to any of
  these bumps the `+verona.N` suffix in `version`, so `open` refuses older
  bytes instead of misreading them. The MAC neither hides the bytes nor stops a
  replay; the host decides whether a call already has a recorded result before
  it dispatches or resumes.
- `MontyRuntime.key` is the snapshot MAC key. Only the hand-written `Debug`
  keeps it out of output, and `MontyRuntime` derives `Clone`, so it is never
  logged, serialized or copied into another type that derives `Debug` (#755
  gives it its own type). ([GLOSSARY.md](../../GLOSSARY.md#secrets))
- `ToolStubs::from_registry` hashes each origin, local name, definition and
  declaration in registry order. The epoch freezes `StubFingerprint` as
  bare hex in the script tool's source (`with_scripts`,
  `crates/verona-core/src/scheduler/scripts.rs`), and typed snapshots are bound
  to it, so a PR that changes the hashed values, their serde form or the output
  of `render::declaration` says so. A tool has three names here: qualified,
  local and the Python function; today all are strings (#767).
  ([GLOSSARY.md](GLOSSARY.md))
- `MontyRuntime::new` accepts only an absolute worker path that reports exactly
  `monty-runtime {MONTY_VERSION}`. Steps run in `spawn_blocking` (`advance`,
  `src/tools.rs`), and `isolated` (`src/monty/worker.rs`) gives each step its
  own thread and runtime, so a step never blocks a Tokio worker. The
  `--version` probe runs through `verona_process::run` and is killed, with its
  process group, after `VERSION_PROBE_TIMEOUT`.
- A change to `src/monty/` or to the engine's script path passes
  `python3 crates/verona-script/tests/worker/check.py`. It installs the pinned
  worker from `tests/worker/requirements.txt` and runs the ignored tests here
  and `scheduler::tests::scripts` in `verona-core`. CI's test job runs it;
  `just ci` does not.
