//! A bounded host check for natural turn endings (#278).

use std::{fmt, future, time::Duration};

use async_trait::async_trait;
use tokio::time::Instant;
use verona_exec::{
    output::{CaptureMode, CapturedStreams, OutputLimit},
    process::{self, CommandSpec, ProcessExit},
};

use crate::{Event, Handler, Outcome, Request, Stop};

/// Verify a candidate final response with a trusted local command. A nonzero
/// exit requests another turn with at most 4 KiB of external diagnostics.
/// The registry and the run's ordinary invocation guard bound repetition.
#[derive(Clone)]
pub struct VerifyUntilGreen {
    command: CommandSpec,
}

impl fmt::Debug for VerifyUntilGreen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifyUntilGreen")
            .field("timeout", &self.command.timeout)
            .finish_non_exhaustive()
    }
}

impl VerifyUntilGreen {
    /// Configure a command with no stdin and only explicitly supplied
    /// environment changes. Register the handler at [`crate::Point::Stop`].
    ///
    /// # Errors
    /// Rejects a missing, zero or unrepresentable process timeout.
    #[expect(
        clippy::disallowed_methods,
        reason = "#762 decides: this only checks that the timeout fits in an Instant"
    )]
    pub fn new(command: CommandSpec) -> Result<Self, &'static str> {
        let timeout = command.timeout.ok_or("verification needs a timeout")?;
        if timeout.is_zero() || Instant::now().checked_add(timeout).is_none() {
            return Err("invalid verification timeout");
        }
        Ok(Self {
            command: command
                .env_clear()
                .stdin(Vec::new())
                .kill_grace(Duration::ZERO)
                .capture(CaptureMode::Combined)
                .limit(OutputLimit::new(4096)),
        })
    }
}

#[async_trait]
impl Handler for VerifyUntilGreen {
    async fn run(&self, request: &Request) -> Result<Outcome, String> {
        match request.event {
            Event::Stop {
                reason: Stop::EndTurn,
                ..
            } => {}
            Event::Stop { .. } => return Ok(Outcome::Continue {}),
            _ => return Err("verification requires a stop event".into()),
        }
        let result = process::run(&self.command, future::pending())
            .await
            .map_err(|_| "could not run verification")?;
        match result.outcome {
            process::Outcome::Completed => {}
            process::Outcome::TimedOut => return Err("verification timed out".into()),
            process::Outcome::Cancelled => return Err("verification cancelled".into()),
        }
        let ProcessExit::Code(code) = result.exit else {
            return Err("verification terminated without an exit code".into());
        };
        if code == 0 {
            return Ok(Outcome::Continue {});
        }
        let CapturedStreams::Combined(output) = result.output else {
            return Err("missing verification output".into());
        };
        let details = output.to_lossy_string();
        Ok(Outcome::RequireContinuation {
            reason: format!(
                "Verification failed with exit code {code}.\n{}",
                details.trim()
            ),
        })
    }
}
