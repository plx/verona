//! One complete, supervised exchange on a child process's pipes (#1591).
//!
//! Protocol output is all-or-nothing. A capture intended for terminal
//! display can retain a head and tail, but splicing them here could turn
//! a truncated reply into valid data.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::Path;
use std::process::ExitStatus;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;
use verona_types::ByteSize;

use super::{CommandSpec, DRAIN_GRACE};

/// Host limits for a protocol operation. Both streams are always separate.
#[derive(Debug, Clone, Copy)]
pub struct PipeLimits {
    /// Cap on complete protocol bytes.
    pub stdout: ByteSize,
    /// Independent cap on the diagnostic stream.
    pub stderr: ByteSize,
    /// Time from starting the process through the last protocol byte.
    pub timeout: Duration,
}

/// The leader's exit and two complete byte streams. A failed exit still
/// has a status and can be distinguished from a lost or interrupted job.
pub struct PipeOutput {
    /// The observed exit of the leader.
    pub exit: ExitStatus,
    /// Complete, untrusted protocol output.
    pub stdout: Vec<u8>,
    /// Complete, private diagnostics. Never mix them into a reply.
    pub stderr: Vec<u8>,
}

impl fmt::Debug for PipeOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipeOutput")
            .field("exit", &self.exit)
            .field("stdout_bytes", &self.stdout.len())
            .field("stderr_bytes", &self.stderr.len())
            .finish()
    }
}

/// A protocol operation that could not start or could not be completed.
/// Retain only I/O error kinds because a message can include a path,
/// program or untrusted bytes.
#[derive(Debug, thiserror::Error)]
pub enum PipeError {
    /// Validation or capacity limits stopped this call before spawn.
    #[error("the protocol operation was refused before launch")]
    Refused,
    /// Cancellation was already requested before selecting a child.
    #[error("the protocol operation was cancelled before launch")]
    CancelledBeforeLaunch,
    /// A private launch directory or executable could not be prepared.
    #[error("cannot prepare a private protocol launch ({0})")]
    Setup(io::ErrorKind),
    /// The system refused to start the program.
    #[error("cannot launch the protocol program ({0})")]
    Spawn(io::ErrorKind),
    /// Cancellation after a successful launch.
    #[error("the protocol operation was cancelled")]
    Cancelled,
    /// The deadline expired.
    #[error("the protocol operation timed out")]
    Timeout,
    /// Either stdout or stderr exceeded its own byte cap.
    #[error("a protocol operation stream exceeded its limit")]
    Overflow,
    /// The request could not be sent or a reply could not be read.
    #[error("protocol pipe transfer failed ({0})")]
    Transfer(io::ErrorKind),
    /// A descendant outside the tree kept a pipe open after cleanup.
    #[error("a protocol operation pipe remained open after the leader exited")]
    Incomplete,
    /// The leader or a descendant could not be accounted for.
    #[error("cannot confirm protocol process cleanup ({0})")]
    Tree(io::ErrorKind),
    /// The private launch directory could not be removed.
    #[error("cannot remove the protocol launch directory ({0})")]
    Cleanup(io::ErrorKind),
}

impl PipeError {
    /// Whether the helper may already have caused an external effect.
    #[must_use]
    pub const fn started(&self) -> bool {
        !matches!(
            self,
            Self::Refused | Self::CancelledBeforeLaunch | Self::Setup(_) | Self::Spawn(_)
        )
    }
}

async fn drain(stream: impl AsyncRead, limit: ByteSize) -> Result<Vec<u8>, PipeError> {
    let mut bytes = Vec::new();
    let limited = stream.take(limit.get().saturating_add(1));
    tokio::pin!(limited);
    limited
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| PipeError::Transfer(error.kind()))?;
    if ByteSize::from_len(bytes.len()) > limit {
        return Err(PipeError::Overflow);
    }
    Ok(bytes)
}

