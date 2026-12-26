//! Owned by #65: Process manager: spawn, time out, kill the tree, capture output.
//!
//! [`run`] starts a command described by a [`CommandSpec`], captures its
//! output with a byte cap, and returns a [`ProcessOutput`] once the command
//! and everything it started are gone.
//! [`run_piped`] uses the same tree owner for a bounded protocol. Any
//! overflow interrupts the operation instead of returning truncated data.
//!
//! # Process tree
//!
//! On Unix the command starts in a new session, which also makes it the
//! leader of a new process group. Every descendant that does not leave the
//! group is killed with it. Starting a new session also detaches the command
//! from the harness's terminal, so a program that opens `/dev/tty` to prompt
//! for a password fails at once instead of waiting on, or reading from, the
//! user's terminal. On Windows the command runs in a job object, and every
//! process in the job is terminated when the command ends.
//!
//! The command ends when its main process exits, it times out, or it is
//! cancelled. In each case the rest of the tree is then killed, so a
//! background job (`sleep 100 &`) does not outlive the command. A process
//! that leaves the group (for example with `setsid`) escapes this, and if it
//! keeps the output pipes open, capture stops after a short grace period
//! instead of waiting for it.
//!
//! Dropping the future returned by [`run`] also kills the tree.
//!
//! The process tree itself, for this module and for the synchronous callers
//! below it, comes from `verona-process` (#751).
//!
//! # Long-lived children
//!
//! A server that runs alongside the harness, such as an MCP stdio server or
//! a language server, is not a command to run to completion. Build it with
//! [`long_lived_command`] (#750), which returns a [`CommandWrap`] for the
//! caller to spawn and own. It starts in its own process tree, and dropping
//! the spawned child kills the whole tree, so a helper the server started
//! (for example `node` under `npx`) stops with it.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::ChildStdin;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_util::task::AbortOnDropHandle;
use verona_credentials::environment::SecretEnvironment;
use verona_process::Leader;
// Re-exported so callers of `long_lived_command` can name the command and
// the spawned child without their own `process-wrap` dependency.
#[doc(no_inline)]
pub use verona_process::{ChildWrapper, CommandWrap};

use crate::output::{self, CaptureMode, CapturedStreams, OutputLimit};

mod piped;
pub use piped::{PipeError, PipeLimits, PipeOutput, run_piped};

/// How long capture keeps reading after the process tree has ended. Pipes
/// normally close at once; this bounds the wait when a process that escaped
/// the tree still holds them.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

/// What to run: a program with arguments, or a line for a shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Invocation {
    /// Run `program` directly with `args`, without a shell.
    Program {
        /// The program to run, looked up on `PATH` if it has no separator.
        program: OsString,
        /// Arguments passed to the program.
        args: Vec<OsString>,
    },
    /// Run `line` through `shell`.
    Shell {
        /// The shell that interprets the line.
        shell: Shell,
        /// The command line.
        line: String,
    },
}

impl Invocation {
    /// The program that is started: the program itself, or the shell.
    #[must_use]
    pub fn program(&self) -> &OsStr {
        match self {
            Self::Program { program, .. } => program,
            Self::Shell { shell, .. } => &shell.program,
        }
    }
}

/// A shell that runs a command line, given as the program and the arguments
/// that come before the line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shell {
    /// The shell program.
    pub program: OsString,
    /// Arguments placed before the line, such as `-c` or `-lc`.
    pub args: Vec<OsString>,
}

impl Shell {
    /// A shell from a program and the arguments that come before the line.
    pub fn new(
        program: impl Into<OsString>,
        args: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    /// The platform's standard shell: `/bin/sh -c` on Unix, and on Windows
    /// the program in `COMSPEC` (or `cmd.exe`) with `/C`.
    #[must_use]
    #[cfg_attr(
        windows,
        expect(
            clippy::disallowed_methods,
            reason = "COMSPEC is where Windows documents its system shell, so reading it is the system-shell lookup"
        )
    )]
    pub fn system() -> Self {
        #[cfg(windows)]
        {
            let program = std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into());
            Self::new(program, ["/C"])
        }
        #[cfg(not(windows))]
        {
            Self::new("/bin/sh", ["-c"])
        }
    }
}

impl Default for Shell {
    fn default() -> Self {
        Self::system()
    }
}

