//! The engine: loop, scheduler, scope tools, API.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

pub mod api;
pub mod budgets;
pub mod capabilities;
pub mod checkpoints;
pub mod checks;
mod commands;
mod compaction;
pub mod controls;
pub mod decisions;
pub mod diagnostics;
mod hooks;
mod inputs;
pub mod interrupt;
pub mod r#loop;
pub mod prepare;
mod questions;
mod recovery;
pub mod retry;
pub mod roles;
pub mod scheduler;
pub mod scope_tools;
pub mod session;
pub mod stream;
pub mod structured;
