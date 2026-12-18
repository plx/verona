//! Owned by #751: Run a command to completion or a timeout without a runtime.
//!
//! [`run`] is the blocking counterpart of the process manager in
//! `verona-exec`, for callers that sit below it or outside an async runtime:
//! credential helpers, the Monty version probe and Git for checkpoints.

use std::any::Any;
use std::fmt;
use std::io::{self, Read};
use std::process::{Command, ExitStatus, Output};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use process_wrap::std::{ChildWrapper, CommandWrap};

/// How long capture keeps reading after the process tree has ended. Pipes
/// normally close at once; this bounds the wait when a process that left the
/// tree still holds them.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

/// The longest pause between checks on a command that has a timeout.
const MAX_POLL: Duration = Duration::from_millis(10);

/// Errors from [`run`].
pub enum RunError {
    /// The command could not be started, for example because the program
    /// does not exist.
    Spawn(io::Error),
    /// Waiting for the command, or reading its output, failed.
    Io(io::Error),
    /// The command ran past its timeout, and its process tree was killed.
    TimedOut {
        /// The timeout that passed.
        timeout: Duration,
        /// What the command wrote before it was killed. The status is that of
        /// the killed main process.
        output: Output,
    },
}

impl fmt::Debug for RunError {
    // The output can hold a secret, such as a credential helper's key, so
    // only its size is shown.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(error) => f.debug_tuple("Spawn").field(error).finish(),
            Self::Io(error) => f.debug_tuple("Io").field(error).finish(),
            Self::TimedOut { timeout, output } => f
                .debug_struct("TimedOut")
                .field("timeout", timeout)
                .field("status", &output.status)
                .field("stdout_bytes", &output.stdout.len())
                .field("stderr_bytes", &output.stderr.len())
                .finish(),
        }
    }
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(_) => f.write_str("failed to start the command"),
            Self::Io(_) => f.write_str("failed to wait for the command or read its output"),
            Self::TimedOut { timeout, .. } => write!(f, "the command timed out after {timeout:?}"),
        }
    }
}

impl std::error::Error for RunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn(error) | Self::Io(error) => Some(error),
            Self::TimedOut { .. } => None,
        }
    }
}

/// Run `command` in a process tree of its own until it exits or `timeout`
/// passes, and return its output once the tree is gone.
///
/// This blocks the calling thread and needs no async runtime. On Unix the
/// command leads a new process group, set without a `pre_exec` hook, so the
/// standard library can still start it with `posix_spawn` (see
/// [`Leader::Group`](crate::Leader::Group)). On Windows it runs in a job
/// object.
///
/// The standard streams are used as `command` sets them. Set standard input
/// explicitly, for example to [`Stdio::null`](std::process::Stdio::null): a
/// command that inherits it can read the harness's terminal. If it is piped,
/// it is closed at once. Standard output and error are captured when they
/// are piped, as with [`Child::wait_with_output`](std::process::Child::wait_with_output),
/// and are empty otherwise.
///
/// When the main process exits, or `timeout` passes, every process that is
/// left in the tree is killed, so a background job does not outlive the
/// command, and the main process is reaped. Output is then read until the
/// pipes close, or for at most 500 ms more if a process that left the tree
/// still holds them. After that, capture stops, and nothing such a process
/// writes is returned. On Unix, the thread that reads the pipe is woken when
/// capture stops: it closes the read end and ends at once, without waiting
/// for the process, so every later write of the process fails. On other
/// platforms the thread stays blocked reading the pipe, and keeps the read
/// end open, until the process writes to it again or closes it, for example
/// by exiting. Only then does the thread close the read end and end, so the
/// process's first write after capture stops succeeds and later ones fail.
/// With a timeout the main process is checked every few milliseconds;
/// without one this waits for it without polling.
///
/// # Errors
///
/// [`RunError::Spawn`] if the command cannot be started, [`RunError::Io`] if
/// waiting for it or reading its output fails, and [`RunError::TimedOut`],
/// with what it wrote, if `timeout` passes first.
#[expect(
    clippy::disallowed_methods,
    reason = "a blocking run's deadline and drain grace, waited out on thread::sleep and recv_timeout, which follow std's clock (#762)"
)]
pub fn run(command: Command, timeout: Option<Duration>) -> Result<Output, RunError> {
    // This wait blocks its thread, on `thread::sleep` and `recv_timeout`, so
    // the deadline is std's `Instant`, which those follow. Under tokio's
    // paused test clock a `tokio::time::Instant` deadline would never arrive.
    let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));

    let mut command = CommandWrap::from(command);
    #[cfg(unix)]
    command.wrap(process_wrap::std::ProcessGroup::leader());
    #[cfg(windows)]
    command.wrap(process_wrap::std::JobObject);
    // Last, so that it is the outermost layer and kills the tree on drop
    // whichever way this function returns.
    command.wrap(process_wrap::std::KillOnDrop);
    let mut child = command.spawn().map_err(RunError::Spawn)?;

    drop(child.stdin().take());
    let stdout = child.stdout().take().map(Capture::start).transpose();
    let stderr = child.stderr().take().map(Capture::start).transpose();
    let (stdout, stderr) = (stdout.map_err(RunError::Io)?, stderr.map_err(RunError::Io)?);

    let exited = wait_until(main_process(child.as_mut()), deadline).map_err(RunError::Io)?;
    // Kill what is left of the tree whether or not the main process exited
    // on its own, so a background job stops and closes the pipes it holds.
    // An empty tree is not an error.
    let _ = child.start_kill();
    let status = child.wait().map_err(RunError::Io)?;
    // The tree is gone and the main process reaped. Remove the kill-on-drop
    // layer so dropping the child does not signal the group again.
    drop(child.into_inner());

    let until = Instant::now() + DRAIN_GRACE;
    let output = Output {
        status,
        stdout: Capture::finish(stdout, until).map_err(RunError::Io)?,
        stderr: Capture::finish(stderr, until).map_err(RunError::Io)?,
    };
    match (exited, timeout) {
        (None, Some(timeout)) => Err(RunError::TimedOut { timeout, output }),
        _ => Ok(output),
    }
}

