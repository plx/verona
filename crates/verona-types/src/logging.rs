//! Shared logging vocabulary (#1044, #1062).
//!
//! # Rules
//!
//! Configuration reserves the filter name. Only telemetry reads its value.
//! Reserve the content target for the explicit raw-content path in telemetry.

/// The target of every event that carries raw content.
pub const CONTENT_TARGET: &str = "verona::content";

/// The environment variable read for filter directives.
pub const LOG_ENV_VAR: &str = "VERONA_LOG";
