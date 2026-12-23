//! Anthropic Messages adapter.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

pub mod cache;
pub mod client;
pub mod cuts;
pub mod error;
pub mod lower;
pub mod stream;
pub mod wire;
