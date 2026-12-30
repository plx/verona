//! Why a session has no captured login environment (#1360).
//!
//! A [`LoginError`] keeps its sources for the host. The journal gets only its
//! [`LoginCause`], because a session can be exported. The log gets the kind and
//! the number of the system's error too.

use std::{error::Error, io, iter};

use serde::{Deserialize, Serialize};
use tokio::task::JoinError;
use verona_types::Millis;

use super::{LIMIT, LoginSnapshot};
use crate::{
    env::EnvError,
    process::{ProcessError, ProcessExit},
};

/// The kind of failure that a [`LoginSnapshot`] records.
///
/// It holds nothing from the run: no path, no value of a variable and no text
/// from the shell. The same failure always gives the same cause, so resuming a
/// session does not record it again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, verona_log::Loggable)]
#[serde(rename_all = "snake_case")]
pub enum LoginCause {
    /// The login shell could not be started.
    NotStarted,
    /// The login shell ended with a status other than zero, or by a signal.
    ExitStatus,
    /// The login shell wrote more to standard output than a capture may hold.
    OutputTooLarge,
    /// The output of the login shell does not hold a capture.
    InvalidOutput,
    /// The login shell was started, but how it ended was not recorded.
    Interrupted,
    /// The private file with the capture does not exist.
    MissingFile,
    /// The private file or its directory is not one that only this account can
    /// use.
    UnsafeFile,
    /// The system refused an operation on the login shell's process or on the
    /// private file, or the task that did it ended early.
    Io,
    /// The private file does not hold what the session recorded, or the session
    /// is used in another working directory now.
    DigestMismatch,
    /// The private file is the recorded one, but it holds other variables than
    /// a capture would hold now.
    OtherVariables,
    /// A cause that a newer version of Verona recorded.
    #[serde(other)]
    Unknown,
}

/// Why a session's commands do not get the paths of the login shell.
///
/// A message holds no path, no value of a variable and no text from the shell,
/// so a client may see it. A source can name the shell's path. Show
/// [`LoginError::io_error`] instead of the whole chain where that matters.
#[derive(Debug, thiserror::Error)]
pub enum LoginError {
    /// The login shell could not be started, or waiting for it failed.
    #[error("the login shell could not be run")]
    Run(#[source] EnvError),
    /// The login shell took longer than the host allows.
    #[error("the login shell did not finish within {} ms", .0.get())]
    TimedOut(Millis<1, 65_535>),
    /// The login shell did not end with status zero.
    #[error("the login shell {}", ended(*.0))]
    Exit(ProcessExit),
    /// The login shell wrote more to standard output than a capture may hold.
    #[error("the login shell wrote more than {} KiB to standard output", LIMIT / 1024)]
    OutputTooLarge,
    /// The output of the login shell does not hold a capture.
    #[error("the login shell ended without printing its toolchain paths")]
    InvalidOutput,
    /// The journal says that the login shell was started, but not how it ended.
    #[error("an earlier run of the login shell for this session was interrupted")]
    Interrupted,
    /// The private file or its directory does not exist.
    #[error("the private login file is missing")]
    MissingFile(#[source] io::Error),
    /// The private directory is a link or no directory, which has a source, or
    /// other accounts have access to it.
    #[error("the private login directory is not a directory that only this account can use")]
    UnsafeDirectory(#[source] Option<io::Error>),
    /// The private file is a link, which has a source, or no regular file, or
    /// other accounts or names have access to it.
    #[error("the private login file is not a regular file that only this account can use")]
    UnsafeFile(#[source] Option<io::Error>),
    /// The system refused an operation on the private file or its directory.
    #[error("could not {operation}")]
    Io {
        /// What was being done, such as `read the private login file`.
        operation: &'static str,
        /// The system's error.
        source: io::Error,
    },
    /// The private file does not hold what the session recorded. The digest
    /// covers the working directory, so another one gives this error too.
    #[error("the private login file has changed, or it is for another working directory")]
    DigestMismatch,
    /// The recorded capture holds other variables than one would hold now,
    /// because the credential variables in the settings or the list in Verona
    /// changed.
    #[error("the private login file holds other variables than Verona captures now")]
    OtherVariables,
    /// The task that read or wrote the private file did not finish.
    #[error("the work on the private login file did not finish")]
    Unfinished(#[source] JoinError),
}

impl LoginError {
    /// The kind of failure, or `None` for a timeout, which
    /// [`LoginSnapshot::TimedOut`] records.
    #[must_use]
    pub const fn kind(&self) -> Option<LoginCause> {
        Some(match self {
            Self::TimedOut(_) => return None,
            // The shell had started by then.
            Self::Run(EnvError::Process(ProcessError::Wait(_) | ProcessError::Capture(_)))
            | Self::Io { .. }
            | Self::Unfinished(_) => LoginCause::Io,
            Self::Run(_) => LoginCause::NotStarted,
            Self::Exit(_) => LoginCause::ExitStatus,
            Self::OutputTooLarge => LoginCause::OutputTooLarge,
            Self::InvalidOutput => LoginCause::InvalidOutput,
            Self::Interrupted => LoginCause::Interrupted,
            Self::MissingFile(_) => LoginCause::MissingFile,
            Self::UnsafeDirectory(_) | Self::UnsafeFile(_) => LoginCause::UnsafeFile,
            Self::DigestMismatch => LoginCause::DigestMismatch,
            Self::OtherVariables => LoginCause::OtherVariables,
        })
    }

    /// The system's error among the sources, which names no path. It skips the
    /// errors in between, which can.
    #[must_use]
    pub fn io_error(&self) -> Option<&io::Error> {
        iter::successors(self.source(), |&error| error.source())
            .find_map(|error| error.downcast_ref())
    }

    /// What the journal records for this failure.
    pub(super) const fn snapshot(&self) -> LoginSnapshot {
        let cause = self.kind();
        match self {
            Self::TimedOut(_) => LoginSnapshot::TimedOut,
            Self::Run(_)
            | Self::Exit(_)
            | Self::OutputTooLarge
            | Self::InvalidOutput
            | Self::Interrupted => LoginSnapshot::Failed { cause },
            Self::MissingFile(_)
            | Self::UnsafeDirectory(_)
            | Self::UnsafeFile(_)
            | Self::Io { .. }
            | Self::DigestMismatch
            | Self::OtherVariables
            | Self::Unfinished(_) => LoginSnapshot::Unavailable { cause },
        }
    }
}

fn ended(exit: ProcessExit) -> String {
    match exit {
        ProcessExit::Code(code) => format!("exited with status {code}"),
        ProcessExit::Signal { number, .. } => format!("was ended by signal {number}"),
        ProcessExit::Unknown => "ended with an unknown status".to_owned(),
    }
}
