//! Owned by #751: Process trees for Tokio children: wrappers and kill.
//!
//! [`wrap`] chooses the `process_wrap` wrappers that put a child in a tree of
//! its own and kill that tree when the child is dropped. [`terminate`] stops
//! a spawned tree, and [`main_process_exited`] waits for the program itself.

use std::any::Any;
use std::io;
#[cfg(unix)]
use std::pin::Pin;
#[cfg(unix)]
use std::process::ExitStatus;
use std::time::Duration;

use process_wrap::tokio::{ChildWrapper, CommandWrap};

/// `SIGTERM`, which has this number on every Unix platform.
#[cfg(unix)]
const SIGTERM: i32 = 15;

/// How long [`main_process_exited`] waits for a `SIGCHLD` before it looks
/// again without one.
#[cfg(unix)]
const LOOK_AGAIN: Duration = Duration::from_millis(100);

/// How a child's process tree is set apart from the harness on Unix.
///
/// On Windows every tree is a job object, whichever is chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Leader {
    /// The child leads a new session, which also makes it the leader of a
    /// new process group. The session has no controlling terminal, so a
    /// program that opens `/dev/tty` to prompt for a password fails at once
    /// instead of waiting on, or reading from, the user's terminal.
    ///
    /// Starting a session needs a `pre_exec` hook that calls `setsid`, and
    /// any `pre_exec` hook makes the Rust standard library start the child
    /// with `fork` instead of `posix_spawn`. On macOS a forked child can
    /// abort before it runs `exec` (#676).
    Session,
    /// The child leads a new process group in the harness's session.
    ///
    /// The group is set with `CommandExt::process_group`, which the standard
    /// library passes to `posix_spawn` as `POSIX_SPAWN_SETPGROUP`, so it
    /// needs no `fork`. Other settings can still make the standard library
    /// use `fork`, such as a bare program name with a `PATH` that the command
    /// sets.
    ///
    /// The child keeps the harness's controlling terminal, and a signal that
    /// the terminal sends to the foreground group, such as `SIGINT` for
    /// Ctrl-C, does not reach it.
    Group,
}

/// Make `command` start in a process tree of its own, and kill that whole
/// tree when the spawned child is dropped.
///
/// On Unix the child leads a new session or a new process group, as
/// `leader` says. Dropping the child sends `SIGKILL` to the group, unless the
/// group has already been killed through the child (with [`terminate`],
/// `start_kill` or `kill`). So does waiting on the child, once it has exited
/// on its own and before it is reaped, so a background job it left behind is
/// killed too. A process that leaves the group escapes this. On Windows the
/// child runs in a job object, which is terminated when the child is dropped.
pub fn wrap(command: &mut CommandWrap, leader: Leader) {
    #[cfg(unix)]
    {
        match leader {
            Leader::Session => command.wrap(process_wrap::tokio::ProcessSession),
            Leader::Group => command.wrap(process_wrap::tokio::ProcessGroup::leader()),
        };
        command
            .wrap(process_wrap::tokio::KillOnDrop)
            .wrap(KillGroupOnDrop);
    }
    #[cfg(windows)]
    {
        let _ = leader;
        command
            .wrap(process_wrap::tokio::JobObject)
            .wrap(process_wrap::tokio::KillOnDrop);
    }
}

/// Wait until the program that was started has exited. Its background
/// processes can still be running.
///
/// Waiting on the wrapped child instead can take longer: on Windows a job
/// object's wait lasts until every process in the job has exited.
///
/// On Unix this does not reap the program, so that [`terminate`] can still
/// kill the rest of its tree safely: until it is reaped, no other process
/// group can get the ID of its group. Wait on the child after that to reap
/// it and to learn its status.
///
/// # Errors
///
/// If the program cannot be waited for.
pub async fn main_process_exited(child: &mut dyn ChildWrapper) -> io::Result<()> {
    #[cfg(unix)]
    if let Some(main) = process_id(child) {
        use tokio::signal::unix::{SignalKind, signal};

        // Listen before the first look, so that no exit is missed between
        // a look and the wait that follows it.
        let mut children = signal(SignalKind::child())?;
        while !has_exited(main, false)? {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the loop looks again whether a signal came or not. A harness that was started with `SIGCHLD` blocked never gets one"
            )]
            let _ = tokio::time::timeout(LOOK_AGAIN, children.recv()).await;
        }
        return Ok(());
    }
    // On Unix it has been reaped already, and its status is kept.
    main_process(child).wait().await.map(drop)
}

