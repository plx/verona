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

#[cfg(unix)]
use crate::running::process_id;
use crate::running::{RUNS, Running, Runs};
#[cfg(unix)]
use crate::tree::{begin_kill, finish_kill};

/// How long capture keeps reading after the process tree has ended. Pipes
/// normally close at once; this bounds the wait when a process that left the
/// tree still holds them.
const DRAIN_GRACE: Duration = Duration::from_millis(500);

/// The longest pause between checks on a command that has a timeout.
const MAX_POLL: Duration = Duration::from_millis(10);

/// Errors from [`run`].
pub enum RunError {
    /// The command could not be started, for example because the program
    /// does not exist or [`stop_runs`](crate::stop_runs) was called before.
    Spawn(io::Error),
    /// Waiting for the command, ending its process tree or reading its output
    /// failed. On macOS that includes a process of the tree that is still
    /// running after about a second of kills.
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
            Self::Io(_) => f.write_str(
                "failed to wait for the command, end its process tree or read its output",
            ),
            #[expect(
                clippy::use_debug,
                reason = "`Debug` is the only text form of a `Duration`"
            )]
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

/// The main process was reaped before this crate could read its status, as
/// the system can do in
/// [a host that ignores `SIGCHLD`](crate#a-host-that-ignores-sigchld).
#[cfg(unix)]
#[derive(Debug)]
struct StatusLost(io::Error);

#[cfg(unix)]
impl StatusLost {
    /// `error`, from a wait for the main process, under a [`StatusLost`] if it
    /// says that there is no such child any more.
    fn explain(error: io::Error) -> io::Error {
        if rustix::io::Errno::from_io_error(&error) == Some(rustix::io::Errno::CHILD) {
            io::Error::other(Self(error))
        } else {
            error
        }
    }
}

#[cfg(unix)]
impl fmt::Display for StatusLost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "the exit status of the command was lost, because its main process was already reaped",
        )
    }
}

#[cfg(unix)]
impl std::error::Error for StatusLost {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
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
/// In a host that ignores `SIGCHLD`, the system can reap the main process as
/// soon as it exits. Then its status is lost, and nothing is killed, because
/// the ID of its process group can already belong to another group. Background
/// processes that the command left behind keep running. See
/// [when this happens and what such a host does](crate#a-host-that-ignores-sigchld).
///
/// All of this happens on the calling thread. If the harness exits while the
/// command runs, that thread ends with it, and on Unix the tree is left
/// running without a deadline. A harness that exits without waiting for this
/// to return calls [`stop_runs`](crate::stop_runs) first, which kills the
/// tree.
///
/// # Errors
///
/// [`RunError::Spawn`] if the command cannot be started, [`RunError::Io`] if
/// waiting for it, ending its tree or reading its output fails, and
/// [`RunError::TimedOut`], with what it wrote, if `timeout` passes first.
/// In a host that ignores `SIGCHLD`, a lost status is a [`RunError::Io`] that
/// says so, also if `timeout` passed.
pub fn run(command: Command, timeout: Option<Duration>) -> Result<Output, RunError> {
    run_among(&RUNS, command, timeout)
}

/// [`run`], with `command` recorded in `runs` while it is running.
#[expect(
    clippy::disallowed_methods,
    reason = "a blocking run's deadline and drain grace, waited out on thread::sleep and recv_timeout, which follow std's clock (#762)"
)]
fn run_among(runs: &Runs, command: Command, timeout: Option<Duration>) -> Result<Output, RunError> {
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
    let (mut child, running) = runs.start(&mut command).map_err(RunError::Spawn)?;

    let watched = watch(child.as_mut(), deadline);
    // End the tree whether or not that failed.
    let status = end(child, running, watched.is_ok());
    let (stdout, stderr, exited) = watched.map_err(RunError::Io)?;
    let status = status.map_err(RunError::Io)?;

    let until = Instant::now() + DRAIN_GRACE;
    let output = Output {
        status,
        stdout: Capture::finish(stdout, until).map_err(RunError::Io)?,
        stderr: Capture::finish(stderr, until).map_err(RunError::Io)?,
    };
    match (exited, timeout) {
        (false, Some(timeout)) => Err(RunError::TimedOut { timeout, output }),
        _ => Ok(output),
    }
}

