//! Token estimation.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

pub mod cache;
pub mod ctok;
pub mod endpoint;
pub mod estimator;
pub mod heuristic;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;
pub mod tiktoken;