/// The process ID of the program that was started, unless `child` has been
/// waited for. The program leads its group, so this is the group's ID too.
#[cfg(unix)]
fn process_id(child: &dyn ChildWrapper) -> Option<rustix::process::Pid> {
    child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(rustix::process::Pid::from_raw)
}

/// The program that was started, under the wrappers that [`wrap`] added.
fn main_process(mut child: &mut dyn ChildWrapper) -> &mut dyn ChildWrapper {
    // Each wrapper returns the layer it wraps. The innermost child returns
    // itself, which is how `process_wrap` recognizes it too.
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

/// Stop a spawned tree: kill every process in it, after an optional grace
/// period.
///
/// With a nonzero `grace` on Unix, the whole tree is sent `SIGTERM` first,
/// and the main process gets up to `grace` to exit before every process that
/// is left is sent `SIGKILL`. With zero grace, and always on Windows, the
/// tree is killed at once. This does not reap the main process; wait on the
/// child to do that and to learn its status.
///
/// On macOS a process that starts during the kill can miss it, so there this
/// repeats the kill until no process that it may signal is left in the
/// tree. That takes a few milliseconds.
///
/// `SIGTERM` asks each process to end in its own way, so the tree is not
/// stopped first as it is before a kill. On macOS a shell can therefore see
/// its child end before its own `SIGTERM` arrives, and exit with 143.
///
/// # Errors
///
/// Returns the error from the final kill: for example, on macOS, when a
/// process of the tree is still running after about a second of kills. On Unix
/// it also fails, and signals nothing, once the main process has been reaped.
pub async fn terminate(child: &mut dyn ChildWrapper, grace: Duration) -> io::Result<()> {
    #[cfg(unix)]
    {
        if !grace.is_zero() && child.signal(SIGTERM).is_ok() {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "whether it exits, stays or cannot be waited for, the kill comes next"
            )]
            let _ = tokio::time::timeout(grace, main_process_exited(child)).await;
        }
        // The outermost layer that `wrap` adds. Its `start_kill` blocks.
        if let Some(tree) = (&mut *child as &mut dyn Any).downcast_mut::<GroupChild>() {
            return tree.kill_tree().await;
        }
    }
    #[cfg(not(unix))]
    let _ = grace;
    child.start_kill()
}

/// Kills the child's process group when the child is dropped.
///
/// `process_wrap`'s `KillOnDrop` relies on Tokio's `kill_on_drop`, which
/// kills only the group leader. This wraps the child so that dropping it
/// also signals the rest of the group.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
struct KillGroupOnDrop;

#[cfg(unix)]
impl process_wrap::tokio::CommandWrapper for KillGroupOnDrop {
    fn wrap_child(
        &mut self,
        child: Box<dyn ChildWrapper>,
        _core: &CommandWrap,
    ) -> io::Result<Box<dyn ChildWrapper>> {
        Ok(Box::new(GroupChild {
            guard: GroupGuard {
                group: process_id(child.as_ref()),
                begun: false,
            },
            inner: child,
        }))
    }
}

/// A child whose process group is killed when it is dropped.
#[cfg(unix)]
#[derive(Debug)]
struct GroupChild {
    // Declared first so it is dropped first: the group is signalled while the
    // leader, if nobody has waited for it, still holds the group's ID.
    guard: GroupGuard,
    inner: Box<dyn ChildWrapper>,
}

