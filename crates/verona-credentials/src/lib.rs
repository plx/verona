//! Secrets, key resolution, keychain, OAuth.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

pub mod environment;
pub mod keychain;
pub mod oauth;
pub mod resolve;
pub mod secret;
