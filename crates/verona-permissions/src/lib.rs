//! Rules, modes, approvals, path protection, trust.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

pub mod approval;
pub mod claude;
pub mod domain;
pub mod matcher;
pub mod paths;
pub mod provenance;
pub mod remember;
pub mod rule;
pub mod section;
pub mod trust;
