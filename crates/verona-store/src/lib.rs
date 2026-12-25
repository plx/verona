//! Journal, object store, projections, sessions.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.
//!
//! # Blocking
//!
//! This crate is synchronous, and its calls block. An append commits to
//! disk and can wait for the busy timeout while another process holds a
//! database's write lock. A read can replay a whole session. Async callers
//! run these calls on a blocking thread, from `tokio::task::spawn_blocking`
//! or a dedicated thread, and never inline on an async task. A waiting
//! `File::lock` or `File::lock_shared` runs only on a blocking thread. A
//! `try_lock` that fails at once, such as
//! [`try_session_writer`](layout::ProjectStore::try_session_writer), is for
//! leases, where waiting would be wrong.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

pub mod bundle;
pub mod catalog;
pub mod journal;
pub mod layout;
pub mod objects;
pub mod projections;
pub mod schema;
pub mod search;
pub mod sessions;
