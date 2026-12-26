//! Owned by #946: The commands that [`run`](crate::run) is running, and the
//! shutdown that kills them.
//!
//! The thread that called `run` enforces the command's timeout and kills its
//! process tree. If the harness exits first, that thread goes with it, and on
//! Unix the process group would keep running without a deadline. [`Runs`]
//! records each command from its start until its main process is about to be
//! reaped, so that [`stop_runs`] can kill it.

use std::io;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use process_wrap::std::{ChildWrapper, CommandWrap};

#[cfg(unix)]
use crate::tree::{finish_kill, has_exited, kill_group};

/// The commands of this process.
pub(crate) static RUNS: Runs = Runs::new();

/// How long [`stop_runs`] waits for commands that are just being started.
/// Starting one normally takes milliseconds. The bound keeps a program on a
/// file system that does not respond from holding up the harness's exit.
const START_GRACE: Duration = Duration::from_secs(2);

/// Shut down [`run`](crate::run) for the rest of this process: kill the
/// process tree of every command it is running and refuse to start another.
///
/// Call this when the harness stops, before it exits or waits for the threads
/// that are blocked in `run`. The thread that called `run` is what enforces
/// the command's timeout and kills its tree, so a command that is still
/// running when the harness exits would otherwise outlive it.
///
/// Each killed command's `run` returns promptly with the status of its killed
/// main process and what it had written. Every later `run` returns
/// [`RunError::Spawn`](crate::RunError::Spawn) without starting its command,
/// so a caller that tries several commands in turn does not start the next
/// one. A command whose `run` has already killed its tree is not signalled, and
/// neither is one whose main process the system has already reaped, as it can in
/// [a host that ignores `SIGCHLD`](crate#a-host-that-ignores-sigchld).
/// A command that is being started during this call is killed as well: this
/// waits up to 2 seconds for it to start. On macOS this returns once the
/// killed processes are gone, or after about a second for each command with a
/// process that cannot be killed.
///
/// This cannot be undone, and calling it again does no harm. Children started
/// with [`wrap`](crate::wrap) are not affected. Dropping them kills their
/// trees.
///
/// On Windows a running command is not killed here. Its job object is set to
/// kill its processes when the harness's handle to it closes, which Windows
/// does when the harness exits.
pub fn stop_runs() {
    RUNS.stop(START_GRACE);
}

/// The commands that are running, until [`stop`](Self::stop) ends them all.
pub(crate) struct Runs {
    state: Mutex<State>,
    /// Notified when a command has been started and recorded, or has failed
    /// to start.
    started: Condvar,
}

struct State {
    /// Set once, by [`Runs::stop`].
    stopped: bool,
    /// How many commands are being started and are not in `trees` yet.
    starting: usize,
    trees: Vec<Tree>,
}

impl Runs {
    pub(crate) const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                stopped: false,
                starting: 0,
                trees: Vec::new(),
            }),
            started: Condvar::new(),
        }
    }

    /// Start `command` and record its process tree until the returned
    /// [`Running`] is dropped. Drop it before the main process is reaped.
    ///
    /// # Errors
    ///
    /// If the command cannot be started, or [`stop`](Self::stop) was called
    /// before.
    pub(crate) fn start(
        &self,
        command: &mut CommandWrap,
    ) -> io::Result<(Box<dyn ChildWrapper>, Running<'_>)> {
        {
            let mut state = self.lock();
            if state.stopped {
                return Err(io::Error::other("Verona is stopping"));
            }
            state.starting += 1;
        }
        // Not under the lock: a slow start must not hold up other commands.
        let started = command.spawn().and_then(|child| {
            let tree = Tree::of(child.as_ref())?;
            Ok((child, tree))
        });
        let mut state = self.lock();
        state.starting -= 1;
        self.started.notify_all();
        let (child, tree) = started?;
        state.trees.push(tree);
        if state.stopped {
            // `stop` ran while the command was starting, so it did not see
            // this tree.
            tree.kill();
            tree.finish_kill();
        }
        Ok((child, Running { runs: self, tree }))
    }

    /// Kill every recorded tree and refuse commands from now on. Waits up to
    /// `grace` for commands that are being started, which [`start`](Self::start)
    /// then kills.
    fn stop(&self, grace: Duration) {
        let mut state = self.lock();
        state.stopped = true;
        for tree in &state.trees {
            tree.kill();
        }
        // Only now, so that no tree waits for the end of another.
        for tree in &state.trees {
            tree.finish_kill();
        }
        // Whether the wait ran out makes no difference: there is nothing
        // left to do for a command that has not started by then.
        drop(
            self.started
                .wait_timeout_while(state, grace, |state| state.starting > 0),
        );
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Keeps a command's tree recorded in its [`Runs`] until this is dropped.
pub(crate) struct Running<'a> {
    runs: &'a Runs,
    tree: Tree,
}

