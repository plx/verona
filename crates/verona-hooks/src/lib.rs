//! Host-registered lifecycle handlers and their recorded inputs and outcomes (#261).
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

pub mod command;
mod handler;

pub use handler::{Event, Handler, Outcome, Point, Registry, Request, Stop};
