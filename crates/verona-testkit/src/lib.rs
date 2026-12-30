//! Scripted model, replay, golden helpers, scenarios.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

pub mod cassette;
pub mod checkout;
pub mod env;
#[cfg(unix)]
pub mod executable;
pub mod golden;
pub mod redirect;
pub mod scripted;
pub mod simulation;
pub mod socks;
