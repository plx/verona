//! Warn the person when a hook fails, and say in what way (#1343).
//!
//! The journal keeps a fixed text that does not say why a run failed. The log
//! gives the hook's name, its point and a fixed [`FailureKind`]. It never gets
//! a command, a URL, a hook's output, its environment or an error's message,
//! because each can hold a secret.

use std::{
    collections::{HashMap, hash_map::Entry},
    io::ErrorKind,
    time::Duration,
};

use tokio::time::Instant;
use verona_hooks::{HandlerError, HandlerName, Point, Request};
use verona_log::{
    Loggable, RenderResult, Visible,
    policy::{Public, Rules},
};
use verona_provider::http::{HttpError, is_refused};

/// The shortest time between two warnings about one hook at one point.
const WARNING_INTERVAL: Duration = Duration::from_mins(10);

/// Why a hook did not give an outcome.
pub(super) struct FailedRun {
    /// The text that the journal records, before redaction.
    pub(super) recorded: String,
    /// What the log says, or `None` when an interrupt ended the run, which is
    /// no fault of the hook.
    pub(super) kind: Option<FailureKind>,
}

impl FailedRun {
    pub(super) fn interrupted() -> Self {
        Self {
            recorded: "handler interrupted".to_owned(),
            kind: None,
        }
    }

    pub(super) fn out_of_time() -> Self {
        Self {
            recorded: "handler timed out".to_owned(),
            kind: Some(FailureKind::EngineTimeout),
        }
    }

    pub(super) fn panicked() -> Self {
        Self {
            recorded: "handler panicked".to_owned(),
            kind: Some(FailureKind::Panicked),
        }
    }
}

impl From<HandlerError> for FailedRun {
    /// Leaves the error's causes out of the recorded text. A host's own error
    /// writes its message here, so this can panic.
    fn from(error: HandlerError) -> Self {
        Self {
            recorded: error.to_string(),
            kind: Some(FailureKind::of(&error)),
        }
    }
}

/// The kind of failure. A number is the only part that a hook can choose: its
/// exit status or its HTTP status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FailureKind {
    /// The program, its interpreter or the working directory does not exist.
    NotFound,
    /// The operating system does not let Verona run the program.
    NotAllowed,
    /// The program did not start for another reason, with the operating
    /// system's error number if it gave one.
    NotStarted(Option<i32>),
    /// The hook's own time limit passed.
    TimedOut,
    /// The engine's time limit passed first.
    EngineTimeout,
    /// The command was cancelled.
    Cancelled,
    /// A signal ended the command.
    NoExitCode,
    /// The command left with this status.
    Exited(i32),
    /// The command left with status 2 and an error output that says that a
    /// file is missing.
    MissingScript,
    /// Nothing listens at the endpoint's address.
    Refused,
    /// No connection for another reason, such as an unknown host.
    NoConnection,
    /// The endpoint answered with this status, which is not a success.
    HttpStatus(u16),
    /// The request failed in another way.
    NoResponse,
    /// The command's output or the endpoint's reply could not be read.
    Unreadable,
    /// The output or the reply is longer than a hook may send.
    TooLong,
    /// The output or the reply does not have the form of a hook's reply.
    InvalidReply,
    /// The reply is well formed but does not apply to the event.
    WrongDecision,
    /// The handler does not support this event.
    WrongPoint,
    /// The event could not be written as the command's input.
    NoInput,
    /// A library host's own handler returned an error.
    Host,
    /// The handler panicked.
    Panicked,
}

