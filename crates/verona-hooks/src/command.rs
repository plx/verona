//! Command hooks for the overlapping Claude Code lifecycle events (#276).
//!
//! See the [command contract](https://code.claude.com/docs/en/hooks).
//! The host supplies the command. Event data travels only on stdin.

mod input;
mod output;

use std::{
    fmt, future,
    path::Path,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use verona_exec::{
    output::{CaptureMode, CapturedStreams, OutputLimit},
    process::{self, CommandSpec, ProcessExit},
};

use crate::{Handler, Outcome, Request};

pub use input::CommandEvent;

const OUTPUT_BYTES: usize = 64 * 1024;

/// One explicitly configured command hook. The process manager captures
/// stdout and stderr separately and terminates the process tree on timeout
/// or cancellation. Arguments and environment are omitted from debug output.
#[derive(Clone)]
pub struct CommandHook {
    command: CommandSpec,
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
    pub fn new(command: CommandSpec) -> Result<Self, &'static str> {
        let timeout = command.timeout.ok_or("command hook needs a timeout")?;
        if timeout.is_zero() || Instant::now().checked_add(timeout).is_none() {
            return Err("invalid command hook timeout");
        }
        let cwd = std::path::absolute(command.cwd.as_deref().unwrap_or_else(|| Path::new(".")))
            .map_err(|_| "cannot resolve command hook working directory")?;
        if cwd.to_str().is_none() {
            return Err("command hook working directory is not UTF-8");
        }
        Ok(Self {
            command: command
                .cwd(cwd)
                .env_clear()
                .stdin(Vec::new())
                .kill_grace(Duration::ZERO)
                .capture(CaptureMode::Separate)
                .limit(OutputLimit::new(OUTPUT_BYTES)),
        })
    }
}

#[async_trait]
impl Handler for CommandHook {
    async fn run(&self, request: &Request) -> Result<Outcome, String> {
        let (event, bytes) = input::encode(request, self.command.cwd.as_deref())?;
        let command = self.command.clone().stdin(bytes);
        let result = process::run(&command, future::pending())
            .await
            .map_err(|_| "could not run command hook")?;
        match result.outcome {
            process::Outcome::TimedOut => return Err("command hook timed out".into()),
            process::Outcome::Cancelled => return Err("command hook cancelled".into()),
            process::Outcome::Completed => {}
        }
        let ProcessExit::Code(code) = result.exit else {
            return Err("command hook terminated without an exit code".into());
        };
        let CapturedStreams::Separate { stdout, stderr } = result.output else {
            return Err("command hook output streams were combined".into());
        };
        if stdout.is_truncated() || stderr.is_truncated() {
            return Err("command hook output exceeded the byte limit".into());
        }
        let stdout =
            String::from_utf8(stdout.to_bytes()).map_err(|_| "command hook stdout is not UTF-8")?;
        let outcome = output::decode(event, code, stdout.trim(), &stderr.to_lossy_string())?;
        outcome.validate(request.event.point())?;
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests;
