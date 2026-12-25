//! Data model: ids, events, entry tree, scopes, reducer. No I/O.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

pub mod apply;
pub mod capability;
pub mod carry;
pub mod control;
pub mod cut;
pub mod entry;
pub mod epoch;
pub mod event;
pub mod fold;
pub mod handoff;
pub mod id;
pub mod invocation;
pub mod learned;
pub mod message;
pub mod operation;
pub mod outcome;
pub mod policy;
pub mod pressure;
pub mod proposal;
pub mod rebuild;
pub mod refs;
pub mod retry;
pub mod revision;
pub mod rewind;
pub mod scope;
pub mod session;
pub mod state;
#[cfg(test)]
pub(crate) mod testing;
pub mod transition;
pub mod tree;
pub mod unwind;
pub mod workspace;
