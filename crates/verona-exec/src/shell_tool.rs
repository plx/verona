//! Owned by #84: Shell tool.
//!
//! [`ShellTool`] lets the model run a command line in the workspace, with a
//! bounded time and a bounded amount of output.
//!
//! The tool takes the call's environment from the [`ToolContext`] as a
//! [`SharedEnvironment`] and runs the line through
//! [`Environment::run`], with the environment's own
//! [shell](Environment::shell). On the local machine that is the user's
//! shell, run by the [process manager](crate::process), so a timeout stops
//! the command and everything it started.
//!
//! Every call is independent: a new shell starts each time, so `cd`,
//! variables and other shell state never carry over. The working directory
//! is the workspace root unless the call names another directory inside the
//! workspace.
//!
//! # What the model sees
//!
//! Stdout and stderr are captured together into one buffer with a byte cap.
//! Output over the cap keeps its start and end, and a notice marks what was
//! cut from the middle. The text result leads with how the command ended,
//! then how long it took, then the output:
//!
//! ```text
//! Exit code: 1
//! Duration: 0.4s
//! Output:
//! error: could not find `Cargo.toml`
//! ```
//!
//! A command that exits with a code other than zero, ends by a signal, times
//! out, or is cancelled gives a result with the error flag set. The
//! structured value carries the same facts for the client; its shape is the
//! tool's [output schema](Tool::output_schema).

use std::ffi::OsString;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use verona_model::id::OperationId;
use verona_tools::context::{Progress, ToolContext};
use verona_tools::meta::ToolMeta;
use verona_tools::result::{ToolError, ToolResult};
use verona_tools::tool::Tool;
use verona_types::{ByteSize, Millis};

use crate::env::{EnvError, Environment, Roots};
use crate::output::{CaptureMode, CapturedOutput, CapturedStreams, OutputLimit};
use crate::process::{CommandSpec, Outcome, ProcessExit, ProcessOutput};

/// The name the model calls the tool by.
pub const SHELL_TOOL_NAME: &str = "shell";

/// How long a command may run when the call does not say: two minutes.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// The longest timeout a call may ask for: ten minutes.
pub const DEFAULT_MAX_TIMEOUT: Duration = Duration::from_secs(600);

/// The default cap on captured output: 32 KiB of stdout and stderr together,
/// half from the start and half from the end.
pub const DEFAULT_OUTPUT_LIMIT: ByteSize = ByteSize::from_kib(32);

/// How long a command that timed out or was cancelled gets to exit after
/// `SIGTERM` before it is killed, so a program such as git can remove its
/// lock files.
pub const DEFAULT_KILL_GRACE: Duration = Duration::from_secs(2);

/// The environment type the tool expects in its [`ToolContext`].
///
/// The engine wraps one in an
/// [`EnvironmentHandle`](verona_tools::context::EnvironmentHandle).
pub type SharedEnvironment = Arc<dyn Environment>;

/// A host-bound grant for a single shell invocation (#239).
/// Only the host may supply the transport and approved domain.
pub trait ShellEgress: std::fmt::Debug + Send + Sync {
    /// Exact approved host, checked against the final arguments before launch.
    fn domain(&self) -> &str;

    /// Bind the proxy, pass its endpoint to the worker and return its service.
    /// The future owns the entire listener lifetime. Dropping it ends the grant.
    ///
    /// # Errors
    ///
    /// Fail before launching the worker if the proxy cannot be installed.
    fn open(
        &self,
        operation: OperationId,
        worker: &mut crate::process::Shell,
    ) -> std::io::Result<ProxyService>;
}

/// Proxy service polled alongside one shell command. It never runs detached.
pub type ProxyService = std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

/// An approved call that must go through the host's single-use sandbox worker.
/// The command line is appended as one argument, as for an ordinary shell.
#[derive(Debug, Clone)]
pub struct ConfinedShell {
    /// Local execution environment responsible for the working directory and process tree.
    pub environment: SharedEnvironment,
    /// Primary workspace to which the worker's grant is bound.
    pub root: std::path::PathBuf,
    /// The validated launcher with the policy arguments for this operation.
    pub shell: crate::process::Shell,
    /// Host approval for the requested domain, absent for offline commands.
    pub egress: Option<Arc<dyn ShellEgress>>,
}

/// The model's arguments to the shell tool.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShellArgs {
    command: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    timeout_ms: Option<Millis<1>>,
    // Validate the user-facing description without logging it.
    #[serde(default, rename = "description")]
    _description: Option<String>,
    #[serde(default)]
    egress: Option<String>,
}

