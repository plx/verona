//! Execution environment, process manager, shell tools.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

pub mod env;
pub mod local;
#[cfg(unix)]
pub mod login;
pub mod output;
pub mod process;
pub mod shell_tool;
