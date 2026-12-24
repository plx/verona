//! Command hooks for the overlapping Claude Code lifecycle events (#276).
//!
//! See the [command contract](https://code.claude.com/docs/en/hooks).
//! The host supplies the command. Event data travels only on stdin.

mod input;
mod output;

use std::{fmt, future, path::Path, time::Duration};

use async_trait::async_trait;
use tokio::time::Instant;
use verona_exec::{
    output::{CaptureMode, CapturedStreams, OutputLimit},
    process::{self, CommandSpec, ProcessExit},
};

use crate::{FailurePolicy, Handler, HandlerError, HandlerKind, Outcome, Request, SetupError};

pub use input::CommandEvent;

const OUTPUT_BYTES: usize = 64 * 1024;

/// One explicitly configured command hook. The process manager captures
/// stdout and stderr separately and terminates the process tree on timeout
/// or cancellation. Arguments and environment are omitted from debug output.
#[derive(Clone)]
pub struct CommandHook {
    command: CommandSpec,
    policy: Option<FailurePolicy>,
}

impl fmt::Debug for CommandHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandHook")
            .field("timeout", &self.command.timeout)
            .finish_non_exhaustive()
    }
}

impl CommandHook {
    /// Wrap a direct program or shell command with an explicit timeout.
    /// The provided environment entries are applied to a clean environment.
    /// The hook owns stdin, requests immediate termination on timeout
    /// and captures up to 64 KiB per output stream.
    ///
    /// # Errors
    /// Rejects a missing, zero or unrepresentable timeout, or a working
    /// directory that cannot be represented as an absolute UTF-8 path.
    pub fn new(command: CommandSpec) -> Result<Self, SetupError> {
        let timeout = command
            .timeout
            .ok_or(SetupError::NoTimeout(HandlerKind::Command))?;
        if timeout.is_zero() || Instant::now().checked_add(timeout).is_none() {
            return Err(SetupError::Timeout(HandlerKind::Command));
        }
        let cwd = std::path::absolute(command.cwd.as_deref().unwrap_or_else(|| Path::new(".")))
            .map_err(SetupError::Directory)?;
        if cwd.to_str().is_none() {
            return Err(SetupError::DirectoryNotUtf8);
        }
        Ok(Self {
            policy: None,
            command: command
                .cwd(cwd)
                .env_clear()
                .stdin(Vec::new())
                .kill_grace(Duration::ZERO)
                .capture(CaptureMode::Separate)
                .limit(OutputLimit::new(OUTPUT_BYTES)),
        })
    }

    // A pre-tool command from settings fails on an unsuccessful status. One
    // that a host registers without a policy completes, as it always has,
    // because its failure would withhold the call.
    pub(crate) fn with_failure_policy(mut self, policy: FailurePolicy) -> Self {
        self.policy = Some(policy);
        self
    }
}

#[async_trait]
impl Handler for CommandHook {
    fn failure_policy(&self) -> FailurePolicy {
        self.policy.unwrap_or_default()
    }

    async fn run(&self, request: &Request) -> Result<Outcome, HandlerError> {
        const KIND: HandlerKind = HandlerKind::Command;
        let (event, bytes) = input::encode(request, self.command.cwd.as_deref())?;
        let command = self.command.clone().stdin(bytes);
        let result = process::run(&command, future::pending())
            .await
            .map_err(|error| HandlerError::process(KIND, error))?;
        match result.outcome {
            process::Outcome::TimedOut => return Err(HandlerError::TimedOut(KIND)),
            process::Outcome::Cancelled => return Err(HandlerError::Cancelled(KIND)),
            process::Outcome::Completed => {}
        }
        let ProcessExit::Code(code) = result.exit else {
            return Err(HandlerError::NoExitCode(KIND));
        };
        let CapturedStreams::Separate { stdout, stderr } = result.output else {
            return Err(HandlerError::CombinedOutput);
        };
        if stdout.is_truncated() || stderr.is_truncated() {
            return Err(HandlerError::OutputTooLarge);
        }
        let stdout = String::from_utf8(stdout.to_bytes())
            .map_err(|error| HandlerError::Stdout(error.utf8_error()))?;
        let stdout = stdout.trim();
        let outcome = output::decode(event, code, stdout, &stderr.to_lossy_string())?;
        let replied = output::is_json(stdout);
        let unsuccessful = if event == CommandEvent::PreToolUse {
            self.policy.is_some_and(|policy| {
                (policy == FailurePolicy::Block || !replied)
                    && !matches!(outcome, Outcome::Block { .. })
            })
        } else {
            !replied
        };
        if unsuccessful && !matches!(code, 0 | 2) {
            return Err(HandlerError::ExitCode {
                point: event.point(),
                code,
            });
        }
        outcome.validate(request.event.point())?;
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests;