/// The tool that runs a command line in the workspace.
///
/// Its metadata is the conservative default: a command may change or delete
/// anything, repeating it may not be safe, it may reach the network, and it
/// runs alone.
///
/// ```
/// use std::time::Duration;
///
/// use verona_exec::shell_tool::ShellTool;
/// use verona_tools::tool::Tool;
/// use verona_types::ByteSize;
///
/// let tool = ShellTool::new()
///     .with_timeouts(Duration::from_secs(30), Duration::from_secs(300))
///     .with_output_limit(ByteSize::from_kib(16));
/// assert_eq!(tool.name(), "shell");
/// assert_eq!(tool.input_schema()["properties"]["timeout_ms"]["maximum"], 300_000);
/// assert!(tool.meta().open_world && !tool.meta().read_only);
/// ```
#[derive(Debug, Clone)]
pub struct ShellTool {
    default_timeout: Duration,
    max_timeout: Duration,
    output_limit: ByteSize,
    env: Vec<(OsString, OsString)>,
    description: String,
    egress: bool,
}

impl ShellTool {
    /// A shell tool with the default timeouts and output cap.
    #[must_use]
    pub fn new() -> Self {
        Self {
            default_timeout: DEFAULT_TIMEOUT,
            max_timeout: DEFAULT_MAX_TIMEOUT,
            output_limit: DEFAULT_OUTPUT_LIMIT,
            env: Vec::new(),
            description: String::new(),
            egress: false,
        }
        .described()
    }

    /// Advertise the optional single-domain proxy argument on hosts with a policy.
    /// A live grant from the scheduler is still required for each request.
    #[must_use]
    pub fn with_egress(mut self, enabled: bool) -> Self {
        self.egress = enabled;
        self
    }

    /// Sets the timeout used when a call gives none, and the longest one a
    /// call may ask for.
    ///
    /// The maximum is at least one millisecond, and a default above the
    /// maximum is lowered to it.
    #[must_use]
    pub fn with_timeouts(mut self, default: Duration, max: Duration) -> Self {
        self.max_timeout = max.max(Duration::from_millis(1));
        self.default_timeout = default.min(self.max_timeout);
        self.described()
    }

    /// Sets the cap on captured output, in bytes of stdout and stderr
    /// together.
    #[must_use]
    pub fn with_output_limit(mut self, max_bytes: ByteSize) -> Self {
        self.output_limit = max_bytes;
        self.described()
    }

    /// Sets an environment variable for every command, such as `PAGER=cat`.
    #[must_use]
    pub fn with_env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// The timeout used when a call gives none.
    #[must_use]
    pub fn default_timeout(&self) -> Duration {
        self.default_timeout
    }

    /// The longest timeout a call may ask for.
    #[must_use]
    pub fn max_timeout(&self) -> Duration {
        self.max_timeout
    }

    /// The cap on captured output, in bytes.
    #[must_use]
    pub fn output_limit(&self) -> ByteSize {
        self.output_limit
    }

    /// Rebuilds the description from the current settings.
    fn described(mut self) -> Self {
        self.description = format!(
            "Runs a command line through the user's shell (a POSIX shell such as bash or zsh) \
             in the workspace, and returns how it ended, how long it took, and its output, with \
             stdout and stderr combined.\n\
             \n\
             - Each call starts a new shell, so `cd`, `export` and other shell state do not carry \
             over to the next call. Set `cwd` to run in another directory inside the workspace, \
             or join commands with `&&`.\n\
             - The command gets no input: a program that waits for an answer sees end of file. \
             Use non-interactive flags such as `--yes`, `--no-edit` or `--no-pager`.\n\
             - A command is stopped after {default} unless `timeout_ms` allows longer, up to \
             {max}. When it ends, for any reason, processes it started in the background are \
             stopped too.\n\
             - Output over {limit} bytes keeps its start and end and drops the middle. Narrow \
             long output with `grep`, `head` or `tail`.\n\
             - Give a short `description` of what the command does, for the user.",
            default = human_duration(self.default_timeout),
            max = human_duration(self.max_timeout),
            // Frozen descriptions spell this count in decimal bytes.
            limit = self.output_limit.get(),
        );
        self
    }

    fn parse_args(&self, args: Value) -> Result<ShellArgs, ToolError> {
        if let Some(domain) = args.get("egress")
            && (!self.egress || !domain.is_string())
        {
            return Err(ToolError::invalid_arguments(
                "Expected an enabled proxy and one domain.",
            ));
        }
        let args: ShellArgs = serde_json::from_value(args)
            .map_err(|error| ToolError::invalid_arguments(error.to_string()))?;
        if args.command.trim().is_empty() {
            return Err(ToolError::invalid_arguments("`command` must not be empty"));
        }
        // The type refuses 0. The maximum is this tool's own setting.
        if let Some(timeout_ms) = args.timeout_ms {
            let max_ms = millis(self.max_timeout);
            if timeout_ms.get() > max_ms {
                return Err(ToolError::invalid_arguments(format!(
                    "`timeout_ms` must be between 1 and {max_ms}"
                )));
            }
        }
        Ok(args)
    }
}

