//! LSP manager and tools.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

pub mod client;
pub mod diagnostics;
pub mod manager;
mod position;
pub mod registry;
pub mod source;
pub mod symbols;
mod transport;
mod uri;

/// Protocol message types accepted by the client.
pub use lsp_types as protocol;
