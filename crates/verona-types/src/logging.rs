//! Shared logging vocabulary (#1044, #1062, #1064).
//!
//! # Rules
//!
//! Configuration reserves both environment names. Only telemetry reads their
//! values. Keep the disclosure request out of child environments.
//! Reserve the content target for the explicit raw-content path in telemetry.

use std::ffi::OsStr;

/// The target of every event that carries raw content.
pub const CONTENT_TARGET: &str = "verona::content";

/// The environment variable read for filter directives.
pub const LOG_ENV_VAR: &str = "VERONA_LOG";

/// The environment variable requesting private log disclosure at startup.
pub const LOG_PRIVATE_ENV_VAR: &str = "VERONA_LOG_PRIVATE";

/// Does a host variable name refer to the startup disclosure request?
///
/// Inspect the name before the first `=`. A malformed override can
/// otherwise become an assignment to the reserved name in a child, and
/// a host lookup can treat the same prefix as its name. Unix names are
/// exact. Windows environment lookups use OS-specific
/// uppercase tables. Conservatively reserve Unicode uppercase matches to
/// this ASCII name there, including dotless i. This rule is specific to
/// this one variable.
#[must_use]
pub fn is_log_private_env_var(name: impl AsRef<OsStr>) -> bool {
    let name = name
        .as_ref()
        .as_encoded_bytes()
        .split(|&b| b == b'=')
        .next()
        .unwrap_or_default();
    if cfg!(windows) {
        let Ok(name) = std::str::from_utf8(name) else {
            return false;
        };
        name.chars()
            .flat_map(char::to_uppercase)
            .eq(LOG_PRIVATE_ENV_VAR.chars())
    } else {
        name == LOG_PRIVATE_ENV_VAR.as_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disclosure_names_follow_host_casing_without_matching_neighbors() {
        assert!(is_log_private_env_var(LOG_PRIVATE_ENV_VAR));
        assert!(is_log_private_env_var(format!(
            "{LOG_PRIVATE_ENV_VAR}=alias"
        )));
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let mut bytes = LOG_PRIVATE_ENV_VAR.as_bytes().to_vec();
            bytes.extend([b'=', 0xff]);
            assert!(is_log_private_env_var(OsStr::from_bytes(&bytes)));
        }
        for alias in [
            "verona_log_private",
            "VERONA_log_private",
            "verona_log_private=alias",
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
