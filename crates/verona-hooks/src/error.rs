//! Why a handler could not be built or registered, and why a run failed
//! (#790).
//!
//! The journal records a failed run as the error's own message, without its
//! causes, so changing a message changes what new sessions store.
//!
//! Apart from a host's own error in [`HandlerError::Host`], no message or
//! cause shows a command, its arguments, a URL's path or query, or the text of
//! a reply or a settings file.

use std::{error::Error, fmt, io, str::Utf8Error};

use serde_json::error::Category;
use verona_exec::process::ProcessError;
use verona_provider::http::HttpError;
use verona_types::InvalidEndpoint;

use crate::{HandlerNameError, Point};

/// A handler that this crate provides. Displayed as the noun in its errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandlerKind {
    /// [`CommandHook`](crate::command::CommandHook).
    Command,
    /// [`HttpHook`](crate::http::HttpHook).
    Http,
    /// [`VerifyUntilGreen`](crate::VerifyUntilGreen).
    VerifyUntilGreen,
}

impl fmt::Display for HandlerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Command => "command hook",
            Self::Http => "HTTP hook",
            Self::VerifyUntilGreen => "verification",
        })
    }
}

/// Why a handler of this crate could not be built from its settings.
#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    /// The command has no timeout.
    #[error("{0} needs a timeout")]
    NoTimeout(HandlerKind),
    /// The timeout is zero or too long for the platform's clock.
    #[error("invalid {0} timeout")]
    Timeout(HandlerKind),
    /// The command's working directory could not be made absolute.
    #[error("cannot resolve command hook working directory")]
    Directory(#[source] io::Error),
    /// The command's JSON input cannot name the working directory.
    #[error("command hook working directory is not UTF-8")]
    DirectoryNotUtf8,
    /// The endpoint is not one that an HTTP hook may use.
    #[error("invalid HTTP hook URL")]
    Url(#[source] InvalidEndpoint),
    /// The HTTP client could not be built.
    #[error("cannot configure HTTP hook client")]
    Client(#[source] HttpError),
}

/// Why a [`Registry`](crate::Registry) refused a handler.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RegisterError {
    /// The name is blank.
    #[error(transparent)]
    Name(#[from] HandlerNameError),
    /// Another handler has the name at this hook point.
    #[error("expected a unique handler name at this hook point")]
    Duplicate,
}

/// Why an [`Outcome`](crate::Outcome) does not apply at a hook point.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum OutcomeError {
    /// A block or an edit at a point other than
    /// [`Point::BeforeTool`](crate::Point::BeforeTool).
    #[error("only a proposed tool can be blocked or edited")]
    NoProposal,
    /// A continuation at a point other than [`Point::Stop`](crate::Point::Stop).
    #[error("continuation requires a stop event")]
    NoStop,
    /// Context for a session that is about to be sealed.
    #[error("cannot add context while ending a session")]
    SessionEnding,
    /// A block without a reason for the model.
    #[error("empty hook block reason")]
    BlankBlock,
    /// Context without text.
    #[error("empty hook context")]
    BlankContext,
    /// A continuation without feedback for the next invocation.
    #[error("empty continuation reason")]
    BlankContinuation,
}

/// Why a [`Handler`](crate::Handler) run failed.
///
/// The engine records the message in the journal and drops the causes. It logs
/// only the kind of failure (`crates/verona-core/src/hooks/failure.rs`). A
/// host that runs a handler itself can print them with
/// [`ErrorChain`](verona_types::error::ErrorChain).
#[derive(Debug, thiserror::Error)]
pub enum HandlerError {
    /// The handler's decision does not apply at this point.
    #[error(transparent)]
    Outcome(#[from] OutcomeError),
    /// The command protocol has no event for a scope transition.
    #[error("no command event for this scope")]
    ScopeEvent,
    /// [`VerifyUntilGreen`](crate::VerifyUntilGreen) ran at another point.
    #[error("verification requires a stop event")]
    NotAStop,
    /// The command has no working directory to put in its input.
    #[error("missing command hook working directory")]
    NoDirectory,
    /// The event could not be written as the command's input.
    #[error("cannot encode command hook input")]
    Input(#[source] serde_json::Error),
    /// The command could not be started.
    #[error("could not run {handler}")]
    Start {
        /// The handler that owns the command.
        handler: HandlerKind,
        /// The operating system's error, which does not name the program.
        source: io::Error,
    },
    /// The command started, but its exit or its output could not be read.
    #[error("could not run {handler}")]
    Process {
        /// The handler that owns the command.
        handler: HandlerKind,
        /// Never [`ProcessError::Spawn`], which names the program.
        source: ProcessError,
    },
    /// The handler's own timeout passed.
    #[error("{0} timed out")]
    TimedOut(HandlerKind),
    /// The command was cancelled.
    #[error("{0} cancelled")]
    Cancelled(HandlerKind),
    /// The command ended without an exit code, as a signal ends it.
    #[error("{0} terminated without an exit code")]
    NoExitCode(HandlerKind),
    /// The command's two output streams arrived as one.
    #[error("command hook output streams were combined")]
    CombinedOutput,
    /// The verification command exited with this code, 126 or 127. A shell uses
    /// them for a command that it cannot run and one that it cannot find.
    #[error("could not run verification")]
    CheckNotRun(i32),
    /// The verification command's output did not arrive as one stream.
    #[error("missing verification output")]
    NoOutput,
    /// The command wrote more to a stream than a hook may.
    #[error("command hook output exceeded the byte limit")]
    OutputTooLarge,
    /// The command's stdout is not text.
    #[error("command hook stdout is not UTF-8")]
    Stdout(#[source] Utf8Error),
    /// A command exited with a code other than 0 or 2. Before a tool call it
    /// did not refuse the call. At another point it gave no JSON reply.
    #[error(
        "{}command hook exited unsuccessfully",
        if *point == Point::BeforeTool { "pre-tool " } else { "" }
    )]
    ExitCode {
        /// Where the command ran.
        point: Point,
        /// The code that it exited with.
        code: i32,
    },
    /// A stop command exited with 2, which asks for another turn, but its
    /// error output reads like an interpreter that found no script.
    #[error("command hook script seems to be missing")]
    MissingScript,
    /// The command's stdout is not a JSON reply.
    #[error("invalid command hook JSON")]
    CommandReply(#[source] JsonError),
    /// The command's reply is for another event.
    #[error("wrong event in command hook output")]
    WrongEvent,
    /// The command's reply decides about a tool at another event.
    #[error("tool decision outside a pre-tool command hook")]
    ToolDecision,
    /// The command asks for another turn without saying why.
    #[error("a stop decision needs a continuation reason")]
    NoReason,
    /// The command refuses something that has already happened.
    #[error("command hook cannot block an observed event")]
    Observed,
    /// The endpoint answered with a status other than success.
    #[error("HTTP hook returned status {0}")]
    Status(u16),
    /// No response arrived. The source does not show the URL.
    #[error("HTTP hook request failed")]
    Request(#[source] HttpError),
    /// The endpoint's reply is longer than a hook may send.
    #[error("HTTP hook reply exceeded the byte limit")]
    ReplyTooLarge,
    /// The reply stopped before its end. The source does not show the URL.
    #[error("could not read HTTP hook reply")]
    ReadReply(#[source] HttpError),
    /// The endpoint's reply is not an [`Outcome`](crate::Outcome).
    #[error("invalid HTTP hook reply")]
    HttpReply(#[source] JsonError),
    /// A host's own handler failed. The journal records this error's message.
    #[error(transparent)]
    Host(Box<dyn Error + Send + Sync>),
}

impl HandlerError {
    /// A command that `handler` could not run. [`ProcessError::Spawn`] names
    /// the program, so this keeps only its cause.
    pub(crate) fn process(handler: HandlerKind, error: ProcessError) -> Self {
        match error {
            ProcessError::Spawn { source, .. } => Self::Start { handler, source },
            source @ (ProcessError::Wait(_) | ProcessError::Capture(_)) => {
                Self::Process { handler, source }
            }
        }
    }
}

/// In what way JSON text is invalid, and where if the parser says so.
///
/// It stands in for a [`serde_json::Error`], whose message can quote the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JsonError {
    /// Where the fault is. The parser gives no position for some faults in a
    /// reply that is an [`Outcome`](crate::Outcome), such as an unknown field.
    pub position: Option<JsonPosition>,
    /// The kind of fault.
    pub category: Category,
}

/// A position in JSON text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JsonPosition {
    /// The line, starting at 1.
    pub line: usize,
    /// The column in bytes, starting at 1. A fault found before the line's
    /// first byte has column 0.
    pub column: usize,
}

impl From<&serde_json::Error> for JsonError {
    fn from(error: &serde_json::Error) -> Self {
        // serde_json reports line 0 when it does not know the position.
        let position = (error.line() != 0).then(|| JsonPosition {
            line: error.line(),
            column: error.column(),
        });
        Self {
            position,
            category: error.classify(),
        }
    }
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.category {
            Category::Io => "unreadable text",
            Category::Syntax => "invalid syntax",
            Category::Data => "unexpected value",
            Category::Eof => "unexpected end",
        })?;
        match self.position {
            Some(JsonPosition { line, column }) => write!(f, " at line {line} column {column}"),
            None => Ok(()),
        }
    }
}

impl Error for JsonError {}

#[cfg(test)]
mod tests;
