//! Process trees: spawn, kill the tree, run to a deadline.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows. It depends on
//! nothing in the workspace, so crates below `verona-exec`, such as
//! `verona-credentials`, can share it.
//!
//! A child started here runs in a process tree of its own: on Unix it leads
//! a new process group (or a new session), and on Windows it runs in a job
//! object. Killing the tree kills every process in it that has not left it,
//! so a helper that the child started does not outlive it.
//!
//! - [`wrap`] makes a Tokio command start in its own tree, which is killed
//!   when the spawned child is dropped. [`Leader`] chooses between a session
//!   and a process group on Unix.
//! - [`terminate`] stops a spawned tree, with an optional grace period after
//!   `SIGTERM`, and [`main_process_exited`] waits for the program that was
//!   started, and for it alone, without reaping it.
//! - [`run`] runs a [`std::process::Command`] to completion or a timeout on
//!   the calling thread, without an async runtime, and returns its output
//!   once the tree is gone. [`stop_runs`] kills every command that `run` is
//!   running and refuses to start more, for a harness that is stopping.
//!
//! # A host that ignores `SIGCHLD`
//!
//! On Unix a program that ignores `SIGCHLD` passes that on to the program it
//! becomes or starts. So a host can ignore the signal because its launcher
//! does. If the signal is ignored when a command ends, its exit status can be
//! lost. [`run`], [`main_process_exited`] and a wait on a wrapped child can
//! then fail with "No child processes", although the command ran:
//!
//! - On Linux this happens whether the host or its launcher chose to ignore
//!   the signal.
//! - On macOS it happens only if the host itself did. A host that has the
//!   setting from its launcher still gets the status.
//!
//! On both systems the commands inherit the setting. On Linux they can then
//! fail to wait for children of their own.
//!
//! If the status of a command is lost, its background processes are not killed
//! when it ends, because the ID of its process group is no longer reserved for
//! it. On macOS, [`run`] without a timeout may then also return late. This was
//! seen in a script, not in this crate: it ignored the signal itself, waited for
//! one child and got the error only when its other child had ended too.
//!
//! A host that can be in this state handles the signal before it starts its
//! first command. Its handling of signals is its own, so this crate does not
//! do that for it. One call on its Tokio runtime is enough, because Tokio
//! keeps its handler after the listener is dropped:
//!
//! ```
//! # #[cfg(unix)]
//! # async fn start() -> std::io::Result<()> {
//! use tokio::signal::unix::{SignalKind, signal};
//!
//! drop(signal(SignalKind::child())?);
//! # Ok(())
//! # }
//! ```
//!
//! The commands then start with the default action. The `verona` binary does
//! this when it builds its runtime. [`main_process_exited`] makes the same
//! call, but only once a command is running, which can be too late for that one.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

mod blocking;
mod running;
mod tree;

pub use blocking::{RunError, run};
#[doc(no_inline)]
pub use process_wrap::tokio::{ChildWrapper, CommandWrap};
pub use running::stop_runs;
pub use tree::{Leader, main_process_exited, terminate, wrap};