impl Default for ShellTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        SHELL_TOOL_NAME
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "The command line to run.",
                },
                "cwd": {
                    "type": "string",
                    "description": "The directory to run in, inside the workspace. A relative \
                                    path is taken from the workspace root, which is the default.",
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": millis(self.max_timeout),
                    "description": format!(
                        "How long the command may run, in milliseconds. The default is {}.",
                        millis(self.default_timeout)
                    ),
                },
                "description": {
                    "type": "string",
                    "description": "What the command does, in five to ten words, shown to the \
                                    user.",
                },
            },
            "required": ["command"],
            "additionalProperties": false,
        });
        if self.egress {
            schema["properties"]["egress"] = json!({
                "type": "string", "minLength": 1, "maxLength": 253,
                "description": "Request access to one lowercase domain for this command. \
                    Use curl --unix-socket \"$VERONA_PROXY\" http://domain/path for GET or HEAD. \
                    The host proxy uses HTTPS. No direct network access.",
            });
        }
        schema
    }

    fn output_schema(&self) -> Option<Value> {
        let count = json!({"type": "integer", "minimum": 0});
        Some(json!({
            "type": "object",
            "properties": {
                "outcome": {
                    "type": "string",
                    "enum": ["completed", "timed_out", "cancelled"],
                    "description": "Whether the command exited on its own, ran past its \
                                    timeout, or was cancelled.",
                },
                "exit_code": {
                    "type": ["integer", "null"],
                    "description": "The exit code, when the shell exited with one.",
                },
                "signal": {
                    "type": ["integer", "null"],
                    "description": "The signal that ended the shell, if one did.",
                },
                "duration_ms": count,
                "output": {
                    "type": "string",
                    "description": "Stdout and stderr together, as text, with a notice where \
                                    the middle was cut.",
                },
                "output_bytes": count,
                "omitted_bytes": count,
            },
            "required": [
                "outcome",
                "exit_code",
                "signal",
                "duration_ms",
                "output",
                "output_bytes",
                "omitted_bytes",
            ],
            "additionalProperties": false,
        }))
    }

    fn meta(&self) -> ToolMeta {
        ToolMeta::conservative().with_open_world(true)
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let args = self.parse_args(args)?;
        ctx.check_cancelled()?;

        let mut proxy = None;
        let (env, mut spec) =
            if let Some(access) = ctx
                .environment()
                .and_then(|e| e.downcast_ref::<ConfinedShell>())
            {
                let env = &access.environment;
                if env.kind() != crate::env::EnvironmentKind::Local
                    || env.roots().primary() != access.root
                {
                    return Err(ToolError::failed(
                        "Shell sandbox requires its original local workspace.",
                    ));
                }
                // No login snapshot, loader variables or caller overrides may
                // reach the worker before the kernel policy has been installed.
                let mut worker = access.shell.clone();
                match (&access.egress, &args.egress) {
                    (None, None) => {}
                    (Some(grant), Some(domain)) if self.egress && grant.domain() == domain => {
                        proxy = Some(grant.open(ctx.operation_id(), &mut worker).map_err(
                            |error| ToolError::failed(format!("Shell proxy unavailable: {error}")),
                        )?);
                    }
                    _ => return Err(ToolError::failed("Shell proxy approval does not match.")),
                }
                (
                    env,
                    CommandSpec::shell_with(worker, args.command).env_clear(),
                )
            } else {
                if args.egress.is_some() {
                    return Err(ToolError::failed("Shell proxy requires a sandbox."));
                }
                let env = ctx.environment_as::<SharedEnvironment>()?;
                let mut spec = CommandSpec::shell_with(env.shell(), args.command);
                for (key, value) in &self.env {
                    spec = spec.env(key, value);
                }
                (env, spec)
            };

        let timeout = args.timeout_ms.map_or(self.default_timeout, Duration::from);
        spec = spec
            .timeout(timeout)
            .kill_grace(DEFAULT_KILL_GRACE)
            .capture(CaptureMode::Combined)
            .limit(OutputLimit::new(
                self.output_limit.to_usize().unwrap_or(usize::MAX),
            ));
        if let Some(cwd) = args.cwd.filter(|cwd| !cwd.is_empty()) {
            spec = spec.cwd(cwd);
        }
        verona_log::debug!("running a shell command";
            operation = ctx.operation_id(), timeout_ns = timeout
        );
        ctx.report_progress(
            Progress::new(0.0)
                .with_total(1.0)
                .with_message("Starting command"),
        );
        let running = env.run(spec, Box::pin(ctx.cancellation().cancelled()));
        let output = if let Some(service) = proxy {
            tokio::select! {
                result = running => result,
                () = service => return Err(ToolError::failed("Shell proxy stopped.")),
            }
        } else {
            running.await
        }
        .map_err(|error| lower_env_error(error, env.roots()))?;
        ctx.report_progress(
            Progress::new(1.0)
                .with_total(1.0)
                .with_message("Command finished"),
        );
        Ok(render(&output, timeout))
    }
}

