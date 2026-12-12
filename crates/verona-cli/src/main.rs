//! Owned by #73: CLI skeleton.
//! The `verona` command-line binary.
//!
//! The `verona` binary: run, inspect, doctor.
//!
//! [`args`] declares the command surface. [`inspect`] reads stored sessions.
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
mod run;
mod serve;
mod sessions;
mod settings;
mod skills;
mod trust;
mod usage;

use std::process::ExitCode;

use clap::Parser;

use crate::args::Cli;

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
            // Printing can only fail if stdout or stderr is closed, and then
            // there is nowhere left to report it.
            let _ = err.print();
            return if err.use_stderr() {
                Exit::Usage
            } else {
                Exit::Success
            };
        }
    };
    let mut out = std::io::stdout();
    let result = match &cli.command {
        args::Command::Run(args) => run::run(args, &cli.logging),
        args::Command::Serve(args) => serve::run(args, &cli.logging),
        args::Command::Trust(args) => trust::run(args).map(|()| Exit::Success),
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
        args::Command::Models(args) => models::run(args, &mut out),
        args::Command::Doctor(args) => {
            doctor::run(args, &mut out).map_err(|e| anyhow::anyhow!("{e}"))
        }
    };
    result.unwrap_or_else(|error| {
        eprintln!("verona {}: {error:#}", cli.command.name());
        Exit::Failure
    })
}

fn main() -> ExitCode {
    dispatch(std::env::args_os()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn sessions_exposes_its_commands() {
        assert_eq!(dispatch(["verona", "sessions", "--help"]), Exit::Success);
    }

    #[test]
    fn help_and_version_exit_success() {
        assert_eq!(dispatch(["verona", "--help"]), Exit::Success);
        assert_eq!(dispatch(["verona", "run", "--help"]), Exit::Success);
        assert_eq!(dispatch(["verona", "--version"]), Exit::Success);
    }

    #[test]
    fn usage_errors_exit_usage() {
        assert_eq!(dispatch(["verona", "frobnicate"]), Exit::Usage);
        assert_eq!(dispatch(["verona", "run", "--bogus"]), Exit::Usage);
        assert_eq!(dispatch(["verona", "run", "-c", "novalue"]), Exit::Usage);
    }
}