/// What the command reads on stdin.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Stdin {
    /// Nothing: stdin is the null device.
    #[default]
    Null,
    /// These bytes, after which stdin is closed.
    Bytes(Vec<u8>),
}

/// Everything needed to run one command.
///
/// Build one with [`CommandSpec::program`] or [`CommandSpec::shell`] and the
/// builder methods, or set the fields directly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    /// The program or shell line to run.
    pub invocation: Invocation,
    /// The working directory. `None` uses the harness's own.
    pub cwd: Option<PathBuf>,
    /// Start from an empty environment instead of the harness's.
    pub env_clear: bool,
    /// Environment changes, applied in order after any clearing: `Some` sets
    /// a variable and `None` removes it.
    pub env: Vec<(OsString, Option<OsString>)>,
    /// What the command reads on stdin.
    pub stdin: Stdin,
    /// How long the command may run before its tree is killed. `None` means
    /// no limit.
    pub timeout: Option<Duration>,
    /// On timeout or cancel, how long to wait after `SIGTERM` before
    /// `SIGKILL`. Zero (the default) sends `SIGKILL` at once. On Windows the
    /// job is always terminated at once.
    pub kill_grace: Duration,
    /// Whether stdout and stderr are captured apart or together.
    pub capture: CaptureMode,
    /// The byte cap for each captured buffer.
    pub limit: OutputLimit,
}

impl CommandSpec {
    /// Run `program` directly with `args`.
    pub fn program(
        program: impl Into<OsString>,
        args: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Self {
        Self::new(Invocation::Program {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
        })
    }

    /// Run `line` through the platform's standard shell ([`Shell::system`]).
    pub fn shell(line: impl Into<String>) -> Self {
        Self::shell_with(Shell::system(), line)
    }

    /// Run `line` through `shell`.
    pub fn shell_with(shell: Shell, line: impl Into<String>) -> Self {
        Self::new(Invocation::Shell {
            shell,
            line: line.into(),
        })
    }

    /// A spec with default settings for `invocation`.
    #[must_use]
    pub fn new(invocation: Invocation) -> Self {
        Self {
            invocation,
            cwd: None,
            env_clear: false,
            env: Vec::new(),
            stdin: Stdin::Null,
            timeout: None,
            kill_grace: Duration::ZERO,
            capture: CaptureMode::Separate,
            limit: OutputLimit::default(),
        }
    }

    /// Set the working directory.
    #[must_use]
    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Set an environment variable.
    #[must_use]
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), Some(value.into())));
        self
    }

    /// Remove an environment variable.
    #[must_use]
    pub fn env_remove(mut self, key: impl Into<OsString>) -> Self {
        self.env.push((key.into(), None));
        self
    }

    /// Start from an empty environment.
    #[must_use]
    pub fn env_clear(mut self) -> Self {
        self.env_clear = true;
        self
    }

    /// Feed `bytes` to stdin, then close it.
    #[must_use]
    pub fn stdin(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.stdin = Stdin::Bytes(bytes.into());
        self
    }

    /// Kill the tree if the command runs longer than `timeout`.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Send `SIGTERM` and wait up to `grace` before `SIGKILL` when the command
    /// times out or is cancelled.
    #[must_use]
    pub fn kill_grace(mut self, grace: Duration) -> Self {
        self.kill_grace = grace;
        self
    }

    /// Choose whether stdout and stderr are captured apart or together.
    #[must_use]
    pub fn capture(mut self, mode: CaptureMode) -> Self {
        self.capture = mode;
        self
    }

    /// Set the byte cap for each captured buffer.
    #[must_use]
    pub fn limit(mut self, limit: OutputLimit) -> Self {
        self.limit = limit;
        self
    }

    fn to_command(&self) -> CommandWrap {
        let (program, args): (&OsStr, Vec<&OsStr>) = match &self.invocation {
            Invocation::Program { program, args } => {
                (program, args.iter().map(OsString::as_os_str).collect())
            }
            Invocation::Shell { shell, line } => {
                let mut args: Vec<&OsStr> = shell.args.iter().map(OsString::as_os_str).collect();
                args.push(OsStr::new(line));
                (&shell.program, args)
            }
        };

        let mut command = CommandWrap::with_new(program, |command| {
            command.args(args);
            if let Some(cwd) = &self.cwd {
                command.current_dir(cwd);
            }
            if self.env_clear {
                command.env_clear();
            }
            for (key, value) in &self.env {
                match value {
                    Some(value) => command.env(key, value),
                    None => command.env_remove(key),
                };
            }
            SecretEnvironment::default().scrub(command.as_std_mut());
            command.stdin(match self.stdin {
                Stdin::Null => Stdio::null(),
                Stdin::Bytes(_) => Stdio::piped(),
            });
            command.stdout(Stdio::piped());
            command.stderr(Stdio::piped());
        });
        verona_process::wrap(&mut command, Leader::Session);
        command
    }
}

