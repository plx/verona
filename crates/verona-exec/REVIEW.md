# Review notes: verona-exec

Apply the [root checklist](../../REVIEW.md) first. These items are specific
to `verona-exec`.

- Every `Environment` (`LocalEnvironment`, `MountedEnvironment`) meets the
  backend contract in the module doc of `src/env.rs`, and a change to a rule
  changes that doc and its tests. A path is resolved lexically and checked
  against the roots before any I/O. `confined` (`src/local.rs`) then follows it
  with the shared walk and refuses a link on the way that lies or leads outside
  the roots, not only a path that ends there. `EscapesRoots` guards against
  mistakes; the security boundary is the sandbox.
  ([GLOSSARY.md](../../GLOSSARY.md#paths))
- `LocalEnvironment::locate` returns a `Located { resolved, real }`, and each
  caller names the field it uses: `metadata` reads `real`, and `remove_file`
  unlinks through `resolved`'s parent so that it removes a link, not its target.
- Only `Roots::resolve` makes a `ResolvedPath`, and only `confined` makes a
  `PhysicalPath`. No public constructor, trait default or conversion takes an
  arbitrary path, so a function that asks for one of these types cannot be
  given a path that nobody resolved. The operations of `Environment` take any
  `&Path` and resolve it themselves. ([GLOSSARY.md](../../GLOSSARY.md#paths))
- `process::run` starts each command in a new session on Unix or a job object
  on Windows (`verona_process::wrap`), and the whole tree is killed when the
  command exits, times out, is cancelled or its future is dropped
  (`background_jobs_do_not_outlive_the_command`,
  `dropping_the_run_kills_the_tree`). Code in another crate that spawns a child
  process other than through this crate or `verona_process::run` is a review
  flag.
- `StagedHelper` creates a private directory outside the workspace for
  a captured package executable and removes it after use. `run_piped`
  uses literal arguments and a cleared environment. Its stdin writer and
  both readers run concurrently and never detach. Overflow on either
  stream terminates the tree. Check the early-exit and cancellation
  markers in `tests/piped.rs`.
- Credential variables are removed last. `CommandSpec::to_command` scrubs
  `SecretEnvironment::default()` after the spec's own changes,
  `LocalEnvironment::run` removes the configured names after the login
  variables, and the mounted backend drops their values (`guest_args`). A new
  way to build a child's environment keeps that order, so neither a caller nor
  a login capture can put a credential back. ([GLOSSARY.md](GLOSSARY.md))
- A `ConfinedShell` call runs the line through the sandbox worker with a
  cleared environment: no login variables or `ShellTool::with_env` values, and
  `egress` only when the tool advertises it and the host's grant names the same
  domain. `Environment::shell` also drives permissions: `tool_info`
  (`crates/verona-core/src/scheduler.rs`) treats a command as opaque unless the
  shell is `bash`, `sh` or `dash` with only `-c`.
- The mounted backend takes its runtime executable, image and state from host
  configuration, never from a tool argument or the repository. Guests start
  without network (`--network=none` or `--net none`) and, on Docker, with
  `--cap-drop=ALL` and `no-new-privileges`. A change here passes the Docker
  test that only CI's Linux job runs:
  `cargo test -p verona-tools-fs --test mounted -- --ignored --exact docker`.
  CI's `Micro-VM file and shell tools` job runs the `microsandbox` test in
  the same file.
- `LoginSnapshot` is journaled and holds only variable names, a
  `LoginCaptureDigest` and the cause of a failure. The owner-only store in
  `src/login/private.rs` verifies the digest over the version prefix, session
  id, primary root and capture bytes on every read. Keep the journal and file
  name in bare hex so that old sessions still reopen their captures.
  `Started` is journaled before the probe runs, and a
  resumed session that finds it records `Failed` instead of probing again.
- A failed capture keeps its error as a `LoginError` for the host, in
  `LoginBinding::failure`, and records a `LoginCause` from a closed list. The
  cause and the error's message hold no path, no value of a variable and no
  text from the shell, because a session is exported and a client shows the
  message. A snapshot from before the causes keeps its bytes, and an older
  Verona reads one with a cause
  (`a_snapshot_from_before_the_causes_keeps_its_bytes_and_meaning`,
  `an_earlier_version_reads_a_snapshot_with_any_cause`). A new cause is the
  same on every run, and a new `status` would stop an older Verona from
  opening the session. ([#1360](https://github.com/plx/verona/issues/1360))
- Output stays bytes until `CapturedOutput::to_lossy_string`, and a cut keeps
  the head and the tail and counts the bytes between. The shell tool's
  description and schema are formatted from its configured limits
  (`ShellTool::described`), never from literals.