#[cfg(unix)]
impl GroupChild {
    /// The leader of the group, if it can still be waited for. Once it has
    /// been reaped, its ID, which is the group's, can belong to another
    /// process, so nothing may signal the group any more.
    fn leader(&self) -> io::Result<rustix::process::Pid> {
        process_id(self.inner.as_ref())
            .filter(|leader| has_exited(*leader, false).is_ok())
            .ok_or_else(|| rustix::io::Errno::SRCH.into())
    }

    /// Send the tree its first `SIGKILL`.
    fn kill_once(&mut self) -> io::Result<()> {
        use rustix::io::Errno;

        let leader = self.leader()?;
        if self.guard.group.is_some() && !self.guard.begun {
            begin_kill(leader);
            self.guard.begun = true;
        }
        match self.inner.start_kill() {
            // Every process has exited, and the leader has not been reaped.
            // macOS says `EPERM` about such a group, where Linux succeeds.
            Err(error)
                if cfg!(target_vendor = "apple")
                    && matches!(
                        Errno::from_io_error(&error),
                        Some(Errno::PERM | Errno::SRCH)
                    ) =>
            {
                Ok(())
            }
            result => result,
        }
    }

    /// Kill the tree as `start_kill` does, without blocking the thread.
    async fn kill_tree(&mut self) -> io::Result<()> {
        let killed = self.kill_once();
        let Some(group) = self.guard.group else {
            return killed;
        };
        // If this future is dropped here, dropping the child goes on.
        let finished = async {
            for pause in late_kills(group) {
                tokio::time::sleep(pause?).await;
            }
            Ok(())
        }
        .await;
        self.guard.group = None;
        finished.and(killed)
    }
}

/// Whether the main process may be reaped after `kill`, or the error that a
/// process of its tree is still running. Any other error is about the first
/// `SIGKILL`, which finds no one to signal if nothing is left.
#[cfg(unix)]
fn may_reap(kill: io::Result<()>) -> io::Result<()> {
    kill.or_else(|error| match error.kind() {
        io::ErrorKind::TimedOut => Err(error),
        _ => Ok(()),
    })
}

#[cfg(unix)]
impl ChildWrapper for GroupChild {
    fn inner(&self) -> &dyn ChildWrapper {
        self.inner.as_ref()
    }

    fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
        self.inner.as_mut()
    }

    fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
        let Self { mut guard, inner } = *self;
        guard.group = None;
        inner
    }

    fn start_kill(&mut self) -> io::Result<()> {
        let killed = self.kill_once();
        // Whatever comes of the kill, dropping the child does not signal the
        // group again. The leader can have been reaped by then, and its ID,
        // which is the group's, given to another process.
        match self.guard.group.take() {
            Some(group) => finish_kill(group).and(killed),
            None => killed,
        }
    }

    fn signal(&self, sig: i32) -> io::Result<()> {
        self.leader()?;
        self.inner.signal(sig)
    }

    /// Kills what is left of the tree before it reaps the main process, as
    /// `wait` does. This can block the thread, as `start_kill` does.
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if self.guard.group.is_some()
            && let Ok(leader) = self.leader()
        {
            if !has_exited(leader, false)? {
                return Ok(None);
            }
            may_reap(self.start_kill())?;
        }
        // Not through the layers between: that of `process_wrap` reaps the
        // main process without Tokio's knowledge, which would then still kill
        // its ID on drop.
        main_process(self.inner.as_mut()).try_wait()
    }

    /// Kills what is left of the tree before it reaps the main process. After
    /// that the ID of the group is no longer reserved.
    fn wait(&mut self) -> Pin<Box<dyn Future<Output = io::Result<ExitStatus>> + Send + '_>> {
        Box::pin(async {
            if self.guard.group.is_some() {
                main_process_exited(self.inner.as_mut()).await?;
                may_reap(self.kill_tree().await)?;
            }
            self.inner.wait().await
        })
    }

    fn kill(&mut self) -> Box<dyn Future<Output = io::Result<()>> + Send + '_> {
        Box::new(async {
            self.kill_tree().await?;
            self.wait().await.map(drop)
        })
    }
}