/// Turns an environment failure into the error the model sees. Path errors
/// can only be about the working directory, so they are the model's to fix.
fn lower_env_error(error: EnvError, roots: &Roots) -> ToolError {
    match error {
        EnvError::OutsideRoots { path } => ToolError::invalid_arguments(format!(
            "the working directory `{}` is outside the workspace. Use a directory inside {}.",
            roots.display(&path),
            describe_roots(roots)
        )),
        EnvError::EscapesRoots { path, target } => ToolError::invalid_arguments(format!(
            "the working directory `{}` leads to `{}`, outside the workspace. Use a directory \
             inside {}.",
            roots.display(&path),
            roots.display(&target),
            describe_roots(roots)
        )),
        EnvError::InvalidPath { path, reason } => ToolError::invalid_arguments(format!(
            "the working directory `{}` is not a valid path: {reason}",
            roots.display(&path)
        )),
        EnvError::NotFound { path } => ToolError::invalid_arguments(format!(
            "the working directory `{}` does not exist",
            roots.display(&path)
        )),
        EnvError::NotADirectory { path } => ToolError::invalid_arguments(format!(
            "the working directory `{}` is not a directory",
            roots.display(&path)
        )),
        other => ToolError::failed(format!(
            "The command could not run: {}",
            other.describe(roots)
        )),
    }
}

/// The roots, for a message: "`/a`" or "`/a`, `/b`".
fn describe_roots(roots: &Roots) -> String {
    roots
        .iter()
        .map(|root| format!("`{}`", root.display()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What the command wrote, as the result reports it.
#[derive(Debug, PartialEq, Eq)]
struct Captured {
    /// Stdout and stderr together as text, with a notice where the middle
    /// was cut.
    text: String,
    /// Every byte the command wrote.
    total: u64,
    /// Bytes cut from the middle.
    omitted: u64,
}

/// Shapes a finished command into the result the model sees.
#[expect(
    clippy::let_underscore_must_use,
    reason = "fmt::Write for String cannot fail"
)]
fn render(output: &ProcessOutput, timeout: Duration) -> ToolResult {
    let captured = combined(&output.output);

    let mut message = match output.outcome {
        Outcome::Completed => describe_exit(output.exit),
        Outcome::TimedOut => format!(
            "Timed out after {}. The command and the processes it started were stopped.",
            precise_duration(timeout)
        ),
        Outcome::Cancelled => "Cancelled before it finished. The command and the processes it \
                               started were stopped."
            .to_owned(),
    };
    let _ = write!(message, "\nDuration: {}", precise_duration(output.duration));
    let shown = captured.text.trim_end_matches(['\n', '\r']);
    if captured.omitted > 0 {
        let _ = write!(
            message,
            "\nOutput ({} of {} bytes omitted from the middle):\n{shown}",
            captured.omitted, captured.total
        );
    } else if shown.is_empty() {
        message.push_str("\nOutput: (none)");
    } else {
        let _ = write!(message, "\nOutput:\n{shown}");
    }

    let (exit_code, signal) = match output.exit {
        ProcessExit::Code(code) => (Some(code), None),
        ProcessExit::Signal { number, .. } => (None, Some(number)),
        ProcessExit::Unknown => (None, None),
    };
    let structured = json!({
        "outcome": match output.outcome {
            Outcome::Completed => "completed",
            Outcome::TimedOut => "timed_out",
            Outcome::Cancelled => "cancelled",
        },
        "exit_code": exit_code,
        "signal": signal,
        "duration_ms": millis(output.duration),
        "output": captured.text,
        "output_bytes": captured.total,
        "omitted_bytes": captured.omitted,
    });

    ToolResult::text(message)
        .with_structured(structured)
        .with_error(!output.success())
}

/// The captured output as one text. The tool asks for combined capture, but
/// a backend may still report the streams apart; then stdout comes first.
fn combined(streams: &CapturedStreams) -> Captured {
    let parts: &[&CapturedOutput] = match streams {
        CapturedStreams::Combined(both) => &[both],
        CapturedStreams::Separate { stdout, stderr } => &[stdout, stderr],
    };
    Captured {
        text: parts.iter().map(|part| part.to_lossy_string()).collect(),
        total: parts.iter().map(|part| part.total_bytes()).sum(),
        omitted: parts.iter().map(|part| part.omitted_bytes()).sum(),
    }
}

/// The first line of the result for a command that ended on its own.
#[expect(
    clippy::let_underscore_must_use,
    reason = "fmt::Write for String cannot fail"
)]
fn describe_exit(exit: ProcessExit) -> String {
    match exit {
        ProcessExit::Code(code) => format!("Exit code: {code}"),
        ProcessExit::Signal {
            number,
            core_dumped,
        } => {
            let mut line = format!("Ended by signal {number}");
            if let Some(name) = signal_name(number) {
                let _ = write!(line, " ({name})");
            }
            if core_dumped {
                line.push_str(", core dumped");
            }
            line
        }
        ProcessExit::Unknown => "Exit status unknown".to_owned(),
    }
}

