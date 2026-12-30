//! LSP manager and tools.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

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