/// Kills a process group when dropped.
#[cfg(unix)]
#[derive(Debug)]
struct GroupGuard {
    /// The group, until a kill of it has come to its end.
    group: Option<rustix::process::Pid>,
    /// Whether the group has been sent its first `SIGKILL`.
    begun: bool,
}

#[cfg(unix)]
impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(group) = self.group.take()
            // Otherwise the ID can belong to another group by now. The child
            // reaps its leader only after the kill, but its inner layers can
            // be reached and waited for too.
            && has_exited(group, false).is_ok()
        {
            if !self.begun {
                kill_group(group);
            }
            #[expect(
                clippy::let_underscore_must_use,
                reason = "there is no one to report a failure to"
            )]
            let _ = finish_kill(group);
        }
    }
}

/// Start to kill `group`: stop every process in it and, on macOS, send
/// `SIGKILL` to its leader if launchd is in the same session. The caller
/// sends `SIGKILL` to the group next. Returns whether the leader was sent
/// `SIGKILL` here.
///
/// On macOS a process can otherwise see another one die before its own
/// `SIGKILL` arrives, and act on it: a shell exits with 137 instead of being
/// killed, or runs the next command of its script (#863). XNU lists the
/// group's members, the newest first, and then signals them one after another
/// without holding the group's lock (`pgrp_iterate` in
/// `bsd/kern/kern_proc.c`). A stopped process does nothing until it is killed.
///
/// Stopping them has a price. When a group becomes orphaned while a member is
/// stopped, the kernel sends `SIGHUP` and `SIGCONT` to every member. XNU
/// counts the members whose parent is in another group of the same session,
/// which is the leader alone. It subtracts a member that exits by looking at
/// its parent at that time (`fixjobc`). If the parent died first, that is
/// launchd. So where launchd is in the session, a member that was never
/// counted is subtracted, and the group is orphaned although its leader still
/// waits for its `SIGKILL`. The leader then ends by `SIGHUP` (#1446). Killed
/// first, while the others are stopped, it has normally taken its `SIGKILL`
/// before one of them can exit.
///
/// The leader's own exit orphans the group too, unless it has a session of
/// its own. The others normally have their `SIGKILL` by that time. One that
/// does not have it yet ends by the `SIGHUP`, without running again. But if
/// it ignores, handles or blocks `SIGHUP`, it runs until its `SIGKILL`
/// arrives. So the leader is killed first only where launchd is in the
/// session. Elsewhere the group's kill reaches the leader, its oldest member,
/// last, and nothing is stopped any more when it exits.
///
/// Linux signals the whole group under one lock, so there the stop makes no
/// difference.
#[cfg(unix)]
pub(crate) fn begin_kill(group: rustix::process::Pid) -> bool {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "the kill that follows meets the same failure, such as an empty group, and its caller decides what to do about it"
    )]
    let _ = rustix::process::kill_process_group(group, rustix::process::Signal::STOP);
    cfg!(target_vendor = "apple") && in_launchds_session(group) && kill_leader(group)
}

/// Whether `leader` is in launchd's session. In the macOS CI job it is. In a
/// terminal it is not, because the terminal starts a session of its own.
#[cfg(unix)]
fn in_launchds_session(leader: rustix::process::Pid) -> bool {
    // launchd is process 1 and leads its session, so the session has the same
    // ID. Asking fails for a leader that has exited, which needs no kill.
    rustix::process::getsid(Some(leader)) == Ok(rustix::process::Pid::INIT)
}

/// Send `SIGKILL` to the leader of `group`, and to no other process, if it is
/// still running. Returns whether it was sent.
#[cfg(unix)]
fn kill_leader(group: rustix::process::Pid) -> bool {
    // Once the leader has been reaped, its ID can belong to another process.
    // It is then no longer a child of this process, so asking for its state
    // fails. That and a failed kill leave the leader to the group's kill.
    matches!(has_exited(group, false), Ok(false))
        && rustix::process::kill_process(group, rustix::process::Signal::KILL).is_ok()
}

