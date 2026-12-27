//! Layered configuration and storage paths.
//!
//! Part of the Verona coding-agent harness. See `AGENTS.md` at the repository
//! root for the dependency-direction rule this crate follows.

pub mod boundary;
pub mod canonical;
pub mod env_snapshot;
pub mod escape;
pub mod ignore_files;
pub mod ignore_patterns;
pub mod layer;
pub mod load;
pub mod lock;
pub mod packages;
pub mod paths;
pub mod personal;
pub mod resources;
pub mod schema;
pub mod watch;
