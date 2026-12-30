//! Owned by #73: CLI skeleton.
//! The `verona` command-line binary.
//!
//! The `verona` binary: run, inspect, doctor.
//!
//! [`args`] declares the command surface. [`inspect`] reads stored sessions.
//! [`runtime`] builds the one Tokio runtime a command may use.
//!
//! # Exit codes
//!
//! | Code | Meaning |
//! | --- | --- |
//! | 0 | Success. Also used for `--help` and `--version`. |
//! | 1 | The command ran and failed. |
//! | 2 | Usage error: the arguments did not parse. |
//! | 3 | Reserved for unimplemented commands. |
//! | 130 | Interrupted, for example by Ctrl-C. |
//!
//! The table is also printed at the end of `verona --help`, from
//! [`EXIT_CODES_HELP`]. Keep the two in step with [`Exit`].

mod args;
mod commands;
mod config;
mod credentials;
mod decision_eval;
mod decision_import;
mod doctor;
mod inspect;
mod models;
mod output;
mod run;
mod runtime;
mod serve;
mod sessions;
mod settings;
mod skills;
mod trust;
mod tui;
mod usage;

use std::{process::ExitCode, time::Duration};

use clap::Parser;
use verona_types::escape::Escaped;

use crate::{args::Cli, output::Output};

/// The exit-code table, as shown at the end of `verona --help`.
pub(crate) const EXIT_CODES_HELP: &str = "\
Exit codes:
  0    Success, including --help and --version
  1    The command ran and failed
  2    Usage error: the arguments did not parse
  3    Reserved for unimplemented commands
  130  Interrupted, for example by Ctrl-C";

/// The process exit codes `verona` uses. See the table in the crate docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    /// The command succeeded.
    Success,
    /// The command ran and failed.
    Failure,
    /// The arguments did not parse.
    Usage,
    /// The run was interrupted, for example by Ctrl-C.
    Interrupted,
}

impl Exit {
    /// The numeric exit code.
    pub(crate) fn code(self) -> u8 {
        match self {
            Self::Success => 0,
            Self::Failure => 1,
            Self::Usage => 2,
            Self::Interrupted => 130,
        }
    }
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        ExitCode::from(exit.code())
    }
}

/// Parses the arguments and runs the chosen command.
///
/// Help, version, and usage errors are printed by clap. Help and version exit
/// with [`Exit::Success`] and usage errors with [`Exit::Usage`].
fn dispatch<I, T>(args: I) -> Exit
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(err) => {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "this fails only if stdout or stderr is closed, and then there is nowhere left to report it"
            )]
            let _ = err.print();
            return if err.use_stderr() {
                Exit::Usage
            } else {
                Exit::Success
            };
        }
    };
    let mut out = Output::new(std::io::stdout());
    let result = match &cli.command {
        args::Command::Run(args) => run::run(args, &cli.logging),
        args::Command::Tui(args) => tui::run(args, &cli.logging),
        args::Command::Serve(args) => serve::run(args, &cli.logging),
        args::Command::Trust(args) => trust::run(args, &mut out).map(|()| Exit::Success),
        args::Command::Sessions(args) => sessions::run(args, &cli.logging),
        args::Command::Credentials(args) => {
            credentials::run(args, &mut out).map(|()| Exit::Success)
        }
        args::Command::Commands(args) => commands::run(args, &mut out).map(|()| Exit::Success),
        args::Command::DecisionEval(args) => decision_eval::run(args, &mut out),
        args::Command::DecisionImport(args) => {
            decision_import::run(args, &mut out).map(|()| Exit::Success)
        }
        args::Command::Inspect(args) => inspect::run(args, &mut out).map(|()| Exit::Success),
        args::Command::Usage(args) => usage::run(args, &mut out).map(|()| Exit::Success),
        args::Command::Config(args) => config::run(args, &mut out),
        args::Command::Models(args) => models::run(args, out),
        args::Command::Doctor(args) => doctor::run(args, out),
    };
    result.unwrap_or_else(|error| {
        // The error can quote a file from an untrusted checkout.
        let error = Escaped::block(format!("{error:#}"));
        output::tell(cli.command.name(), error);
        Exit::Failure
    })
}

/// The longest that the end of the process waits for a log line in progress.
/// A line takes far less, unless nobody reads the pipe that it goes to.
const LOG_GRACE: Duration = Duration::from_secs(1);

fn main() -> ExitCode {
    let exit = dispatch(std::env::args_os());
    // `runtime::serve` leaves threads behind that can still log, and exiting
    // while one writes a line can cut the line (#1538).
    verona_telemetry::init::finish(LOG_GRACE);
    exit.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use verona_telemetry::init::{FileSink, LogConfig};

    /// Runs again in a process of its own, because a log ends only once.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test reruns itself, with the path of the log in a private variable"
    )]
    fn the_log_ends_before_the_process_does() {
        const LOG: &str = "VERONA_TEST_LAST_LINE";
        if let Some(path) = std::env::var_os(LOG) {
            verona_telemetry::init(&LogConfig {
                filter: Some("info".into()),
                stderr: None,
                file: Some(FileSink::json(path)),
                ..LogConfig::default()
            })
            .unwrap();
            verona_log::info!("before the end");
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the arguments of the test runner are a usage error here"
            )]
            let _ = main();
            verona_log::info!("after the end");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("events.jsonl");
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(LOG, &log)
            .output()
            .unwrap();
        assert!(child.status.success(), "{child:?}");
        let log = std::fs::read_to_string(log).unwrap();
        let events: Vec<serde_json::Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.len(), 1, "{log}");
        assert_eq!(events[0]["fields"]["message"], "before the end");
    }

    #[test]
    fn exit_codes_match_the_table() {
        let table = [
            (Exit::Success, 0),
            (Exit::Failure, 1),
            (Exit::Usage, 2),
            (Exit::Interrupted, 130),
        ];
        for (exit, code) in table {
            assert_eq!(exit.code(), code, "{exit:?}");
            let row = format!("\n  {code:<4} ");
            assert!(
                EXIT_CODES_HELP.contains(&row),
                "help table is missing code {code}"
            );
        }
        assert!(EXIT_CODES_HELP.contains("  3    Reserved for unimplemented commands"));
        assert_eq!(EXIT_CODES_HELP.lines().count(), table.len() + 2);
    }
}