impl FailureKind {
    pub(super) fn of(error: &HandlerError) -> Self {
        match error {
            HandlerError::Start { source, .. } => match source.kind() {
                ErrorKind::NotFound => Self::NotFound,
                ErrorKind::PermissionDenied => Self::NotAllowed,
                _ => Self::NotStarted(source.raw_os_error()),
            },
            HandlerError::TimedOut(_) => Self::TimedOut,
            HandlerError::Cancelled(_) => Self::Cancelled,
            HandlerError::NoExitCode(_) => Self::NoExitCode,
            HandlerError::ExitCode { code, .. } | HandlerError::CheckNotRun(code) => {
                Self::Exited(*code)
            }
            HandlerError::MissingScript => Self::MissingScript,
            HandlerError::Status(status) => Self::HttpStatus(*status),
            HandlerError::Request(error) => Self::of_request(error),
            HandlerError::Process { .. }
            | HandlerError::CombinedOutput
            | HandlerError::NoOutput
            | HandlerError::ReadReply(_) => Self::Unreadable,
            HandlerError::OutputTooLarge | HandlerError::ReplyTooLarge => Self::TooLong,
            HandlerError::Stdout(_)
            | HandlerError::CommandReply(_)
            | HandlerError::HttpReply(_) => Self::InvalidReply,
            HandlerError::Outcome(_)
            | HandlerError::WrongEvent
            | HandlerError::ToolDecision
            | HandlerError::NoReason
            | HandlerError::Observed => Self::WrongDecision,
            HandlerError::ScopeEvent | HandlerError::NotAStop => Self::WrongPoint,
            HandlerError::NoDirectory | HandlerError::Input(_) => Self::NoInput,
            HandlerError::Host(_) => Self::Host,
        }
    }

    fn of_request(error: &HttpError) -> Self {
        match error {
            HttpError::Connect(source) if source.is_timeout() => Self::TimedOut,
            HttpError::Connect(source) if is_refused(source) => Self::Refused,
            HttpError::Connect(_) => Self::NoConnection,
            HttpError::FirstByteTimeout { .. } | HttpError::IdleTimeout { .. } => Self::TimedOut,
            HttpError::Status(error) => Self::HttpStatus(error.status.as_u16()),
            HttpError::Admission(_)
            | HttpError::Config(_)
            | HttpError::ProxyAddress
            | HttpError::Request(_)
            | HttpError::Proxy(_)
            | HttpError::Transport { .. } => Self::NoResponse,
        }
    }
}

impl Loggable for FailureKind {
    type Policy = Rules<Public>;

    fn write_visible(&self, out: &mut Visible<'_>) -> RenderResult {
        // Fixed text and at most one number, so no value can hold a secret.
        out.text(match self {
            Self::NotStarted(Some(code)) => {
                return out.text(&format!("could not start (OS error {code})"));
            }
            Self::Exited(code) => return out.text(&format!("exited with status {code}")),
            Self::HttpStatus(status) => return out.text(&format!("HTTP status {status}")),
            Self::NotFound => "program not found",
            Self::NotAllowed => "not allowed to run the program",
            Self::NotStarted(None) => "could not start",
            Self::TimedOut => "timed out",
            Self::EngineTimeout => "stopped at the engine's time limit",
            Self::Cancelled => "cancelled",
            Self::NoExitCode => "ended by a signal",
            Self::MissingScript => "exited with status 2, probably because its script is missing",
            Self::Refused => "connection refused",
            Self::NoConnection => "could not connect",
            Self::NoResponse => "request failed",
            Self::Unreadable => "could not read the reply",
            Self::TooLong => "reply too long",
            Self::InvalidReply => "invalid reply",
            Self::WrongDecision => "reply does not apply to this event",
            Self::WrongPoint => "cannot run at this point",
            Self::NoInput => "could not write the input",
            Self::Host => "handler returned an error",
            Self::Panicked => "handler panicked",
        })
    }
}

/// The failed runs of each hook in this session since it was opened, so that
/// a hook that fails on every call does not fill the log.
#[derive(Debug, Default)]
pub(super) struct Failures(HashMap<(Point, HandlerName), Repeated>);

#[derive(Debug)]
struct Repeated {
    runs: u64,
    warned: Instant,
}

impl Failures {
    /// Counts a failed run and logs it, unless the log got a warning about
    /// this hook at this point within the last [`WARNING_INTERVAL`].
    pub(super) fn report(&mut self, request: &Request, failure: FailureKind) {
        let (point, hook) = (request.event.point(), &request.handler);
        let now = Instant::now();
        let failed_runs = match self.0.entry((point, hook.clone())) {
            Entry::Vacant(first) => {
                first.insert(Repeated {
                    runs: 1,
                    warned: now,
                });
                1
            }
            Entry::Occupied(mut entry) => {
                let repeated = entry.get_mut();
                repeated.runs = repeated.runs.saturating_add(1);
                if now.duration_since(repeated.warned) < WARNING_INTERVAL {
                    return;
                }
                repeated.warned = now;
                repeated.runs
            }
        };
        verona_log::warn!("a hook failed"; hook, point, failure, failed_runs);
    }
}
