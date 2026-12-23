//! Provider interface, SSE, partial JSON, HTTP, retry.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

pub mod adapter;
pub mod error;
pub mod event;
pub mod http;
pub mod output_schema;
pub mod partial_json;
pub mod ratelimit;
pub mod request;
pub mod retry;
pub mod sse;
pub mod ws;
