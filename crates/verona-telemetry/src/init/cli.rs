//! Development disclosure for a single CLI run on stderr (#1064).

use std::io::{self, IsTerminal};
use std::sync::Arc;

use verona_types::LOG_PRIVATE_ENV_VAR;

use super::{InitError, LogConfig, LogFormat, SecretList, init, init_strict};

const WARNING: &str = "Private logging is enabled. All observers can see private values.";

/// Install the standalone CLI's stderr subscriber and process privacy.
/// This entry point takes neither an arbitrary writer nor a custom line hook.
/// Services, file logging and library hosts must use strict privacy instead.
///
/// Use only in a standalone CLI before any other work can log. Runtime
/// threads that have had no work yet do no harm (#1181). Any prior
/// default dispatcher, even a temporary one, rules out disclosure. Every
/// observer must be trusted. The CLI must write the fixed warning to
/// stderr even under quiet filters, returning any failure to this function.
///
/// # Errors
/// A prior installation, invalid filter, subscriber or warning failure
/// prevents a new disclosure policy from taking effect.
#[doc(hidden)]
pub fn init_cli_stderr(
    filter: Option<String>,
    format: LogFormat,
    secrets: Arc<SecretList>,
    warn: impl FnOnce(&'static str) -> io::Result<()>,
) -> Result<(), InitError> {
    let config = stderr_config(filter, format, secrets);
    install(&config, io::stderr().is_terminal(), warn)
}

fn stderr_config(filter: Option<String>, format: LogFormat, secrets: Arc<SecretList>) -> LogConfig {
    LogConfig {
        filter,
        stderr: Some(format),
        redactor: Some(secrets),
        ..LogConfig::default()
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "telemetry alone reads the private logging opt-in during CLI startup"
)]
fn install(
    config: &LogConfig,
    terminal: bool,
    warn: impl FnOnce(&'static str) -> io::Result<()>,
) -> Result<(), InitError> {
    // Checking this thread's current dispatcher misses other threads and
    // nested tracing callbacks. Require a fresh process before installing.
    if !terminal
        || config.file.is_some()
        || config.stderr.is_none()
        || tracing::dispatcher::has_been_set()
    {
        return init_strict(config);
    }
    verona_log::__private::install_for_cli(
        || std::env::var_os(LOG_PRIVATE_ENV_VAR),
        || init(config),
        || warn(WARNING).map_err(InitError::Warning),
    )
}

#[cfg(test)]
mod tests;