/// Wait for `main` to exit until `deadline`, or without a limit. Returns
/// `None` if the deadline passed first.
#[expect(
    clippy::disallowed_methods,
    reason = "the time left before a blocking run's deadline, slept with thread::sleep, which follows std's clock (#762)"
)]
fn wait_until(
    main: &mut dyn ChildWrapper,
    deadline: Option<Instant>,
) -> io::Result<Option<ExitStatus>> {
    let Some(deadline) = deadline else {
        return main.wait().map(Some);
    };
    // The standard library has no wait with a timeout, so poll, starting
    // fast for short commands and backing off to `MAX_POLL`.
    let mut pause = Duration::from_millis(1);
    loop {
        if let Some(status) = main.try_wait()? {
            return Ok(Some(status));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        thread::sleep(pause.min(left));
        pause = (pause * 2).min(MAX_POLL);
    }
}

/// The program that was started, under the wrappers that [`run`] added.
/// Waiting on it waits for that one process, where a job object's wait on
/// Windows lasts until every process in the job has exited.
fn main_process(mut child: &mut dyn ChildWrapper) -> &mut dyn ChildWrapper {
    // The innermost child returns itself, as in `crate::main_process`.
    loop {
        let address = std::ptr::from_mut(child).cast::<()>();
        let kind = (&*child as &dyn Any).type_id();
        let inner = child.inner_mut();
        if std::ptr::eq(address, std::ptr::from_mut(inner).cast::<()>())
            && kind == (&*inner as &dyn Any).type_id()
        {
            return inner;
        }
        child = inner;
    }
}

/// One output pipe, read on a thread of its own until it closes or the
/// capture ends.
///
/// The bytes go into a shared buffer, so that what has been read can still
/// be returned if the pipe stays open after the tree has ended. Taking the
/// buffer, or dropping the capture, ends it: the thread appends nothing
/// more, so a process that left the tree and keeps writing cannot grow the
/// buffer.
///
/// When the thread returns, it closes its end of the pipe, and a process
/// that still holds the other end gets `EPIPE` (or `SIGPIPE`) on its next
/// write. When that happens depends on the platform:
///
/// - On Unix the thread waits on the output pipe and on a wake-up pipe
///   together, and reads only once the output pipe has something to
///   deliver. The capture holds the write end of the wake-up pipe and never
///   writes to it. Dropping the capture, which [`finish`](Self::finish) does
///   once it has taken the buffer, closes that end, and the thread wakes and
///   returns at once, even if the output pipe stays silent. As it returns it
///   closes its end of the output pipe and the read end of the wake-up pipe,
///   so nothing of the capture is left in use.
/// - On other platforms the thread blocks in `read`, so it notices that the
///   capture ended only when that read returns: when a process that holds
///   the pipe writes to it again, or every one of them has closed it, for
///   example by exiting. Until then the thread and its end of the pipe stay
///   in use.
struct Capture {
    /// What the pipe has delivered so far, or `None` once the capture ended.
    buffer: Arc<Mutex<Option<Vec<u8>>>>,
    done: mpsc::Receiver<io::Result<()>>,
    /// The write end of the wake-up pipe, which closes when the capture is
    /// dropped. It is never written to.
    #[cfg(unix)]
    _wake: io::PipeWriter,
}

impl Capture {
    fn start(pipe: impl Read + Pollable + Send + 'static) -> io::Result<Self> {
        let buffer = Arc::new(Mutex::new(Some(Vec::new())));
        let (sender, done) = mpsc::channel();
        let shared = Arc::clone(&buffer);
        // The standard library makes both ends close-on-exec, so a command
        // started later, on any thread, does not inherit the write end and
        // keep the thread from waking.
        #[cfg(unix)]
        let (woken, wake) = io::pipe()?;
        let mut source = Source {
            pipe,
            #[cfg(unix)]
            woken,
        };
        thread::Builder::new()
            .name("verona-process-output".to_owned())
            .spawn(move || {
                let _ = sender.send(read_into(&mut source, &shared));
            })?;
        Ok(Self {
            buffer,
            done,
            #[cfg(unix)]
            _wake: wake,
        })
    }

    /// What the pipe delivered, once it closes or at `until`, whichever is
    /// first. A missing pipe delivered nothing.
    #[expect(
        clippy::disallowed_methods,
        reason = "the time left of a blocking run's drain grace, waited with recv_timeout, which follows std's clock (#762)"
    )]
    fn finish(capture: Option<Self>, until: Instant) -> io::Result<Vec<u8>> {
        let Some(capture) = capture else {
            return Ok(Vec::new());
        };
        // A timeout means that a process outside the tree still holds the
        // pipe. Taking the buffer ends the capture, so the thread stops
        // appending, and on Unix dropping the capture as this returns wakes
        // the thread, which lets go of the pipe (see `Capture`). A
        // disconnect means the thread ended without reporting, which
        // `read_into` does not do.
        if let Ok(Err(error)) = capture
            .done
            .recv_timeout(until.saturating_duration_since(Instant::now()))
        {
            return Err(error);
        }
        Ok(capture.take())
    }

    /// End the capture and return what it read.
    fn take(&self) -> Vec<u8> {
        self.buffer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .unwrap_or_default()
    }
}