/// Run a host-selected absolute program with literal arguments, a fresh
/// environment and an explicit absolute directory. The caller supplies
/// any required OS sandbox. Write the complete input to stdin, close it,
/// and require both output streams to reach EOF within their own limits.
/// The child and its tree belong to this future even on drop.
///
/// # Errors
///
/// Return [`PipeError`] on preflight refusal, spawn or transfer failure,
/// timeout, cancellation, overflow or incomplete cleanup. Never return
/// a prefix of a protocol reply.
pub async fn run_piped(
    program: &Path,
    args: &[OsString],
    cwd: &Path,
    input: &[u8],
    limits: PipeLimits,
    cancel: impl Future<Output = ()>,
) -> Result<PipeOutput, PipeError> {
    if !program.is_absolute() || !cwd.is_absolute() || limits.timeout.is_zero() {
        return Err(PipeError::Refused);
    }
    tokio::pin!(cancel);
    tokio::select! {
        biased;
        () = &mut cancel => return Err(PipeError::CancelledBeforeLaunch),
        () = std::future::ready(()) => {}
    }
    let deadline = Instant::now()
        .checked_add(limits.timeout)
        .ok_or(PipeError::Refused)?;
    // A piped stdin is needed but the owned command specification must
    // never contain a copy of the validated arguments.
    let mut child = CommandSpec::program(program, args)
        .cwd(cwd)
        .env_clear()
        .stdin(Vec::new())
        .to_command()
        .spawn()
        .map_err(|error| PipeError::Spawn(error.kind()))?;
    let stdin = child.stdin().take();
    let stdout = child.stdout().take();
    let stderr = child.stderr().take();
    // Keep all three futures inside the owner. No feeder or reader can
    // detach after an error, a deadline or cancellation.
    let transfer = async move {
        let (Some(mut stdin), Some(stdout), Some(stderr)) = (stdin, stdout, stderr) else {
            return Err(PipeError::Transfer(io::ErrorKind::BrokenPipe));
        };
        let feed = async move {
            let sent = stdin.write_all(input).await;
            drop(stdin);
            sent.map_err(|error| PipeError::Transfer(error.kind()))
        };
        let ((), out, err) = tokio::try_join!(
            feed,
            drain(stdout, limits.stdout),
            drain(stderr, limits.stderr)
        )?;
        Ok((out, err))
    };
    tokio::pin!(transfer);
    let mut streams = None;
    let observed = loop {
        tokio::select! {
            biased;
            () = &mut cancel => break Err(PipeError::Cancelled),
            () = tokio::time::sleep_until(deadline) => break Err(PipeError::Timeout),
            exited = verona_process::main_process_exited(child.as_mut()) => {
                break exited.map_err(|error| PipeError::Tree(error.kind()));
            }
            result = &mut transfer, if streams.is_none() => match result {
                Ok(bytes) => streams = Some(bytes),
                Err(error) => break Err(error),
            },
        }
    };
    // Kill before reaping, including on an early leader exit. A descendant
    // holding a pipe must never postpone tree cleanup until the deadline.
    let stopped = verona_process::terminate(child.as_mut(), Duration::ZERO).await;
    let exit = child
        .wait()
        .await
        .map_err(|error| PipeError::Tree(error.kind()))?;
    stopped.map_err(|error| PipeError::Tree(error.kind()))?;
    observed?;
    let (stdout, stderr) = if let Some(bytes) = streams {
        bytes
    } else {
        tokio::select! {
            biased;
            () = &mut cancel => return Err(PipeError::Cancelled),
            () = tokio::time::sleep_until(deadline) => return Err(PipeError::Timeout),
            drained = tokio::time::timeout(DRAIN_GRACE, transfer) =>
                drained.map_err(|_expired| PipeError::Incomplete)??,
        }
    };
    Ok(PipeOutput {
        exit,
        stdout,
        stderr,
    })
}