/// Build the command for a long-lived child, such as an MCP stdio server or a
/// language server, that runs in its own process tree.
///
/// `configure` sets the arguments, working directory, environment and any
/// standard streams. After it runs, the command drops both
/// [`verona_types::LOG_PRIVATE_ENV_VAR`] and every name in `secrets` from its
/// environment. Pass the caller's own [`SecretEnvironment`], which can hold
/// configured aliases as well as the built-in names.
///
/// The caller spawns the returned [`CommandWrap`] and owns the child.
/// Dropping the child, or calling [`ChildWrapper::start_kill`] or
/// [`ChildWrapper::kill`], kills every process in the tree. On Windows the
/// child runs in a job object that is closed on drop.
///
/// On Unix the child leads a new process group ([`Leader::Group`]), where
/// [`run`] starts a new session. `process_wrap`'s `ProcessSession` calls
/// `setsid` in a `pre_exec` hook, and any `pre_exec` hook makes the standard
/// library start the child with `fork` instead of `posix_spawn`. On macOS a
/// child started with `fork` can abort before it runs `exec` (#676). The
/// group is set with `CommandExt::process_group`, which the standard library
/// passes to `posix_spawn` as `POSIX_SPAWN_SETPGROUP`. Other settings can
/// still make it use `fork`, such as a bare program name with a `PATH` that
/// `configure` sets.
///
/// Without a session of its own, the child keeps the harness's controlling
/// terminal, and a signal that the terminal sends to the foreground group,
/// such as `SIGINT` for Ctrl-C, does not reach it. The harness stops it by
/// dropping it instead.
pub fn long_lived_command(
    program: impl AsRef<OsStr>,
    configure: impl FnOnce(&mut tokio::process::Command),
    secrets: &SecretEnvironment,
) -> CommandWrap {
    let mut command = CommandWrap::with_new(program, |command| {
        configure(command);
        secrets.scrub(command.as_std_mut());
    });
    verona_process::wrap(&mut command, Leader::Group);
    command
}

/// Why the command ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, verona_log::Loggable)]
pub enum Outcome {
    /// The main process exited on its own.
    Completed,
    /// The timeout passed and the tree was killed.
    TimedOut,
    /// The cancellation future fired and the tree was killed.
    Cancelled,
}

/// How the main process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProcessExit {
    /// It exited with this code.
    Code(i32),
    /// A signal terminated it (Unix only).
    Signal {
        /// The signal number, such as 9 for `SIGKILL`.
        number: i32,
        /// Whether it dumped core.
        core_dumped: bool,
    },
    /// The platform reported neither a code nor a signal.
    Unknown,
}

impl ProcessExit {
    /// Whether the process exited with code zero.
    #[must_use]
    pub fn success(self) -> bool {
        self == Self::Code(0)
    }
}

impl From<std::process::ExitStatus> for ProcessExit {
    fn from(status: std::process::ExitStatus) -> Self {
        if let Some(code) = status.code() {
            return Self::Code(code);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(number) = status.signal() {
                return Self::Signal {
                    number,
                    core_dumped: status.core_dumped(),
                };
            }
        }
        Self::Unknown
    }
}

/// The result of running a command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessOutput {
    /// Why the command ended.
    pub outcome: Outcome,
    /// How the main process ended. After a timeout or cancel this is usually
    /// the kill signal.
    pub exit: ProcessExit,
    /// What the command wrote.
    pub output: CapturedStreams,
    /// Time from spawn until the tree was gone and capture finished.
    pub duration: Duration,
}

impl ProcessOutput {
    /// Whether the command completed and exited with code zero.
    #[must_use]
    pub fn success(&self) -> bool {
        self.outcome == Outcome::Completed && self.exit.success()
    }
}

