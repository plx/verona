//! Tree-sitter and command parsing.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

pub mod outline;
#[cfg(feature = "bash")]
pub mod shell;
#[cfg(feature = "structural")]
pub mod structural;
