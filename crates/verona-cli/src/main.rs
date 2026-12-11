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
//! | 3 | The command is not implemented yet. |
//! | 130 | Interrupted, for example by Ctrl-C. |
//!
//! The table is also printed at the end of `verona --help`, from
//! [`EXIT_CODES_HELP`]. Keep the two in step with [`Exit`].

mod args;
mod commands;
mod config;
mod credentials;
mod doctor;
mod inspect;
mod models;
mod run;
mod settings;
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
  3    The command is not implemented yet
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
    /// The command is not implemented yet.
    NotImplemented,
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
            Self::NotImplemented => 3,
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
    if let args::Command::Run(args) = &cli.command {
        return match run::run(args, &cli.logging) {
            Ok(exit) => exit,
            Err(err) => {
                eprintln!("verona run: {err:#}");
                Exit::Failure
            }
        };
    }
    if let args::Command::Inspect(args) = &cli.command {
        return match inspect::run(args, &mut std::io::stdout().lock()) {
            Ok(()) => Exit::Success,
            Err(error) => {
                eprintln!("verona inspect: {error:#}");
                Exit::Failure
            }
        };
    }
    if let args::Command::Commands(args) = &cli.command {
        return match commands::run(args, &mut std::io::stdout().lock()) {
            Ok(()) => Exit::Success,
            Err(error) => {
                eprintln!("verona commands: {error:#}");
                Exit::Failure
            }
        };
    }
    if let args::Command::Credentials(args) = &cli.command {
        return match credentials::run(args, &mut std::io::stdout().lock()) {
            Ok(()) => Exit::Success,
            Err(error) => {
                eprintln!("verona credentials: {error:#}");
                Exit::Failure
            }
        };
    }
    if let args::Command::Config(args) = &cli.command {
        return match config::run(args, &mut std::io::stdout().lock()) {
            Ok(exit) => exit,
            Err(error) => {
                eprintln!("verona config: {error:#}");
                Exit::Failure
            }
        };
    }
    if let args::Command::Trust(args) = &cli.command {
        return match trust::run(args) {
            Ok(()) => Exit::Success,
            Err(error) => {
                eprintln!("verona trust: {error:#}");
                Exit::Failure
            }
        };
    }
    if let args::Command::Usage(args) = &cli.command {
        return match usage::run(args, &mut std::io::stdout().lock()) {
            Ok(()) => Exit::Success,
            Err(error) => {
                eprintln!("verona usage: {error:#}");
                Exit::Failure
            }
        };
    }
    if let args::Command::Doctor(args) = &cli.command {
        return match doctor::run(args, &mut std::io::stdout().lock()) {
            Ok(exit) => exit,
            Err(error) => {
                eprintln!("verona doctor: {error}");
                Exit::Failure
            }
        };
    }
    if let args::Command::Models(args) = &cli.command {
        return match models::run(args, &mut std::io::stdout().lock()) {
            Ok(exit) => exit,
            Err(error) => {
                eprintln!("verona models: {error:#}");
                Exit::Failure
            }
        };
    }
    let name = cli.command.name();
    eprintln!("verona {name}: not implemented yet");
    Exit::NotImplemented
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
            (Exit::NotImplemented, 3),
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
        assert_eq!(EXIT_CODES_HELP.lines().count(), table.len() + 1);
    }

    #[test]
    fn stub_commands_exit_not_implemented() {
        assert_eq!(dispatch(["verona", "sessions"]), Exit::NotImplemented);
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
