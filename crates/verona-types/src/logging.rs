//! Shared logging vocabulary (#1044, #1062, #1064).
//!
//! # Rules
//!
//! Configuration reserves both environment names. Only telemetry reads their
//! values. Keep the disclosure request out of child environments.
//! Reserve the content target for the explicit raw-content path in telemetry.

/// The target of every event that carries raw content.
pub const CONTENT_TARGET: &str = "verona::content";

/// The environment variable read for filter directives.
pub const LOG_ENV_VAR: &str = "VERONA_LOG";

/// The environment variable requesting private log disclosure at startup.
pub const LOG_PRIVATE_ENV_VAR: &str = "VERONA_LOG_PRIVATE";

/// Does a host variable name refer to the startup disclosure request?
///
/// Unix names are exact. Windows environment lookups use OS-specific
/// uppercase tables. Conservatively reserve Unicode uppercase matches to
/// this ASCII name there, including dotless i. This rule is specific to
/// this one variable.
#[must_use]
pub fn is_log_private_env_var(name: &str) -> bool {
    if cfg!(windows) {
        name.chars()
            .flat_map(char::to_uppercase)
            .eq(LOG_PRIVATE_ENV_VAR.chars())
    } else {
        name == LOG_PRIVATE_ENV_VAR
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disclosure_names_follow_host_casing_without_matching_neighbors() {
        assert!(is_log_private_env_var(LOG_PRIVATE_ENV_VAR));
        for alias in [
            "verona_log_private",
            "VERONA_log_private",
            "VERONA_LOG_PR\u{131}VATE",
        ] {
            assert_eq!(is_log_private_env_var(alias), cfg!(windows), "{alias}");
        }
        for other in [
            LOG_ENV_VAR,
            "VERONA_LOG_PRIVATE_OTHER",
            "VERONA_LOG_PR\u{130}VATE",
        ] {
            assert!(!is_log_private_env_var(other), "{other}");
        }
    }
}
