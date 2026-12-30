//! Read, edit, write, glob, list, grep.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

pub mod detect;
pub mod documents;
pub mod edit;
pub mod glob;
pub mod grep;
pub mod ignore;
pub mod image;
pub mod list;
pub mod read;
pub mod state;
mod structural;
pub mod text;
pub mod visibility;
pub mod watch;
pub mod write;
