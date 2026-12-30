//! User-authored slash commands and named child agent definitions.
//!
//! [`command`] parses and renders a command as a scope template (#180).

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

pub mod agent;
pub mod claude;
pub mod command;
pub mod discover;
pub mod registry;