/// Errors from [`run`].
#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    /// The command could not be started, for example because the program
    /// does not exist.
    #[error("failed to start {}", .program.to_string_lossy())]
    Spawn {
        /// The program that failed to start.
        program: OsString,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// Waiting for the command to exit failed.
    #[error("failed to wait for the command")]
    Wait(#[source] std::io::Error),
    /// The output capture task stopped abnormally.
    #[error("output capture failed")]
    Capture(#[source] tokio::task::JoinError),
}

/// Run a command until it exits, times out, or `cancel` completes, and return
/// its captured output.
///
/// `cancel` is any future that completes when the command should stop, such
/// as `token.cancelled()` for a `tokio_util` cancellation token, or a timer.
/// Pass [`std::future::pending`] for none. When it completes, or the timeout
/// passes, the whole process tree is killed and the result's
/// [`outcome`](ProcessOutput::outcome) says why. The function returns only
/// after the main process has been reaped and the tree has been sent its
/// kill.
///
/// Must be called within a Tokio runtime.
///
/// # Errors
///
/// [`ProcessError::Spawn`] if the command cannot be started,
/// [`ProcessError::Wait`] if waiting on it fails, and
/// [`ProcessError::Capture`] if the capture task panics.
pub async fn run(
    spec: &CommandSpec,
    cancel: impl Future<Output = ()>,
) -> Result<ProcessOutput, ProcessError> {
    let started = Instant::now();
    // Dropping the child kills its tree, so the tree is killed however `run`
    // ends, including when its future is dropped.
    let mut child = spec
        .to_command()
        .spawn()
        .map_err(|source| ProcessError::Spawn {
            program: spec.invocation.program().to_owned(),
            source,
        })?;

    // A process that left the tree could hold stdin open without reading
    // it, so the feeder is aborted however `run` ends, including when its
    // future is dropped.
    #[expect(
        clippy::disallowed_methods,
        reason = "AbortOnDropHandle owns the feeder"
    )]
    let stdin_task = match (&spec.stdin, child.stdin().take()) {
        (Stdin::Bytes(bytes), Some(pipe)) => Some(AbortOnDropHandle::new(tokio::spawn(
            feed_stdin(pipe, bytes.clone()),
        ))),
        _ => None,
    };
    let (stop_capture, stop) = oneshot::channel();
    #[expect(
        clippy::disallowed_methods,
        reason = "`run` awaits the pump, which also stops when `stop_capture` is dropped with `run`"
    )]
    let mut capture = tokio::spawn(output::pump(
        child.stdout().take(),
        child.stderr().take(),
        spec.capture,
        spec.limit,
        stop,
    ));

    let deadline = spec
        .timeout
        .and_then(|timeout| started.checked_add(timeout));
    // Wait for the main process only, and reap it after the rest of the tree
    // has been killed. On Windows the job's own wait also waits for
    // background processes, which are killed below instead.
    let outcome = tokio::select! {
        exited = verona_process::main_process_exited(child.as_mut()) => {
            exited.map_err(ProcessError::Wait)?;
            Outcome::Completed
        }
        () = until(deadline) => Outcome::TimedOut,
        () = cancel => Outcome::Cancelled,
    };

    // Kill the rest of the tree, after the grace period on a timeout or a
    // cancel. A tree that has already exited is not an error, because its
    // main process has not been reaped.
    let grace = match outcome {
        Outcome::Completed => Duration::ZERO,
        Outcome::TimedOut | Outcome::Cancelled => spec.kill_grace,
    };
    if let Err(error) = verona_process::terminate(child.as_mut(), grace).await {
        verona_log::debug!("killing the process tree failed";
            outcome, grace_ns = grace, error
        );
    }
    let status = child.wait().await.map_err(ProcessError::Wait)?;

    drop(stdin_task);
    let joined = if let Ok(joined) = tokio::time::timeout(DRAIN_GRACE, &mut capture).await {
        joined
    } else {
        verona_log::debug!("output pipes still open after the process tree ended; stopping capture";
            outcome, timeout_ns = DRAIN_GRACE
        );
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the send fails only when the capture has just ended by itself"
        )]
        let _ = stop_capture.send(());
        capture.await
    };
    let output = joined.map_err(ProcessError::Capture)?;

    Ok(ProcessOutput {
        outcome,
        exit: status.into(),
        output,
        duration: started.elapsed(),
    })
}

/// Complete at `deadline`, or never.
async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Write `bytes` to the command's stdin, then close it. A command that exits
/// or closes stdin early is not an error.
async fn feed_stdin(mut pipe: ChildStdin, bytes: Vec<u8>) {
    if let Err(error) = pipe.write_all(&bytes).await {
        verona_log::debug!("stopped writing stdin"; stream = output::StandardStream::Stdin, error);
    }
}