/// Kill what is left of `child`'s tree, reap its main process and return its
/// status. Nothing signals the group once the main process is reaped, because
/// another group could then get its ID.
///
/// `watched` says that [`watch`] succeeded. It has then just seen that the main
/// process is still a child of this process. If it failed, the main process can
/// have been reaped already. The group is then left alone, and this fails.
///
/// If the system reaps the children of a host that ignores `SIGCHLD`, nothing
/// holds the main process's ID if it ends between that look and the kill, as it
/// can when a timeout passes. Only the host can rule that out, by handling the
/// signal.
fn end(
    mut child: Box<dyn ChildWrapper>,
    running: Running<'_>,
    watched: bool,
) -> io::Result<ExitStatus> {
    #[cfg(unix)]
    if !watched && let Err(error) = has_exited(child.as_ref(), false) {
        drop(running);
        // Without the kill-on-drop layer, as below.
        drop(child.into_inner());
        return Err(error);
    }
    #[cfg(not(unix))]
    let _ = watched;
    // Kill whether or not the main process exited on its own, so a background
    // job stops and closes the pipes it holds.
    #[cfg(unix)]
    begin_kill(running.group());
    #[expect(
        clippy::let_underscore_must_use,
        reason = "an empty tree is not an error, and on Unix `finish_kill` reports a tree that is left"
    )]
    let _ = child.start_kill();
    #[cfg(unix)]
    let killed = finish_kill(running.group());
    #[cfg(not(unix))]
    let killed = Ok(());
    // The tree is killed, so `stop_runs` need not see it any more.
    drop(running);
    let status = child.wait();
    // The kill can also be what ended it in a host that ignores `SIGCHLD`.
    #[cfg(unix)]
    let status = status.map_err(StatusLost::explain);
    // Remove the kill-on-drop layer, so that dropping the child does not
    // signal the group again.
    drop(child.into_inner());
    killed.and(status)
}

/// Capture `child`'s output and wait for its main process to exit until
/// `deadline`. Returns the captures of its standard output and error, and
/// whether it exited in time.
fn watch(
    child: &mut dyn ChildWrapper,
    deadline: Option<Instant>,
) -> io::Result<(Option<Capture>, Option<Capture>, bool)> {
    drop(child.stdin().take());
    let stdout = child.stdout().take().map(Capture::start).transpose()?;
    let stderr = child.stderr().take().map(Capture::start).transpose()?;
    let exited = wait_until(main_process(child), deadline)?;
    Ok((stdout, stderr, exited))
}

/// Wait for `main` to exit until `deadline`, or without a limit, and return
/// whether it did. On Unix it is left for the caller to reap.
#[expect(
    clippy::disallowed_methods,
    reason = "the time left before a blocking run's deadline, slept with thread::sleep, which follows std's clock (#762)"
)]
#[cfg_attr(
    unix,
    expect(
        clippy::needless_pass_by_ref_mut,
        reason = "only the wait of other platforms changes `main`"
    )
)]
fn wait_until(main: &mut dyn ChildWrapper, deadline: Option<Instant>) -> io::Result<bool> {
    // The standard library has no wait with a timeout, so poll until a
    // deadline, starting fast for short commands and backing off to
    // `MAX_POLL`.
    let mut pause = Duration::from_millis(1);
    loop {
        if has_exited(main, deadline.is_none())? {
            return Ok(true);
        }
        if let Some(deadline) = deadline {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            pause = pause.min(left);
        }
        thread::sleep(pause);
        pause = (pause * 2).min(MAX_POLL);
    }
}

/// Whether `main` has exited. With `block` this waits until it has, though on
/// macOS it can also return `false` early, while `main` is stopped.
///
/// It does not reap `main`, which keeps the ID of its process group from
/// being reused while [`Runs`] can still signal the group.
#[cfg(unix)]
fn has_exited(main: &dyn ChildWrapper, block: bool) -> io::Result<bool> {
    crate::tree::has_exited(process_id(main)?, block).map_err(StatusLost::explain)
}

/// Whether `main` has exited. With `block` this waits until it has.
#[cfg(not(unix))]
fn has_exited(main: &mut dyn ChildWrapper, block: bool) -> io::Result<bool> {
    if block {
        main.wait().map(|_| true)
    } else {
        main.try_wait().map(|status| status.is_some())
    }
}

