# Agent notes: verona-exec

The [root AGENTS.md](../../AGENTS.md) applies first and wins on any conflict.

## Ownership

- Owns the `Environment` trait and its backend contract (module doc of
  `crates/verona-exec/src/env.rs`), `Roots`, the local and mounted
  backends, the process manager (`process::run`, `CommandSpec`), the login
  environment capture and the `shell` tool.
- Owns spawning child processes; other crates call it. The process tree
  is `verona-process`'s (`verona_process::wrap`), and crates below this
  one call `verona_process::run`. MCP stdio and language servers take
  their commands from `process::long_lived_command`.
- The `FileType` to `FileKind` mapping is this crate's `From` impl.
  Lexical normalization is `verona_types::NormalizedPath`'s, shared with
  `verona-permissions`.
- Takes the user's environment from its caller: the host passes the
  user's shell to `LocalEnvironment::with_user_shell`. Copying named parent
  variables into a cleared child (`crates/verona-exec/src/login.rs`) is
  allowed.

## Rules

- A change to a backend rule changes the contract doc and its tests in the
  same PR. Resolve and check roots before any I/O.
- Use the field of `LocalEnvironment::locate`'s `Located` that an operation
  needs: `real` for the file a link leads to, `resolved` for the link itself.
- A command's whole tree dies on exit, timeout, cancellation or drop
  (`verona_process::wrap`); keep `background_jobs_do_not_outlive_the_command`
  and `dropping_the_run_kills_the_tree` passing.
- In shell and process events, keep commands, descriptions and pipe data
  out of logs. Pass typed durations with `_ns` keys and `io::Error` for
  its kind and optional OS code.
- Remove credential variables and `verona_types::LOG_PRIVATE_ENV_VAR` last,
  after the spec's and the login capture's own changes. Cover mounted
  guests in `crates/verona-exec/src/mounted/command.rs` (`guest_args`).
- `LoginSnapshot` is journaled and holds only names, a digest and a
  `LoginCause`; values stay in the owner-only store keyed in
  `crates/verona-exec/src/login/private.rs`. Do not change that key. Never
  add a `status`: an older Verona could not read it.
- Clients see `LoginError` messages. Keep paths, values and shell output out.

## Types

- Paths are `ResolvedPath` or `PhysicalPath`, the operation and session
  ids are `OperationId` and `SessionId` (`ShellEgress::open`,
  `Environment::session_login`), the `LoginSnapshot` digest is a
  `LoginCaptureDigest` wrapping
  `verona_types::Blake3Digest`, and its names are `EnvVarName`s.

## Tests

- Unit tests sit in `src/`.
- `cargo test -p verona-exec`
- `cargo clippy -p verona-exec --all-targets -- -D warnings`
- The mounted backend runs for real only in
  `cargo test -p verona-tools-fs --test mounted -- --ignored`. CI's
  Linux test job runs `docker` and its Micro-VM job runs `microsandbox`,
  each with its `VERONA_TEST_*` variables.
- A change to `ConfinedShell` also passes
  `bash crates/verona-sandbox/tests/check.sh`.

See also [REVIEW.md](REVIEW.md), [GLOSSARY.md](GLOSSARY.md).
