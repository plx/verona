//! The log filter name shared by configuration and telemetry (#1044).
//!
//! # Rules
//!
//! Configuration reserves the name. Only telemetry reads the value.

/// The environment variable read for filter directives.
pub const LOG_ENV_VAR: &str = "VERONA_LOG";
