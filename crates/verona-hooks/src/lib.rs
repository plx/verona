//! Host-registered lifecycle handlers and their recorded inputs and outcomes (#261).
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

#![warn(
    clippy::map_err_ignore,
    reason = "on in one crate after another until #791 turns it on for the workspace"
)]

pub mod command;
pub mod config;
mod error;
mod handler;
pub mod http;
mod verification;

pub use error::{
    HandlerError, HandlerKind, JsonError, JsonPosition, OutcomeError, RegisterError, SetupError,
};
pub use handler::{
    Event, FailurePolicy, Handler, HandlerName, HandlerNameError, Outcome, Point,
    RecordedHookRequest, Registry, Request, Stop,
};
pub use verification::VerifyUntilGreen;
