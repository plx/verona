//! Owned by #751: Process trees for Tokio children: wrappers and kill.
//!
//! [`wrap`] chooses the `process_wrap` wrappers that put a child in a tree of
//! its own and kill that tree when the child is dropped. [`terminate`] stops
//! a spawned tree, and [`main_process`] reaches the program itself under the
//! wrappers.

use std::any::Any;
use std::io;
use std::time::Duration;

use process_wrap::tokio::{ChildWrapper, CommandWrap};

/// `SIGTERM`, which has this number on every Unix platform.
#[cfg(unix)]
const SIGTERM: i32 = 15;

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
/// `leader` says. Dropping the child sends `SIGKILL` to the group, including
/// after the child has exited on its own, so a background job it left
/// behind is killed too, unless the group has already been killed through
/// the child (with [`terminate`] or `start_kill`). A process that leaves the
/// group escapes this. On Windows the child runs in a job object, which is
/// terminated when the child is dropped.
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

/// The program that was started, under the wrappers that [`wrap`] added.
///
/// Waiting on it waits for that one process. Waiting on the wrapped child
/// can wait for more: on Windows a job object's wait lasts until every
/// process in the job has exited.
#[must_use]
pub fn main_process(mut child: &mut dyn ChildWrapper) -> &mut dyn ChildWrapper {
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
/// tree is killed at once. This does not wait for the main process after the
/// kill; wait on the child to reap it.
///
/// # Errors
///
/// Returns the error from the final kill, for example when every process in
/// the tree has already exited.
pub async fn terminate(child: &mut dyn ChildWrapper, grace: Duration) -> io::Result<()> {
    #[cfg(unix)]
    if !grace.is_zero() && child.signal(SIGTERM).is_ok() {
        let _ = tokio::time::timeout(grace, main_process(child).wait()).await;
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
        let group = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(rustix::process::Pid::from_raw);
        Ok(Box::new(GroupChild {
            guard: GroupGuard(group),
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
impl ChildWrapper for GroupChild {
    fn inner(&self) -> &dyn ChildWrapper {
        self.inner.as_ref()
    }

    fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
        self.inner.as_mut()
    }

    fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
        let Self { mut guard, inner } = *self;
        guard.0 = None;
        inner
    }

    fn start_kill(&mut self) -> io::Result<()> {
        let leader_killed = self.guard.0.is_some_and(begin_kill);
        let result = match self.inner.start_kill() {
            // The leader was the last process of its group and has exited
            // already. macOS reports a group of zombies as `EPERM`.
            Err(error)
                if leader_killed
                    && matches!(
                        rustix::io::Errno::from_io_error(&error),
                        Some(rustix::io::Errno::SRCH | rustix::io::Errno::PERM)
                    ) =>
            {
                Ok(())
            }
            result => result,
        };
        // The inner layer signals the whole group. Once the group has been
        // killed, or is already empty, nothing can rejoin it, so dropping the
        // child need not signal it again after its leader has been reaped.
        let killed = match &result {
            Ok(()) => true,
            Err(error) => error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()),
        };
        if killed {
            self.guard.0 = None;
        }
        result
    }
}

/// Kills a process group when dropped.
#[cfg(unix)]
#[derive(Debug)]
struct GroupGuard(Option<rustix::process::Pid>);

#[cfg(unix)]
impl Drop for GroupGuard {
    fn drop(&mut self) {
        if let Some(group) = self.0.take() {
            kill_group(group);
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
    // The kill that follows meets the same failure, such as an empty group,
    // and its caller decides what to do about it.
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

/// Begin to kill `group`, then send it `SIGKILL`. A group that is already
/// gone, or any other failure, is ignored: a drop or a shutdown has no one to
/// report it to.
#[cfg(unix)]
pub(crate) fn kill_group(group: rustix::process::Pid) {
    begin_kill(group);
    let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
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

    use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, getsid, kill_process, waitid};

    use super::{begin_kill, has_exited, kill_leader};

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
}
