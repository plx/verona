//! Model limits, output spill, cache placement, compaction.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

pub mod accounting;
pub mod archive;
pub mod cache;
pub mod compaction;
pub mod spill;
pub mod tool_catalog;
pub mod tool_search;