/// Names for the signals that have the same number on Linux and macOS.
fn signal_name(number: i32) -> Option<&'static str> {
    Some(match number {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        6 => "SIGABRT",
        8 => "SIGFPE",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        _ => return None,
    })
}

/// Whole milliseconds, saturating.
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// A duration for a result: `420 ms`, `1.5s`, or `2m 5s`.
fn precise_duration(duration: Duration) -> String {
    if duration < Duration::from_secs(1) {
        format!("{} ms", duration.as_millis())
    } else if duration < Duration::from_secs(60) {
        format!("{:.1}s", duration.as_secs_f64())
    } else {
        let secs = duration.as_secs();
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

/// A duration for the description: `2 minutes`, `90 seconds`, `500 ms`.
fn human_duration(duration: Duration) -> String {
    let plural = |n: u64, unit: &str| {
        if n == 1 {
            format!("1 {unit}")
        } else {
            format!("{n} {unit}s")
        }
    };
    let ms = millis(duration);
    if ms.is_multiple_of(60_000) {
        plural(ms / 60_000, "minute")
    } else if ms.is_multiple_of(1000) {
        plural(ms / 1000, "second")
    } else {
        format!("{ms} ms")
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::path::PathBuf;

    use tokio_util::sync::CancellationToken;
    use verona_tools::context::{EnvironmentHandle, test_operation_id};
    use verona_tools::registry::{ToolOrigin, ToolRegistry};
    use verona_tools::validate::CompiledSchema;

    use super::*;
    use crate::local::LocalEnvironment;

    /// Creates the directory `name` in `tmp`.
    fn child(tmp: &tempfile::TempDir, name: &str) -> PathBuf {
        let path = tmp.path().join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    /// A workspace directory and a context whose environment is rooted there.
    struct Workspace {
        tmp: tempfile::TempDir,
        root: PathBuf,
        ctx: ToolContext,
    }

    impl Workspace {
        fn new() -> Self {
            Self::with_cancellation(CancellationToken::new())
        }

        fn with_cancellation(token: CancellationToken) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = child(&tmp, "work");
            let env: SharedEnvironment = Arc::new(LocalEnvironment::new(&root).unwrap());
            let root = env.roots().primary().to_path_buf();
            let ctx = ToolContext::new(test_operation_id(1))
                .with_cancellation(token)
                .with_environment(EnvironmentHandle::new(env));
            Self { tmp, root, ctx }
        }

        async fn run(&self, tool: &ShellTool, args: Value) -> ToolResult {
            tool.call(&self.ctx, args).await.expect("the call runs")
        }
    }

    fn structured(result: &ToolResult, key: &str) -> Value {
        result.structured.as_ref().expect("a structured value")[key].clone()
    }

    #[test]
    fn schemas_compile_and_describe_the_limits() {
        let tool = ShellTool::new();
        let input = CompiledSchema::compile(&tool.input_schema()).unwrap();
        input
            .validate(&json!({"command": "ls", "cwd": "src", "timeout_ms": 1000, "description": "List files"}))
            .unwrap();
        assert!(input.validate(&json!({"cwd": "src"})).is_err());
        assert!(
            input
                .validate(&json!({"command": "ls", "timeout_ms": 600_001}))
                .is_err()
        );
        assert!(
            input
                .validate(&json!({"command": "ls", "timeout": 5}))
                .is_err()
        );
        CompiledSchema::compile(&tool.output_schema().unwrap()).unwrap();

        assert_eq!(tool.name(), "shell");
        assert!(
            tool.description().contains("2 minutes"),
            "{}",
            tool.description()
        );
        assert!(
            tool.description().contains("10 minutes"),
            "{}",
            tool.description()
        );
        assert!(
            tool.description().contains("32768 bytes"),
            "{}",
            tool.description()
        );
        let tool = tool.with_timeouts(Duration::from_secs(90), Duration::from_millis(1500));
        assert_eq!(tool.default_timeout(), Duration::from_millis(1500));
        assert!(
            tool.description().contains("1500 ms"),
            "{}",
            tool.description()
        );
    }

    #[test]
    fn metadata_is_open_world_and_not_read_only() {
        let meta = ShellTool::new().meta();
        assert!(meta.open_world);
        assert!(!meta.read_only);
        assert!(meta.is_destructive());
        assert!(!meta.idempotent);
    }

    #[tokio::test]
    async fn bad_arguments_are_refused_before_anything_runs() {
        let ws = Workspace::new();
        let tool = ShellTool::new();
        let cases = [
            (json!({}), "missing field `command`"),
            (json!({"command": "  "}), "`command` must not be empty"),
            (
                json!({"command": "ls", "description": false}),
                "expected a string",
            ),
            (
                json!({"command": "ls", "timeout_ms": 0}),
                "invalid value: integer `0`, expected a whole number of milliseconds, at least 1",
            ),
            (
                json!({"command": "ls", "timeout_ms": 1.5}),
                "expected a whole number of milliseconds, at least 1",
            ),
            (
                json!({"command": "ls", "timeout_ms": 600_001}),
                "between 1 and 600000",
            ),
            (
                json!({"command": "ls", "timeout": 5}),
                "unknown field `timeout`",
            ),
        ];
        for (args, expected) in cases {
            let error = tool.call(&ws.ctx, args.clone()).await.unwrap_err();
            let ToolError::InvalidArguments { message } = &error else {
                panic!("{args}: {error:?}");
            };
            assert!(message.contains(expected), "{args}: {message}");
        }
    }

    #[tokio::test]
    async fn a_call_without_an_environment_fails() {
        let error = ShellTool::new()
            .call(
                &ToolContext::new(test_operation_id(1)),
                json!({"command": "true"}),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::Failed { .. }), "{error:?}");
    }

    #[tokio::test]
    async fn reports_the_exit_code_duration_and_output() {
        let ws = Workspace::new();
        let tool = ShellTool::new();

        let ok = ws.run(&tool, json!({"command": "echo hello"})).await;
        assert!(!ok.is_error);
        let text = ok.joined_text();
        assert!(text.starts_with("Exit code: 0\nDuration: "), "{text}");
        assert!(text.ends_with("\nOutput:\nhello"), "{text}");
        assert_eq!(structured(&ok, "outcome"), "completed");
        assert_eq!(structured(&ok, "exit_code"), 0);
        assert_eq!(structured(&ok, "signal"), Value::Null);
        assert_eq!(structured(&ok, "output"), "hello\n");
        assert_eq!(structured(&ok, "output_bytes"), 6);

        let failed = ws
            .run(&tool, json!({"command": "echo oops >&2; exit 3"}))
            .await;
        assert!(failed.is_error);
        let text = failed.joined_text();
        assert!(text.starts_with("Exit code: 3\n"), "{text}");
        assert!(text.ends_with("\nOutput:\noops"), "{text}");
        assert_eq!(structured(&failed, "exit_code"), 3);

        let silent = ws.run(&tool, json!({"command": "true"})).await;
        assert!(silent.joined_text().ends_with("\nOutput: (none)"));

        let schema = CompiledSchema::compile(&tool.output_schema().unwrap()).unwrap();
        for result in [&ok, &failed, &silent] {
            schema
                .validate(result.structured.as_ref().unwrap())
                .unwrap();
        }
    }

    #[tokio::test]
    async fn stdout_and_stderr_are_combined_in_order() {
        let ws = Workspace::new();
        let result = ws
            .run(
                &ShellTool::new(),
                json!({"command": "echo one; sleep 0.05; echo two >&2; sleep 0.05; echo three"}),
            )
            .await;
        assert!(result.joined_text().ends_with("\nOutput:\none\ntwo\nthree"));
    }

    #[tokio::test]
    async fn a_signal_is_reported_by_name() {
        let ws = Workspace::new();
        let result = ws
            .run(&ShellTool::new(), json!({"command": "kill -TERM $$"}))
            .await;
        assert!(result.is_error);
        assert!(
            result
                .joined_text()
                .starts_with("Ended by signal 15 (SIGTERM)\n")
        );
        assert_eq!(structured(&result, "exit_code"), Value::Null);
        assert_eq!(structured(&result, "signal"), 15);
    }

    #[tokio::test]
    async fn a_timeout_stops_the_command_and_says_so() {
        let ws = Workspace::new();
        let marker = ws.root.join("survived");
        let result = ws
            .run(
                &ShellTool::new(),
                json!({
                    "command": "(sleep 1; touch survived) & echo started; sleep 30",
                    "timeout_ms": 300,
                }),
            )
            .await;
        assert!(result.is_error);
        let text = result.joined_text();
        assert!(
            text.starts_with(
                "Timed out after 300 ms. The command and the processes it started were stopped.\n"
            ),
            "{text}"
        );
        assert!(text.ends_with("\nOutput:\nstarted"), "{text}");
        assert_eq!(structured(&result, "outcome"), "timed_out");
        let elapsed = structured(&result, "duration_ms").as_u64().unwrap();
        assert!(elapsed < 5000, "{elapsed} ms");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(
            !marker.exists(),
            "a background process outlived the timeout"
        );
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test awaits the task that cancels"
    )]
    async fn cancelling_stops_the_command() {
        let token = CancellationToken::new();
        let ws = Workspace::with_cancellation(token.clone());
        let ready = ws.root.join("ready");
        let cancel = tokio::spawn(async move {
            let started = tokio::time::timeout(Duration::from_secs(10), async {
                while !ready.exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            token.cancel();
            started.expect("child should signal after writing its output");
        });
        let result = ws
            .run(
                &ShellTool::new(),
                json!({"command": "echo started; touch ready; sleep 30"}),
            )
            .await;
        cancel.await.unwrap();
        assert!(result.is_error);
        let text = result.joined_text();
        assert!(text.starts_with("Cancelled before it finished."), "{text}");
        assert!(text.ends_with("\nOutput:\nstarted"), "{text}");
        assert_eq!(structured(&result, "outcome"), "cancelled");

        // A call that is already cancelled does not start.
        let error = ShellTool::new()
            .call(&ws.ctx, json!({"command": "touch ran"}))
            .await
            .unwrap_err();
        assert_eq!(error, ToolError::Cancelled);
        assert!(!ws.root.join("ran").exists());
    }

    #[tokio::test]
    async fn output_over_the_cap_keeps_the_head_and_tail() {
        let ws = Workspace::new();
        let tool = ShellTool::new().with_output_limit(ByteSize::new(64));
        let result = ws
            .run(
                &tool,
                json!({"command": "i=0; while [ $i -lt 1000 ]; do echo line$i; i=$((i+1)); done"}),
            )
            .await;
        assert!(!result.is_error);
        let total: u64 = (0..1000).map(|i| format!("line{i}\n").len() as u64).sum();
        let omitted = total - 64;
        let text = result.joined_text();
        assert!(
            text.contains(&format!(
                "\nOutput ({omitted} of {total} bytes omitted from the middle):\nline0\nline1\n"
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!("\n[... {omitted} bytes omitted ...]\n")),
            "{text}"
        );
        assert!(text.ends_with("line998\nline999"), "{text}");
        assert_eq!(structured(&result, "output_bytes"), total);
        assert_eq!(structured(&result, "omitted_bytes"), omitted);
    }

    #[tokio::test]
    async fn runs_in_the_workspace_root_by_default_and_in_cwd_when_given() {
        let ws = Workspace::new();
        let sub = ws.root.join("sub");
        std::fs::create_dir_all(sub.join("deeper")).unwrap();
        let tool = ShellTool::new();

        let pwd = |result: ToolResult| {
            let output = structured(&result, "output").as_str().unwrap().to_owned();
            PathBuf::from(output.trim_end())
        };
        assert_eq!(pwd(ws.run(&tool, json!({"command": "pwd"})).await), ws.root);
        assert_eq!(
            pwd(ws.run(&tool, json!({"command": "pwd", "cwd": "sub"})).await),
            sub
        );
        assert_eq!(
            pwd(ws
                .run(&tool, json!({"command": "pwd", "cwd": sub.join("deeper")}))
                .await),
            sub.join("deeper")
        );
        assert_eq!(
            pwd(ws.run(&tool, json!({"command": "pwd", "cwd": ""})).await),
            ws.root
        );
    }

    #[tokio::test]
    async fn a_working_directory_outside_the_workspace_is_refused() {
        let ws = Workspace::new();
        let tool = ShellTool::new();
        let outside = child(&ws.tmp, "outside");
        for cwd in [
            outside.to_string_lossy().into_owned(),
            "..".to_owned(),
            "/".to_owned(),
        ] {
            let error = tool
                .call(&ws.ctx, json!({"command": "touch ran", "cwd": cwd}))
                .await
                .unwrap_err();
            let ToolError::InvalidArguments { message } = &error else {
                panic!("{cwd}: {error:?}");
            };
            assert!(message.contains("is outside the workspace"), "{message}");
            assert!(
                message.contains(&format!("`{}`", ws.root.display())),
                "{message}"
            );
        }
        assert!(!outside.join("ran").exists());
        assert!(!ws.tmp.path().join("ran").exists());

        // A link inside the workspace that leads out of it is refused too.
        std::os::unix::fs::symlink(&outside, ws.root.join("link")).unwrap();
        let error = tool
            .call(&ws.ctx, json!({"command": "touch ran", "cwd": "link"}))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "Invalid arguments: the working directory `link` leads to `{}`, outside the \
                 workspace. Use a directory inside `{}`.",
                outside.canonicalize().unwrap().display(),
                ws.root.display()
            )
        );
        assert!(!outside.join("ran").exists());

        // Through the registry, the model sees an error result.
        let mut registry = ToolRegistry::new();
        registry
            .register(ToolOrigin::Builtin, Arc::new(ShellTool::new()))
            .unwrap();
        let result = registry
            .call("shell", &ws.ctx, json!({"command": "true", "cwd": "/"}))
            .await;
        assert!(result.is_error);
        assert!(
            result
                .joined_text()
                .starts_with("Invalid arguments: the working directory `/` is outside"),
            "{}",
            result.joined_text()
        );
    }

    #[tokio::test]
    async fn a_missing_or_file_working_directory_is_refused() {
        let ws = Workspace::new();
        let tool = ShellTool::new();
        std::fs::write(ws.root.join("file"), "x").unwrap();
        for (cwd, expected) in [
            ("missing", "`missing` does not exist"),
            ("sub/../file", "`file` is not a directory"),
        ] {
            let error = tool
                .call(&ws.ctx, json!({"command": "true", "cwd": cwd}))
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("Invalid arguments: the working directory {expected}")
            );
        }
    }

    #[tokio::test]
    async fn calls_share_no_shell_state() {
        let ws = Workspace::new();
        std::fs::create_dir(ws.root.join("sub")).unwrap();
        let tool = ShellTool::new();
        let first = ws
            .run(&tool, json!({"command": "cd sub && export VERONA_X=1"}))
            .await;
        assert!(!first.is_error);
        let second = ws
            .run(&tool, json!({"command": "pwd; echo \"${VERONA_X-unset}\""}))
            .await;
        assert_eq!(
            structured(&second, "output"),
            format!("{}\nunset\n", ws.root.display())
        );
    }

    #[tokio::test]
    async fn configured_variables_reach_the_command() {
        let ws = Workspace::new();
        let tool = ShellTool::new().with_env("VERONA_SHELL_TEST", "set");
        let result = ws
            .run(&tool, json!({"command": "echo \"$VERONA_SHELL_TEST\""}))
            .await;
        assert_eq!(structured(&result, "output"), "set\n");
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(precise_duration(Duration::from_millis(420)), "420 ms");
        assert_eq!(precise_duration(Duration::from_millis(1540)), "1.5s");
        assert_eq!(precise_duration(Duration::from_secs(125)), "2m 5s");
        assert_eq!(human_duration(Duration::from_secs(120)), "2 minutes");
        assert_eq!(human_duration(Duration::from_secs(60)), "1 minute");
        assert_eq!(human_duration(Duration::from_secs(90)), "90 seconds");
        assert_eq!(human_duration(Duration::from_millis(250)), "250 ms");
    }

    #[test]
    fn separate_streams_are_joined_when_a_backend_reports_them() {
        let capture = |bytes: &[u8]| {
            let mut buffer = crate::output::OutputBuffer::new(OutputLimit::new(1024));
            buffer.push(bytes);
            buffer.finish()
        };
        let streams = CapturedStreams::Separate {
            stdout: capture(b"out\n"),
            stderr: capture(b"err\n"),
        };
        assert_eq!(
            combined(&streams),
            Captured {
                text: "out\nerr\n".to_owned(),
                total: 8,
                omitted: 0
            }
        );
        let streams = CapturedStreams::Separate {
            stdout: capture(b""),
            stderr: capture(b"err\n"),
        };
        assert_eq!(combined(&streams).text, "err\n");
    }
}
