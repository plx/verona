//! A bounded host check for natural turn endings (#278).

use std::{fmt, future, time::Duration};

use async_trait::async_trait;
use tokio::time::Instant;
use verona_exec::{
    output::{CaptureMode, CapturedStreams, OutputLimit},
    process::{self, CommandSpec, ProcessExit},
};

use crate::{Event, Handler, HandlerError, HandlerKind, Outcome, Request, SetupError, Stop};

/// Verify a candidate final response with a trusted local command. A nonzero
/// exit requests another turn with at most 4 KiB of external diagnostics,
/// except 126 and 127, which fail the run as [`HandlerError::CheckNotRun`].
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
    pub fn new(command: CommandSpec) -> Result<Self, SetupError> {
        let timeout = command
            .timeout
            .ok_or(SetupError::NoTimeout(HandlerKind::VerifyUntilGreen))?;
        if timeout.is_zero() || Instant::now().checked_add(timeout).is_none() {
            return Err(SetupError::Timeout(HandlerKind::VerifyUntilGreen));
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
    async fn run(&self, request: &Request) -> Result<Outcome, HandlerError> {
        const KIND: HandlerKind = HandlerKind::VerifyUntilGreen;
        match request.event {
            Event::Stop {
                reason: Stop::EndTurn,
                ..
            } => {}
            Event::Stop { .. } => return Ok(Outcome::Continue {}),
            _ => return Err(HandlerError::NotAStop),
        }
        let result = process::run(&self.command, future::pending())
            .await
            .map_err(|error| HandlerError::process(KIND, error))?;
        match result.outcome {
            process::Outcome::Completed => {}
            process::Outcome::TimedOut => return Err(HandlerError::TimedOut(KIND)),
            process::Outcome::Cancelled => return Err(HandlerError::Cancelled(KIND)),
        }
        let ProcessExit::Code(code) = result.exit else {
            return Err(HandlerError::NoExitCode(KIND));
        };
        match code {
            0 => return Ok(Outcome::Continue {}),
            // Another turn is a paid request, and the model cannot repair the
            // settings. Only these two statuses say that a command could not
            // run. The output does not count, because a real check can print
            // `No such file` for good reasons (#1417).
            126 | 127 => return Err(HandlerError::CheckNotRun(code)),
            _ => {}
        }
        let CapturedStreams::Combined(output) = result.output else {
            return Err(HandlerError::NoOutput);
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