#[cfg(unix)]
impl Running<'_> {
    /// The process group that the command's main process leads.
    pub(crate) fn group(&self) -> rustix::process::Pid {
        self.tree.0
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let mut state = self.runs.lock();
        if let Some(index) = state.trees.iter().position(|tree| *tree == self.tree) {
            state.trees.swap_remove(index);
        }
    }
}

/// A command's process tree, as [`Runs::stop`] kills it: the process group
/// that its main process leads. The group's ID stays reserved, so signalling
/// it cannot reach another process, until the main process is reaped.
#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Tree(rustix::process::Pid);

#[cfg(unix)]
impl Tree {
    fn of(child: &dyn ChildWrapper) -> io::Result<Self> {
        process_id(child).map(Self)
    }

    fn kill(self) {
        // Otherwise the ID can belong to another group by now. `run` drops the
        // record before it reaps the main process, but in a host that ignores
        // `SIGCHLD` the system can reap it, maybe before `run` has noticed.
        // There it can still be reaped between this look and the kill.
        if has_exited(self.0, false).is_ok() {
            kill_group(self.0);
        }
    }

    /// Wait for the end of [`kill`](Self::kill), up to about a second.
    fn finish_kill(self) {
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the harness is stopping, so there is no one to report a failure to"
        )]
        let _ = finish_kill(self.0);
    }
}

/// Nothing to kill: on Windows the job object ends the tree when the harness
/// exits and its handle to the job closes.
#[cfg(not(unix))]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Tree;

#[cfg(not(unix))]
impl Tree {
    #[expect(clippy::unnecessary_wraps, reason = "it can fail on Unix")]
    fn of(_child: &dyn ChildWrapper) -> io::Result<Self> {
        Ok(Self)
    }

    #[expect(clippy::unused_self, reason = "it kills a group on Unix")]
    fn kill(self) {}

    #[expect(clippy::unused_self, reason = "it kills a group on Unix")]
    fn finish_kill(self) {}
}

/// The process ID of `child`'s main process. A child that [`run`](crate::run)
/// starts leads its process group, so this is the group's ID too.
#[cfg(unix)]
pub(crate) fn process_id(child: &dyn ChildWrapper) -> io::Result<rustix::process::Pid> {
    i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .ok_or_else(|| io::Error::other("the command has no valid process ID"))
}

#[cfg(test)]
#[cfg(unix)]
impl Runs {
    /// How many commands are recorded.
    pub(crate) fn recorded(&self) -> usize {
        self.lock().trees.len()
    }
}

/// A process that a test's command leaves in its group when it exits with 3.
#[cfg(test)]
#[cfg(unix)]
pub(crate) struct Background {
    input: io::PipeWriter,
    output: io::PipeReader,
}