/// Begin to kill `group`, then send it its first `SIGKILL`. The caller calls
/// [`finish_kill`] next. A group that is already gone, or any other failure,
/// is ignored: a drop or a shutdown has no one to report it to.
#[cfg(unix)]
pub(crate) fn kill_group(group: rustix::process::Pid) {
    begin_kill(group);
    #[expect(
        clippy::let_underscore_must_use,
        reason = "a group that is already gone is no failure, and a drop or a shutdown has no one to report another one to"
    )]
    let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
}

/// How long the kill of a group is repeated, not counting the kills
/// themselves. A killed process is normally gone within milliseconds. The
/// bound is for one that cannot be killed, for example because it waits for a
/// file system that does not respond or runs as another user.
#[cfg(unix)]
const KILL_LIMIT: Duration = Duration::from_secs(1);

/// The first pause between two kills of a group. Each is twice as long as the
/// one before, up to [`MAX_KILL_PAUSE`].
#[cfg(unix)]
const FIRST_KILL_PAUSE: Duration = Duration::from_micros(250);

/// The longest pause between two kills of a group.
#[cfg(unix)]
const MAX_KILL_PAUSE: Duration = Duration::from_millis(10);

/// Finish the kill of `group`, which has been sent its first `SIGKILL`: repeat
/// it as [`late_kills`] says. This blocks the thread for the pauses.
///
/// # Errors
///
/// If a process of the group is still running at the end.
#[cfg(unix)]
pub(crate) fn finish_kill(group: rustix::process::Pid) -> io::Result<()> {
    for pause in late_kills(group) {
        std::thread::sleep(pause?);
    }
    Ok(())
}

/// Repeat the kill of `group` on macOS until no process is left in it that
/// can still run. Yields how long to wait before the next repeat, or an error
/// if there have been enough of them.
///
/// XNU lists a group's members and then signals those (see [`begin_kill`]). A
/// process that starts after the list was made gets no signal, and outlives
/// the tree (#1430). It can start even after its parent has been sent
/// `SIGKILL`, because a `fork` that is under way goes on to its end.
///
/// Linux needs no repeat. It signals the whole group under a lock that a
/// `fork` takes to add its child, and a `fork` fails once its caller has a
/// signal to handle.
#[cfg(unix)]
fn late_kills(group: rustix::process::Pid) -> impl Iterator<Item = io::Result<Duration>> {
    repeat_kill(move || {
        if cfg!(target_vendor = "apple") {
            kill_again(group)
        } else {
            Found::Over
        }
    })
}

/// What one more kill of a group found.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Found {
    /// A process that can still run.
    Someone,
    /// No process that it may signal.
    Nobody,
    /// The group is not signalled any more.
    Over,
}

/// Call `kill_again` until it finds nobody twice in a row. Yields how long to
/// wait before the next call, or an error once the pauses add up to
/// [`KILL_LIMIT`].
///
/// Once is not enough. If the last process on the kernel's list starts another
/// one and exits before its turn comes, the kill finds nobody and misses the
/// new process, which is on the next list.
#[cfg(unix)]
fn repeat_kill(
    mut kill_again: impl FnMut() -> Found,
) -> impl Iterator<Item = io::Result<Duration>> {
    let mut pause = FIRST_KILL_PAUSE;
    let mut waited = Duration::ZERO;
    let mut before = Found::Someone;
    std::iter::from_fn(move || {
        let found = kill_again();
        if found == Found::Over || (found, before) == (Found::Nobody, Found::Nobody) {
            return None;
        }
        before = found;
        if waited >= KILL_LIMIT {
            return Some(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "a process of the killed tree is still running",
            )));
        }
        let next = pause;
        waited += next;
        pause = (pause * 2).min(MAX_KILL_PAUSE);
        Some(Ok(next))
    })
}