// Two attributes, not cfg(all(test, unix)): clippy recognizes test code only
// by a plain cfg(test).
#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::future::pending;
    use std::path::Path;

    use super::*;
    use crate::output::CapturedOutput;

    fn separate(output: &ProcessOutput) -> (&CapturedOutput, &CapturedOutput) {
        match &output.output {
            CapturedStreams::Separate { stdout, stderr } => (stdout, stderr),
            CapturedStreams::Combined(_) => panic!("expected separate streams"),
        }
    }

    fn stdout_text(output: &ProcessOutput) -> String {
        separate(output).0.to_lossy_string()
    }

    /// Wait long enough for a surviving process to create `marker`, then
    /// check that it did not.
    async fn assert_never_created(marker: &Path, after: Duration) {
        tokio::time::sleep(after).await;
        assert!(
            !marker.exists(),
            "a process outlived the command and wrote {}",
            marker.display()
        );
    }

    #[tokio::test]
    async fn runs_a_program_and_captures_both_streams() {
        let spec = CommandSpec::shell("echo out; echo err >&2; exit 3");
        let output = run(&spec, pending()).await.expect("run");
        assert_eq!(output.outcome, Outcome::Completed);
        assert_eq!(output.exit, ProcessExit::Code(3));
        assert!(!output.success());
        let (stdout, stderr) = separate(&output);
        assert_eq!(stdout.to_bytes(), b"out\n");
        assert_eq!(stderr.to_bytes(), b"err\n");
    }

    #[tokio::test]
    async fn headless_processes_get_nonterminal_standard_streams() {
        let command = "test ! -t 0 && test ! -t 1 && test ! -t 2";
        for spec in [
            CommandSpec::shell(command),
            CommandSpec::shell(command).stdin(b"input".to_vec()),
        ] {
            assert!(run(&spec, pending()).await.expect("run on host").success());
        }
    }

    #[tokio::test]
    async fn runs_a_program_without_a_shell() {
        let spec = CommandSpec::program("printf", ["%s-%s", "a b", "c"]);
        let output = run(&spec, pending()).await.expect("run");
        assert!(output.success());
        assert_eq!(stdout_text(&output), "a b-c");
    }

    #[tokio::test]
    async fn a_missing_program_is_a_spawn_error() {
        let spec = CommandSpec::program("verona-no-such-program", Vec::<OsString>::new());
        let error = run(&spec, pending()).await.expect_err("spawn should fail");
        match error {
            ProcessError::Spawn { program, source } => {
                assert_eq!(program, "verona-no-such-program");
                assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[tokio::test]
    async fn cwd_env_and_stdin_reach_the_command() {
        let dir = tempfile::tempdir().expect("create scratch dir");
        let spec = CommandSpec::shell(r#"pwd; echo "$VERONA_TEST_VAR"; echo "${HOME-unset}"; cat"#)
            .cwd(dir.path())
            .env("VERONA_TEST_VAR", "set")
            .env_remove("HOME")
            .stdin("from stdin");
        let output = run(&spec, pending()).await.expect("run");
        let text = stdout_text(&output);
        let mut lines = text.lines();
        let pwd = PathBuf::from(lines.next().expect("pwd line"));
        assert_eq!(
            pwd.canonicalize().expect("canonical pwd"),
            dir.path().canonicalize().expect("canonical dir")
        );
        assert_eq!(lines.next(), Some("set"));
        assert_eq!(lines.next(), Some("unset"));
        assert_eq!(lines.next(), Some("from stdin"));
    }

    #[test]
    fn ordinary_commands_block_inherited_log_disclosure() {
        let command = CommandSpec::shell("true").to_command();
        assert!(
            command.command().as_std().get_envs().any(|(name, value)| {
                name == verona_types::LOG_PRIVATE_ENV_VAR && value.is_none()
            })
        );
    }

    #[tokio::test]
    async fn explicit_process_environment_overrides_cannot_reintroduce_host_variables() {
        let mut spec = CommandSpec::program("/usr/bin/env", Vec::<OsString>::new()).env_clear();
        for (_, names) in verona_credentials::resolve::DEFAULT_ENV_VARS {
            for name in *names {
                spec = spec.env(name.as_str(), "fixture-only");
            }
        }
        let spec = spec
            .env(verona_types::LOG_PRIVATE_ENV_VAR, "1")
            .env(format!("{}=alias", verona_types::LOG_PRIVATE_ENV_VAR), "1")
            .env("VERONA_FIXTURE_NORMAL", "retained");
        let output = run(&spec, pending()).await.unwrap();
        assert!(output.success());
        assert_eq!(
            stdout_text(&output).trim(),
            "VERONA_FIXTURE_NORMAL=retained"
        );
    }

    #[tokio::test]
    async fn env_clear_starts_empty() {
        let spec = CommandSpec::program("/usr/bin/env", Vec::<OsString>::new())
            .env_clear()
            .env("ONLY", "this");
        let output = run(&spec, pending()).await.expect("run");
        assert_eq!(stdout_text(&output), "ONLY=this\n");
    }

    #[tokio::test]
    async fn reports_a_terminating_signal() {
        let spec = CommandSpec::shell("kill -TERM $$");
        let output = run(&spec, pending()).await.expect("run");
        assert_eq!(output.outcome, Outcome::Completed);
        assert_eq!(
            output.exit,
            ProcessExit::Signal {
                number: 15,
                core_dumped: false
            }
        );
    }

    #[tokio::test]
    async fn a_timeout_kills_a_grandchild() {
        let dir = tempfile::tempdir().expect("create scratch dir");
        let marker = dir.path().join("survived");
        // The subshell is a child of the shell, and its `sleep` and `touch`
        // are grandchildren.
        let spec = CommandSpec::shell(r#"(sleep 1; touch "$MARKER") & echo started; sleep 30"#)
            .env("MARKER", &marker)
            .timeout(Duration::from_millis(300));
        let output = run(&spec, pending()).await.expect("run");
        assert_eq!(output.outcome, Outcome::TimedOut);
        assert_eq!(
            output.exit,
            ProcessExit::Signal {
                number: 9,
                core_dumped: false
            }
        );
        assert!(output.duration < Duration::from_secs(5), "{output:?}");
        assert_eq!(stdout_text(&output), "started\n");
        assert_never_created(&marker, Duration::from_millis(1500)).await;
    }

    #[tokio::test]
    async fn cancel_mid_run_kills_the_tree() {
        let dir = tempfile::tempdir().expect("create scratch dir");
        let marker = dir.path().join("survived");
        let spec = CommandSpec::shell(r#"(sleep 1; touch "$MARKER") & echo started; sleep 30"#)
            .env("MARKER", &marker);
        let output = run(&spec, tokio::time::sleep(Duration::from_millis(300)))
            .await
            .expect("run");
        assert_eq!(output.outcome, Outcome::Cancelled);
        assert!(!output.success());
        assert!(output.duration < Duration::from_secs(5), "{output:?}");
        assert_eq!(stdout_text(&output), "started\n");
        assert_never_created(&marker, Duration::from_millis(1500)).await;
    }

    #[tokio::test]
    #[expect(clippy::disallowed_methods, reason = "the test awaits the command")]
    async fn cancel_with_a_channel() {
        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
        let spec = CommandSpec::program("sleep", ["30"]);
        let task = tokio::spawn(async move {
            run(&spec, async {
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "a dropped sender cancels the command too"
                )]
                let _ = cancel_rx.await;
            })
            .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the send fails only when the command has ended, which the assertion below catches"
        )]
        let _ = cancel_tx.send(());
        let output = task.await.expect("join").expect("run");
        assert_eq!(output.outcome, Outcome::Cancelled);
    }

    #[tokio::test]
    async fn grace_lets_the_command_clean_up() {
        let spec = CommandSpec::shell(
            "trap 'echo cleaned up; exit 0' TERM; echo ready; while :; do sleep 0.05; done",
        )
        .timeout(Duration::from_millis(300))
        .kill_grace(Duration::from_secs(5));
        let output = run(&spec, pending()).await.expect("run");
        assert_eq!(output.outcome, Outcome::TimedOut);
        assert_eq!(output.exit, ProcessExit::Code(0));
        assert_eq!(stdout_text(&output), "ready\ncleaned up\n");
        assert!(output.duration < Duration::from_secs(4), "{output:?}");
    }

    #[tokio::test]
    async fn background_jobs_do_not_outlive_the_command() {
        let dir = tempfile::tempdir().expect("create scratch dir");
        let marker = dir.path().join("survived");
        let spec =
            CommandSpec::shell(r#"(sleep 1; touch "$MARKER") & echo done"#).env("MARKER", &marker);
        let output = run(&spec, pending()).await.expect("run");
        assert!(output.success());
        assert_eq!(stdout_text(&output), "done\n");
        // The background job holds stdout open; the run must not wait for it.
        assert!(output.duration < Duration::from_millis(900), "{output:?}");
        assert_never_created(&marker, Duration::from_millis(1500)).await;
    }

    #[tokio::test]
    async fn processes_that_are_just_starting_do_not_outlive_the_command() {
        let dir = tempfile::tempdir().expect("create scratch dir");
        let marker = dir.path().join("survived");
        // The shell exits while each process of its background job starts the
        // next one, 100 times. On macOS a single kill can miss the newest
        // (#1430).
        let spec = CommandSpec::shell(
            r#"start() {
                if [ $1 -lt 100 ]; then (start $(($1 + 1))); else sleep 1; touch "$MARKER"; fi
            }
            start 0 & echo done"#,
        )
        .env("MARKER", &marker);
        for _ in 0..20 {
            let output = run(&spec, pending()).await.expect("run");
            assert!(output.success());
            assert_eq!(stdout_text(&output), "done\n");
        }
        assert_never_created(&marker, Duration::from_millis(1500)).await;
    }

    #[tokio::test]
    async fn dropping_the_run_kills_the_tree() {
        let dir = tempfile::tempdir().expect("create scratch dir");
        let marker = dir.path().join("survived");
        let spec =
            CommandSpec::shell(r#"(sleep 1; touch "$MARKER") & sleep 30"#).env("MARKER", &marker);
        let dropped = tokio::time::timeout(Duration::from_millis(300), run(&spec, pending())).await;
        assert!(dropped.is_err(), "the run should still be going");
        assert_never_created(&marker, Duration::from_millis(1500)).await;
    }

    /// A long-lived child of `sh -c script` with `MARKER` set to `marker`,
    /// once the script has printed its first line.
    async fn long_lived_shell(script: &str, marker: &Path) -> Box<dyn ChildWrapper> {
        use tokio::io::AsyncBufReadExt;

        let mut child = long_lived_command(
            "/bin/sh",
            |command| {
                command
                    .args(["-c", script])
                    .env("MARKER", marker)
                    .stdout(Stdio::piped());
            },
            &SecretEnvironment::default(),
        )
        .spawn()
        .expect("spawn");
        let stdout = child.stdout().take().expect("stdout");
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("the script should start")
            .expect("read stdout");
        assert_eq!(line.as_deref(), Some("started"));
        child
    }

    #[test]
    fn a_long_lived_command_scrubs_the_callers_secrets_after_configuring() {
        let config = verona_credentials::resolve::CredentialsConfig {
            providers: [(
                "custom".into(),
                verona_credentials::resolve::ProviderCredentials {
                    env: Some(vec![verona_types::EnvVarName::from_static(
                        "VERONA_FIXTURE_ALIAS",
                    )]),
                    ..Default::default()
                },
            )]
            .into(),
        };
        let command = long_lived_command(
            "env",
            |command| {
                command
                    .env("ANTHROPIC_API_KEY", "fixture-only")
                    .env("VERONA_FIXTURE_ALIAS", "fixture-only")
                    .env(verona_types::LOG_PRIVATE_ENV_VAR, "1")
                    .env(format!("{}=alias", verona_types::LOG_PRIVATE_ENV_VAR), "1")
                    .env(verona_types::LOG_ENV_VAR, "debug")
                    .env("VERONA_FIXTURE_NORMAL", "retained");
            },
            &SecretEnvironment::from_config(&config),
        );
        let envs: std::collections::BTreeMap<_, _> =
            command.command().as_std().get_envs().collect();
        assert_eq!(envs[OsStr::new("ANTHROPIC_API_KEY")], None);
        assert_eq!(envs[OsStr::new("VERONA_FIXTURE_ALIAS")], None);
        assert_eq!(envs[OsStr::new(verona_types::LOG_PRIVATE_ENV_VAR)], None);
        let alias = format!("{}=alias", verona_types::LOG_PRIVATE_ENV_VAR);
        assert_eq!(envs[OsStr::new(&alias)], None);
        assert_eq!(
            envs[OsStr::new(verona_types::LOG_ENV_VAR)],
            Some(OsStr::new("debug"))
        );
        assert_eq!(
            envs[OsStr::new("VERONA_FIXTURE_NORMAL")],
            Some(OsStr::new("retained"))
        );
    }

    #[tokio::test]
    async fn a_long_lived_child_leads_a_process_group_in_the_harness_session() {
        use rustix::process::{Pid, getpgid, getsid};

        let mut child = long_lived_command(
            "sleep",
            |command| {
                command.arg("30");
            },
            &SecretEnvironment::default(),
        )
        .spawn()
        .expect("spawn");
        let pid = child
            .id()
            .and_then(|id| Pid::from_raw(i32::try_from(id).ok()?))
            .expect("pid");
        assert_eq!(getpgid(Some(pid)).expect("pgid"), pid);
        assert_eq!(
            getsid(Some(pid)).expect("child session"),
            getsid(None).expect("own session")
        );
        Box::into_pin(child.kill()).await.expect("kill");
    }

    #[tokio::test]
    async fn dropping_a_long_lived_child_kills_its_tree() {
        let dir = tempfile::tempdir().expect("create scratch dir");
        let marker = dir.path().join("survived");
        let child = long_lived_shell(
            r#"(sleep 1; touch "$MARKER") & echo started; sleep 30"#,
            &marker,
        )
        .await;
        drop(child);
        assert_never_created(&marker, Duration::from_millis(1500)).await;
    }

    #[tokio::test]
    async fn dropping_an_exited_long_lived_child_kills_its_background_jobs() {
        let dir = tempfile::tempdir().expect("create scratch dir");
        let marker = dir.path().join("survived");
        let mut child = long_lived_shell(
            r#"(sleep 1; touch "$MARKER") >/dev/null & echo started"#,
            &marker,
        )
        .await;
        let status = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("the shell should exit")
            .expect("wait");
        assert!(status.success());
        drop(child);
        assert_never_created(&marker, Duration::from_millis(1500)).await;
    }

    #[tokio::test]
    async fn output_cap_keeps_head_and_tail() {
        let spec =
            CommandSpec::shell("i=0; while [ $i -lt 1000 ]; do echo line$i; i=$((i+1)); done")
                .limit(OutputLimit::new(40));
        let output = run(&spec, pending()).await.expect("run");
        let (stdout, _) = separate(&output);
        assert!(stdout.is_truncated());
        assert_eq!(stdout.head().len() + stdout.tail().len(), 40);
        assert!(stdout.head().starts_with(b"line0\nline1\n"));
        assert!(stdout.tail().ends_with(b"line998\nline999\n"));
        let expected: usize = (0..1000).map(|i| format!("line{i}\n").len()).sum();
        assert_eq!(stdout.total_bytes(), expected as u64);
        assert_eq!(stdout.omitted_bytes(), expected as u64 - 40);
    }

    #[tokio::test]
    async fn combined_capture_keeps_both_streams() {
        let spec =
            CommandSpec::shell("echo one; echo two >&2; echo three").capture(CaptureMode::Combined);
        let output = run(&spec, pending()).await.expect("run");
        let CapturedStreams::Combined(both) = &output.output else {
            panic!("expected combined output");
        };
        let text = both.to_lossy_string();
        assert_eq!(both.total_bytes(), 14);
        let one = text.find("one").expect("one");
        let three = text.find("three").expect("three");
        assert!(one < three, "{text}");
        assert!(text.contains("two\n"), "{text}");
    }

    #[tokio::test]
    async fn non_utf8_output_does_not_panic() {
        let spec = CommandSpec::shell(r"printf 'ok \377\376 done'; printf '\303' >&2")
            .limit(OutputLimit::with_split(2, 4));
        let output = run(&spec, pending()).await.expect("run");
        let (stdout, stderr) = separate(&output);
        assert_eq!(stdout.head(), b"ok");
        assert_eq!(stdout.tail(), b"done");
        assert!(stdout.to_lossy_string().contains("omitted"));
        assert_eq!(stderr.to_bytes(), b"\xc3");
        assert_eq!(stderr.to_lossy_string(), "\u{fffd}");

        let spec = CommandSpec::shell(r"printf 'ok \377\376 done'");
        let output = run(&spec, pending()).await.expect("run");
        assert_eq!(stdout_text(&output), "ok \u{fffd}\u{fffd} done");
    }
}
