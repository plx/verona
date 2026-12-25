//! Logging, spans, OpenTelemetry, usage.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.
//!
//! - [`init`](mod@init) sets up the tracing subscriber: human or JSON output on stderr,
//!   an optional file sink, levels from flags and the environment, content
//!   kept out by default, and a redaction hook for secrets (#74).
//! - [`span`](mod@span) opens the session, attempt, invocation, and operation spans and
//!   documents their names and fields (#74).
//! - [`export`] projects committed live work to local tracing and opt-in
//!   OpenTelemetry spans (#631, #263).

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

pub mod export;
pub mod init;
pub mod span;
pub mod usage;

pub use init::{LogConfig, init};