/// Kill `group` once more.
///
/// XNU's `killpg` finds only processes that have not begun to exit, and fails
/// if it finds none that it may signal. So it does not notice a process that
/// runs as another user.
#[cfg(unix)]
fn kill_again(group: rustix::process::Pid) -> Found {
    use rustix::process::{Signal, kill_process_group};

    match has_exited(group, false) {
        // The leader has been reaped. The system can now give the group's ID
        // to another group, so leave it alone.
        Err(_) => Found::Over,
        // Do not stop the leader again before it has taken its `SIGKILL`. It
        // could then end by `SIGHUP`, as in `begin_kill`. Until it has
        // exited, it can also still be starting a process.
        Ok(false) => {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the caller tries again until the leader has exited, and gives up with an error"
            )]
            let _ = kill_process_group(group, Signal::KILL);
            Found::Someone
        }
        // The leader's exit has orphaned the group, so stopping a process
        // brings no `SIGHUP` any more.
        Ok(true) => {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the kill below meets the same failure, and decides"
            )]
            let _ = kill_process_group(group, Signal::STOP);
            match kill_process_group(group, Signal::KILL) {
                Ok(()) => Found::Someone,
                Err(_) => Found::Nobody,
            }
        }
    }
}

/// Whether `child`, a child of this process, has exited. With `block` this
/// waits until it has, though on macOS it can also return `false` early,
/// while `child` is stopped.
///
/// It does not reap `child`, which keeps its ID, and that of the process
/// group it leads, from being reused.
///
/// # Errors
///
/// If `child` is not a child of this process, or has been reaped.
#[cfg(unix)]
pub(crate) fn has_exited(child: rustix::process::Pid, block: bool) -> io::Result<bool> {
    use rustix::process::{WaitId, WaitIdOptions, waitid};

    let mut options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
    options.set(WaitIdOptions::NOHANG, !block);
    let status = rustix::io::retry_on_intr(|| waitid(WaitId::Pid(child), options))?;
    // Go's `os` package found that Darwin's `waitid` also returns for a
    // stopped process, although only an exit was asked for
    // (https://go.dev/issue/19314), so check what happened.
    Ok(status.is_some_and(|status| status.exited() || status.killed() || status.dumped()))
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Child, Command};

    use process_wrap::tokio::{KillOnDrop, ProcessGroup};
    use rustix::io::Errno;
    use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, getsid, kill_process, waitid};

    use super::*;

    #[expect(
        clippy::disallowed_methods,
        reason = "the tests need a bare child that leads a group, as `wrap` and `run` start one"
    )]
    fn leader() -> (Child, Pid) {
        let child = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("spawn");
        let leader = Pid::from_child(&child);
        (child, leader)
    }

    fn wait_for_stop(leader: Pid) {
        waitid(WaitId::Pid(leader), WaitIdOptions::STOPPED).expect("wait for the stop");
    }

    #[test]
    fn only_a_running_leader_is_killed_ahead_of_its_group() {
        let (mut child, leader) = leader();
        // `begin_kill` stops the leader before it kills it.
        kill_process(leader, Signal::STOP).expect("stop");
        wait_for_stop(leader);
        assert!(kill_leader(leader), "a stopped leader is still running");

        while !has_exited(leader, true).expect("wait for the exit") {}
        assert!(!kill_leader(leader), "it has exited");
        assert_eq!(child.wait().expect("reap").signal(), Some(9));
        assert!(!kill_leader(leader), "its ID can belong to another process");
    }

    /// The macOS CI job is in launchd's session, so it covers the first case.
    #[test]
    fn the_leader_is_killed_first_only_on_macos_in_launchds_session() {
        let killed_first = cfg!(target_vendor = "apple") && getsid(None) == Ok(Pid::INIT);
        let (mut child, leader) = leader();
        assert_eq!(begin_kill(leader), killed_first);
        if !killed_first {
            // It is stopped, and waits for the kill of its group.
            wait_for_stop(leader);
            kill_process(leader, Signal::KILL).expect("kill");
        }
        assert_eq!(child.wait().expect("reap").signal(), Some(9));
    }

    /// `sh -c script` in a group of its own, and the ID of both.
    fn shell(script: &str) -> (Box<dyn ChildWrapper>, Pid) {
        let mut command = CommandWrap::with_new("/bin/sh", |command| {
            command.args(["-c", script]);
        });
        let child = command
            .wrap(ProcessGroup::leader())
            .wrap(KillOnDrop)
            .spawn()
            .expect("spawn");
        let id = child.id().expect("a running child");
        let leader = Pid::from_raw(i32::try_from(id).expect("a process ID")).expect("nonzero");
        (child, leader)
    }

    #[tokio::test]
    async fn the_main_process_is_the_program_that_was_started() {
        let (mut child, leader) = shell("exec sleep 30");
        let main = main_process(child.as_mut());
        assert_eq!(main.id(), Some(leader.as_raw_pid().unsigned_abs()));
        // The innermost layer is the one that returns itself.
        let address = std::ptr::from_mut(main).cast::<()>();
        assert!(std::ptr::eq(
            address,
            std::ptr::from_mut(main.inner_mut()).cast::<()>()
        ));
    }

    #[tokio::test]
    async fn waiting_for_the_main_process_leaves_it_to_be_reaped() {
        let (mut child, leader) = shell("sleep 0.1; exit 3");
        main_process_exited(child.as_mut()).await.expect("wait");
        // It still holds its ID. A reaped process would be an error here.
        assert!(has_exited(leader, false).expect("still a child"));
        main_process_exited(child.as_mut()).await.expect("again");
        assert_eq!(child.wait().await.expect("reap").code(), Some(3));
        main_process_exited(child.as_mut()).await.expect("reaped");
    }

    /// A child whose kill fails as it does on macOS once every process of its
    /// group has exited.
    #[derive(Debug)]
    struct NobodyLeft(Box<dyn ChildWrapper>);

    impl ChildWrapper for NobodyLeft {
        fn inner(&self) -> &dyn ChildWrapper {
            self.0.as_ref()
        }

        fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
            self.0.as_mut()
        }

        fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
            self.0
        }

        fn start_kill(&mut self) -> io::Result<()> {
            Err(Errno::PERM.into())
        }
    }

    #[tokio::test]
    async fn a_killed_tree_is_not_signalled_again_when_it_is_dropped() {
        for waits in [false, true] {
            let (inner, leader) = shell("exec sleep 30");
            let mut tree = GroupChild {
                guard: GroupGuard {
                    group: Some(leader),
                    begun: false,
                },
                inner: Box::new(NobodyLeft(inner)),
            };
            // The leader is about to be reaped, and its ID to be free.
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the inner child fails on purpose, and the test looks at the guard"
            )]
            let _ = if waits {
                tree.kill_tree().await
            } else {
                tree.start_kill()
            };
            assert_eq!(tree.guard.group, None, "waits: {waits}");
        }
    }

    #[test]
    fn a_kill_is_repeated_until_it_finds_nobody_twice_in_a_row() {
        use Found::{Nobody, Over, Someone};
        for (finds, pauses) in [
            (&[Someone, Someone, Nobody, Nobody][..], &[1, 2, 4][..]),
            // The second one starts while the first kill finds nobody.
            (&[Nobody, Someone, Nobody, Nobody], &[1, 2, 4]),
            (&[Nobody, Nobody], &[1]),
            (&[Someone, Over], &[1]),
            (&[Over], &[]),
        ] {
            let mut left = finds.iter();
            let waited: Vec<_> = repeat_kill(|| *left.next().expect("another kill"))
                .map(|pause| pause.expect("within the limit"))
                .collect();
            let pauses: Vec<_> = pauses.iter().map(|&n| FIRST_KILL_PAUSE * n).collect();
            assert_eq!(waited, pauses, "{finds:?}");
            assert_eq!(left.len(), 0, "{finds:?}");
        }
    }

    #[test]
    fn a_kill_that_leaves_a_process_running_is_an_error_in_the_end() {
        let mut waited = Duration::ZERO;
        let error = repeat_kill(|| Found::Someone)
            .find_map(|pause| pause.map(|pause| waited += pause).err())
            .expect("the kills end");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(
            (KILL_LIMIT..KILL_LIMIT + MAX_KILL_PAUSE).contains(&waited),
            "{waited:?}"
        );
    }
}