impl Drop for Capture {
    // Ends a capture that `finish` did not, for example when waiting for the
    // command failed, so the thread does not keep filling a buffer that no
    // one will read. On Unix the wake-up pipe's write end closes right
    // after this, which wakes the thread.
    fn drop(&mut self) {
        drop(self.take());
    }
}

/// What a [`Capture`] needs of an output pipe besides reading it. On Unix,
/// where it polls the pipe, that is a file descriptor.
#[cfg(unix)]
use std::os::fd::AsFd as Pollable;

/// What a [`Capture`] needs of an output pipe besides reading it. Only Unix
/// polls the pipe, so elsewhere that is nothing.
#[cfg(not(unix))]
trait Pollable {}

#[cfg(not(unix))]
impl<T> Pollable for T {}

/// The reading side of a [`Capture`]: the output pipe and, on Unix, the read
/// end of the wake-up pipe.
struct Source<P> {
    pipe: P,
    /// Reaches its end of file once the capture has been dropped.
    #[cfg(unix)]
    woken: io::PipeReader,
}

impl<P: Read + Pollable> Source<P> {
    /// Read what the pipe delivers next, or return `None` if the capture
    /// ended first.
    ///
    /// On Unix this waits for either pipe and reads only if the capture is
    /// still going, so the read does not block. Elsewhere it reads at once,
    /// and the caller notices the end of the capture when the read returns.
    fn read(&mut self, chunk: &mut [u8]) -> io::Result<Option<usize>> {
        #[cfg(unix)]
        {
            use rustix::event::{PollFd, PollFlags, poll};

            let mut fds = [
                PollFd::new(&self.pipe, PollFlags::IN),
                PollFd::new(&self.woken, PollFlags::IN),
            ];
            // An interruption is retried by the caller, like one of `read`.
            poll(&mut fds, None)?;
            // Any event on the wake-up pipe, an end of file or a hang-up,
            // means that the capture was dropped. Otherwise the output pipe
            // has data, an end of file or an error, and reading it returns
            // at once.
            if !fds[1].revents().is_empty() {
                return Ok(None);
            }
        }
        self.pipe.read(chunk).map(Some)
    }
}

/// Append what `source` delivers to `buffer` until the pipe closes or the
/// capture ends, when `buffer` holds `None` or, on Unix, the wake-up pipe
/// reports it.
fn read_into(
    source: &mut Source<impl Read + Pollable>,
    buffer: &Mutex<Option<Vec<u8>>>,
) -> io::Result<()> {
    let mut chunk = [0; 8192];
    loop {
        match source.read(&mut chunk) {
            Ok(None | Some(0)) => return Ok(()),
            Ok(Some(read)) => {
                let mut buffer = buffer.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(buffer) = buffer.as_mut() else {
                    return Ok(());
                };
                buffer.extend_from_slice(&chunk[..read]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}
