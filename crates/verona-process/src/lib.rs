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
