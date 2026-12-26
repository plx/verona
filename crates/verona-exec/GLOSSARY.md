# Glossary: verona-exec

Shared terms, including [workspace](../../GLOSSARY.md#session-project-and-workspace)
roots, [paths](../../GLOSSARY.md#paths) and the meanings of
[environment](../../GLOSSARY.md#other-words-with-more-than-one-meaning), and
the Types table are in the [root glossary](../../GLOSSARY.md).

## Terms

- A **staged helper** uses `StagedHelper` in
  `crates/verona-exec/src/env/package.rs` to own one private copy of the
  frozen executable and an empty working directory.
- For **protocol pipes**, `run_piped` in
  `crates/verona-exec/src/process/piped.rs` returns a `PipeOutput` only
  after successful tree cleanup and complete, separate reads within
  `PipeLimits`. `PipeError::started` distinguishes pre-launch failures.
- **Backend contract**: the rules every `Environment` implementation meets,
  in the module doc of `crates/verona-exec/src/env.rs`. Tools rely on them.
- **Environment id and kind**: `EnvironmentId`, a hand-written newtype over
  any string: `local` for a `LocalEnvironment`, `<kind>-<UUIDv7>` for a
  `MountedEnvironment`. `EnvironmentKind` is `local`, `container` or
  `micro-vm`. A patch's `*** Environment ID:` line must equal the id.
- **Outside and escaping the roots**: `EnvError::OutsideRoots` means the
  path resolves lexically outside every root, before any I/O.
  `EnvError::EscapesRoots` means following symbolic links leaves the roots.
  That check guards against mistakes; the security boundary is the sandbox.
- **Invocation and shell**: an `Invocation`
  (`crates/verona-exec/src/process.rs`) is a program with arguments, or a
  command line for a `Shell`: a program plus the arguments before the line,
  `/bin/sh -c` by default. `LocalEnvironment` runs lines through the
  user's shell, which the host reads from `SHELL` and passes in.
- **Command spec**: `CommandSpec`, one command: invocation, working
  directory, environment changes, stdin, timeout, kill grace, capture mode
  and output limit. A `cwd` of `None` means the harness's own directory to
  `process::run`, but the primary root to `Environment::run`.
- **Process tree**: the command and everything it starts, in a new session on
  Unix or a job object on Windows. A timeout, a cancellation or dropping the
  future kills the tree; with a nonzero kill grace, a timeout or cancellation
  sends `SIGTERM` first. `verona_process::wrap` builds the tree, and the
  synchronous callers below this crate use `verona_process::run`. MCP stdio
  and language servers come from `long_lived_command`, which starts them in a
  process group instead.
- **Outcome and exit**: `Outcome` says why the command ended (`Completed`,
  `TimedOut`, `Cancelled`); `ProcessExit` says how the main process ended
  (a code, a signal, or unknown). `ProcessOutput::success` needs both.
- **Head and tail**: `OutputLimit` (`crates/verona-exec/src/output.rs`) keeps
  the first and last bytes of a stream, and `CapturedOutput` counts the
  bytes omitted between them. Output stays bytes until `to_lossy_string`.
  `CaptureMode` keeps stdout and stderr apart or together.
- **Secret environment**: `SecretEnvironment`
  (`crates/verona-credentials/src/environment.rs`), the provider credential
  variables kept out of child processes. `CommandSpec` removes the default
  names; an environment built `with_secret_environment` also removes the
  configured ones.
- **Login environment**: on Unix, the toolchain variables that a host-approved
  login probe captures once per session (`crates/verona-exec/src/login.rs`,
  the `[login_environment]` section). The journal keeps a `LoginSnapshot`,
  whose `Captured` variant holds a [login capture digest](../../GLOSSARY.md#digests).
  The private file name and the journal use the same bare hex.
  If the capture fails, the snapshot holds a `LoginCause`, the kind of
  failure, and the host gets the `LoginError` with its sources
  (`crates/verona-exec/src/login/failure.rs`).
- **Mounted environment**: `MountedEnvironment`
  (`crates/verona-exec/src/mounted.rs`), on Unix: file operations run on the
  host, and each command runs in a fresh guest with the workspace mounted at
  the same path. Its `Runtime` is Docker or microsandbox, not a script
  runtime; see
  [runtime](../../GLOSSARY.md#other-words-with-more-than-one-meaning).
- **Shared environment and confined shell**: the shell tool reads a
  `SharedEnvironment` (`Arc<dyn Environment>`) from its environment handle,
  or a `ConfinedShell` (`crates/verona-exec/src/shell_tool.rs`) when the
  sandbox is on, which runs the line through the sandbox worker. A
  `ShellEgress` grants one approved domain to one call.