#[cfg(test)]
#[cfg(unix)]
impl Background {
    /// Start such a command in `runs`. Also returns its main process.
    #[expect(
        clippy::disallowed_methods,
        reason = "the test starts a command as verona_process::run does"
    )]
    pub(crate) fn start(runs: &Runs) -> (Self, Box<dyn ChildWrapper>, Running<'_>) {
        let (stdin, input) = io::pipe().expect("pipe");
        let (output, stdout) = io::pipe().expect("pipe");
        let mut command = std::process::Command::new("/bin/sh");
        // The process keeps the group, and so its ID, in use.
        command
            .args(["-c", "exec 3<&0; cat <&3 & exit 3"])
            .stdin(stdin)
            .stdout(stdout);
        let mut command = CommandWrap::from(command);
        command.wrap(process_wrap::std::ProcessGroup::leader());
        let (child, running) = runs.start(&mut command).expect("start");
        (Self { input, output }, child, running)
    }

    /// Check that the process still answers, then let it end.
    pub(crate) fn assert_alive(self) {
        use std::io::{Read as _, Write as _};

        let Self {
            mut input,
            mut output,
        } = self;
        input.write_all(b"alive").expect("it still reads");
        drop(input);
        let mut answer = String::new();
        output.read_to_string(&mut answer).expect("read");
        assert_eq!(answer, "alive");
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;

    use process_wrap::std::{CommandWrapper, KillOnDrop, ProcessGroup};

    use super::*;

    const SIGKILL: i32 = 9;
    const DEADLINE: Duration = Duration::from_secs(10);

    /// Holds a start between the command's spawn and its record: reports the
    /// spawn, then waits to be released.
    #[derive(Debug)]
    struct Held {
        spawned: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl CommandWrapper for Held {
        fn wrap_child(
            &mut self,
            child: Box<dyn ChildWrapper>,
            _core: &CommandWrap,
        ) -> io::Result<Box<dyn ChildWrapper>> {
            self.spawned.send(()).map_err(io::Error::other)?;
            let release = self
                .release
                .get_mut()
                .map_err(|error| io::Error::other(error.to_string()))?;
            release.recv_timeout(DEADLINE).map_err(io::Error::other)?;
            Ok(child)
        }
    }

    /// A `sleep` that leads its own group and whose start is held, with the
    /// ends that see its spawn and release it.
    #[expect(
        clippy::disallowed_methods,
        reason = "the test starts a command as verona_process::run does"
    )]
    fn held_sleep() -> (CommandWrap, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (spawned, on_spawn) = mpsc::channel();
        let (release, on_release) = mpsc::channel();
        let mut command = Command::new("sleep");
        command.arg("30");
        let mut command = CommandWrap::from(command);
        command
            .wrap(ProcessGroup::leader())
            .wrap(Held {
                spawned,
                release: Mutex::new(on_release),
            })
            .wrap(KillOnDrop);
        (command, on_spawn, release)
    }

    #[test]
    fn stopping_waits_for_a_command_that_is_being_started_and_kills_it() {
        let runs = Runs::new();
        let (mut command, spawned, release) = held_sleep();
        thread::scope(|scope| {
            let start = scope.spawn(|| runs.start(&mut command));
            spawned.recv_timeout(DEADLINE).expect("the command spawns");
            let (stopped, on_stop) = mpsc::channel();
            let runs = &runs;
            scope.spawn(move || {
                runs.stop(DEADLINE);
                stopped.send(()).expect("report the stop");
            });
            assert_eq!(
                on_stop.recv_timeout(Duration::from_millis(200)),
                Err(mpsc::RecvTimeoutError::Timeout),
                "the stop did not wait for the command to be recorded"
            );
            release.send(()).expect("release the start");
            on_stop
                .recv_timeout(DEADLINE)
                .expect("the stop ends once the command is recorded");
            let (mut child, _running) = start.join().expect("join").expect("start");
            assert_eq!(child.wait().expect("wait").signal(), Some(SIGKILL));
        });
    }

    #[test]
    fn stopping_gives_up_on_a_slow_start_which_is_killed_once_it_ends() {
        let runs = Runs::new();
        let (mut command, spawned, release) = held_sleep();
        thread::scope(|scope| {
            let start = scope.spawn(|| runs.start(&mut command));
            spawned.recv_timeout(DEADLINE).expect("the command spawns");
            // Returns although the start is still held.
            runs.stop(Duration::from_millis(50));
            release.send(()).expect("release the start");
            let (mut child, _running) = start.join().expect("join").expect("start");
            assert_eq!(child.wait().expect("wait").signal(), Some(SIGKILL));
        });
    }

    /// The system can reap the main process of a recorded command, in a host
    /// that ignores `SIGCHLD`. Here the test reaps it.
    #[test]
    fn stopping_does_not_signal_a_group_whose_main_process_has_been_reaped() {
        let runs = Runs::new();
        let (background, mut child, _running) = Background::start(&runs);
        assert_eq!(child.wait().expect("reap").code(), Some(3));
        runs.stop(Duration::ZERO);
        background.assert_alive();
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test starts a command as verona_process::run does"
    )]
    fn a_failed_start_does_not_hold_up_a_stop() {
        let runs = Runs::new();
        let mut command = CommandWrap::from(Command::new("verona-no-such-program"));
        assert!(runs.start(&mut command).is_err());
        assert_eq!(runs.recorded(), 0);
        assert_eq!(runs.lock().starting, 0);
    }
}