/// The program that was started, under the wrappers that [`run`] added.
/// Waiting on it waits for that one process, where a job object's wait on
/// Windows lasts until every process in the job has exited.
fn main_process(mut child: &mut dyn ChildWrapper) -> &mut dyn ChildWrapper {
    // The innermost child returns itself, as in `crate::tree::main_process`.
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
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "the send fails only when nobody waits for the output any more"
                )]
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

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use process_wrap::std::{CommandWrapper, KillOnDrop, ProcessGroup};

    use super::*;
    use crate::running::Background;

    /// The system can reap the main process before `run` reads its status, in a
    /// host that ignores `SIGCHLD`. Here the test reaps it. On macOS a host does
    /// not lose the status if only its launcher ignores the signal, so there
    /// `tests/run.rs` cannot check this.
    #[test]
    fn a_group_whose_main_process_has_been_reaped_is_left_alone() {
        let runs = Runs::new();
        let (background, child, running) = Background::start(&runs);
        let main = process_id(child.as_ref()).expect("its ID");
        rustix::process::waitpid(Some(main), rustix::process::WaitOptions::empty()).expect("reap");

        // `run` has seen its wait fail.
        let error = end(child, running, false).expect_err("its status is lost");
        assert!(error.to_string().contains("status of the command was lost"));
        background.assert_alive();
    }

    /// The commands of [`ending_a_command_never_signals_its_group_after_the_reap`],
    /// which its [`Spy`] also reads.
    static SPIED: Runs = Runs::new();

    /// Notes how a command's group is signalled and reaped.
    #[derive(Clone, Debug, Default)]
    struct Spy(Arc<Mutex<Vec<&'static str>>>);

    impl Spy {
        fn note(&self, event: &'static str) {
            self.0.lock().expect("notes").push(event);
        }
    }

    impl CommandWrapper for Spy {
        fn wrap_child(
            &mut self,
            child: Box<dyn ChildWrapper>,
            _core: &CommandWrap,
        ) -> io::Result<Box<dyn ChildWrapper>> {
            Ok(Box::new(SpiedChild {
                inner: child,
                spy: self.clone(),
            }))
        }
    }

    #[derive(Debug)]
    struct SpiedChild {
        inner: Box<dyn ChildWrapper>,
        spy: Spy,
    }

    impl ChildWrapper for SpiedChild {
        fn inner(&self) -> &dyn ChildWrapper {
            self.inner.as_ref()
        }

        fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
            self.inner.as_mut()
        }

        fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
            self.inner
        }

        fn start_kill(&mut self) -> io::Result<()> {
            self.spy.note("kill");
            self.inner.start_kill()
        }

        fn wait(&mut self) -> io::Result<ExitStatus> {
            self.spy.note(match SPIED.recorded() {
                0 => "reap",
                _ => "reap while recorded",
            });
            self.inner.wait()
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the tests build the std commands that verona_process::run takes"
    )]
    fn sh(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn a_command_is_forgotten_once_its_run_returns() {
        let runs = Runs::new();
        let output = run_among(&runs, sh("exit 3"), None).expect("run");
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(runs.recorded(), 0);

        let error = run_among(&runs, sh("sleep 30"), Some(Duration::from_millis(50)))
            .expect_err("times out");
        assert!(matches!(error, RunError::TimedOut { .. }), "{error:?}");
        assert_eq!(runs.recorded(), 0);
    }

    #[test]
    fn ending_a_command_never_signals_its_group_after_the_reap() {
        let spy = Spy::default();
        let mut command = CommandWrap::from(sh("sleep 30"));
        command
            .wrap(ProcessGroup::leader())
            .wrap(spy.clone())
            .wrap(KillOnDrop);
        let (child, running) = SPIED.start(&mut command).expect("start");
        assert_eq!(SPIED.recorded(), 1);
        let status = end(child, running, true).expect("end");
        assert!(!status.success());
        // Neither `stop_runs` nor dropping the child can signal the group
        // after the reap.
        assert_eq!(*spy.0.lock().expect("notes"), ["kill", "reap"]);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test gives a wait on a real process a deadline on std's clock"
    )]
    fn waiting_leaves_the_main_process_to_be_reaped() {
        for deadline in [None, Some(Instant::now() + Duration::from_secs(10))] {
            let runs = Runs::new();
            let mut command = CommandWrap::from(sh("exit 3"));
            command.wrap(ProcessGroup::leader());
            let (mut child, running) = runs.start(&mut command).expect("start");
            assert!(wait_until(child.as_mut(), deadline).expect("wait"));
            // The process still holds its ID, so the recorded group cannot
            // be another command's. A reaped one would be an error here.
            assert!(has_exited(child.as_ref(), false).expect("still a child"));
            drop(running);
            assert_eq!(child.wait().expect("reap").code(), Some(3));
        }
    }
}
