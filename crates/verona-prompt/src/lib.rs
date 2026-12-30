//! Templates, system prompt, notices, attachments.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

pub mod attachments;
pub mod notices;
pub mod registry;
pub mod system;
pub mod template;
