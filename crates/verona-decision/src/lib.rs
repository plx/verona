//! Decision model types and backends.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

#[cfg(test)]
mod admission;
pub mod answer;
pub mod backend;
pub mod eval;
pub mod jev;
pub mod local;
pub mod mode;
pub mod question;
pub mod rules;
pub mod subq;
mod system_one;
