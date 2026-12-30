//! What the clients of a session read when a turn fails (#1440).
//!
//! An error's own text can hold a path, a value of the configuration or a part
//! of the conversation. A client can be another program or a remote editor, so
//! it must not get these. The functions here name what failed, and add a cause
//! only where its text cannot hold them. A caller in the process gets the whole
//! error from [`AgentLoop::run`].

use verona_context::spill::SpillError;
use verona_protocol::event::{Ephemeral, ErrorInfo, ErrorKind};
use verona_provider::error::LowerError;
use verona_store::{journal::JournalError, objects::ObjectError, schema::SchemaError};
use verona_types::error::ErrorChain;

use super::{AgentLoop, LoopError};
use crate::api::ApiError;
use crate::controls::SettingsError;
use crate::prepare::{MaterializeError, PrepareError};
use crate::roles::RoleError;
use crate::scheduler::ScheduleError;
use crate::session::SessionError;
use crate::structured::OutputError;

const CONFIGURATION: &str = "the configuration is not valid";

impl LoopError {
    /// Whether the journal has the error, so that every client gets it with the
    /// event of the finished invocation.
    pub(crate) const fn is_journaled(&self) -> bool {
        matches!(self, Self::Invocation { .. })
    }

    /// The kind of the error, for a client and for a caller in the process.
    pub(crate) fn kind(&self) -> ErrorKind {
        match self {
            Self::Invocation { reason, .. } => crate::stream::failure_info(reason).kind,
            other => describe(other).0,
        }
    }
}

impl AgentLoop {
    /// What a client reads about `error`, which ended a turn.
    pub(crate) fn client_error(&self, error: &LoopError) -> ErrorInfo {
        match error {
            LoopError::Invocation { reason, .. } => crate::stream::failure_info(reason),
            LoopError::Role(role @ (RoleError::Resolve(_) | RoleError::Parameter { .. })) => {
                let message = self.providers.describe(&self.session, role);
                ErrorInfo::new(ErrorKind::RoleResolution, message)
            }
            other => {
                let (kind, message) = describe(other);
                ErrorInfo::new(kind, message)
            }
        }
    }

    /// Tells the clients why a turn failed, if no journaled event does.
    pub(crate) fn report(&self, error: ErrorInfo) {
        let event = Ephemeral::Error { error };
        self.events.preview(&self.session, event);
    }
}

/// The kind of `error` and a text that a client may read. Every variant is
/// named, so that a new one needs a decision.
fn describe(error: &LoopError) -> (ErrorKind, String) {
    use ErrorKind::{Internal, RoleResolution, Storage};
    match error {
        // These hold fixed words, numbers, ids and the names of handlers.
        LoopError::HookLifecycle(_)
        | LoopError::InterruptedEndHandler { .. }
        | LoopError::Compaction(_)
        | LoopError::BudgetFamily(_)
        | LoopError::BudgetReached(_)
        | LoopError::NoEpoch
        | LoopError::EmptyContext
        | LoopError::NoControlRevision
        | LoopError::InvocationActive(_)
        | LoopError::Transition(_) => (Internal, ErrorChain::new(error).to_string()),
        LoopError::CompactionInput(source) => materialize(error, source),
        LoopError::BudgetLock(source) => (Storage, format!("{error}: {}", source.kind())),
        LoopError::BudgetNotice(_) => (Internal, "could not render the budget notice".into()),
        LoopError::BudgetHistory(source) | LoopError::TraceNote { source, .. } => {
            (Storage, format!("{error}: {}", api(source)))
        }
        // The details quote the answer, which can repeat the conversation.
        LoopError::Output(OutputError::Mismatch(_)) => (
            Internal,
            "final response does not satisfy the output contract".into(),
        ),
        LoopError::Output(OutputError::Schema(_)) => (Internal, "invalid output schema".into()),
        LoopError::Schedule(source) => schedule(source),
        LoopError::Settings(source) => settings(source),
        // Installation failures can identify private files or unlisted names.
        LoopError::Manual(_) => (Internal, "static guidance is unavailable".into()),
        LoopError::Session(source) => (Storage, session(source)),
        LoopError::Prepare(source) => {
            let (kind, text) = prepare(source);
            (kind, format!("{error}: {text}"))
        }
        LoopError::Role(source) => (RoleResolution, role(source)),
        // `client_error` and `kind` take the failure of a request from the
        // journal's own conversion.
        LoopError::Invocation { .. } => (Internal, error.to_string()),
    }
}

fn role(error: &RoleError) -> String {
    match error {
        // `client_error` gives the reason for each provider.
        RoleError::Resolve(_) | RoleError::Parameter { .. } => ErrorChain::new(error).to_string(),
        RoleError::Catalog(_) => "the model catalog could not be read".into(),
        RoleError::Defaults(_) => "the role definitions could not be read".into(),
        RoleError::Settings(source) => settings(source).1,
        RoleError::Config(_) | RoleError::Definitions(_) => CONFIGURATION.into(),
    }
}

fn settings(error: &SettingsError) -> (ErrorKind, String) {
    use ErrorKind::{Internal, Storage};
    match error {
        SettingsError::Config(_) | SettingsError::Roles(_) => (Internal, CONFIGURATION.into()),
        SettingsError::EncodeLayer(_) => {
            (Internal, "the configuration could not be recorded".into())
        }
        SettingsError::Session(source) => (Storage, session(source)),
        SettingsError::Store(source) => (Storage, object(source)),
        SettingsError::DecodeLayer(_) => (
            Storage,
            "the recorded configuration could not be decoded".into(),
        ),
        SettingsError::Decode { .. } => (Storage, error.to_string()),
        SettingsError::InvalidCacheTtl
        | SettingsError::InvalidCheck
        | SettingsError::UnsupportedControl
        | SettingsError::MissingLoop => (Internal, error.to_string()),
    }
}

/// A rule's glob, a settings file and an execution root are paths.
fn schedule(error: &ScheduleError) -> (ErrorKind, String) {
    use ErrorKind::{Internal, Storage};
    let text = match error {
        ScheduleError::FileNotice(_)
        | ScheduleError::DiagnosticNotice(_)
        | ScheduleError::SearchNotice(_)
        | ScheduleError::Spill(SpillError::NotText(_)) => error.to_string(),
        ScheduleError::Rules(_) => "a permission rule is not valid".into(),
        ScheduleError::Remember(_) => "could not update remembered approvals".into(),
        ScheduleError::Paths(_) => "could not protect the execution roots".into(),
        ScheduleError::Script(_) => "could not compile the script declarations".into(),
        ScheduleError::Registry(_) => "could not register a tool".into(),
        ScheduleError::Spill(SpillError::Store(source)) => {
            return (
                Storage,
                format!("could not save a large output: {}", object(source)),
            );
        }
    };
    (Internal, text)
}

fn prepare(error: &PrepareError) -> (ErrorKind, String) {
    use ErrorKind::{Internal, Storage};
    match error {
        PrepareError::ForeignPath { .. }
        | PrepareError::PreambleMismatch { .. }
        | PrepareError::ModeBinding
        | PrepareError::NativeLoad
        | PrepareError::Stack(_)
        | PrepareError::Fit(_)
        | PrepareError::Lower(LowerError::Protocol(_) | LowerError::Unsupported { .. }) => {
            (Internal, ErrorChain::new(error).to_string())
        }
        PrepareError::Lower(LowerError::Encode { .. }) | PrepareError::Encode(_) => {
            (Internal, error.to_string())
        }
        PrepareError::Materialize { error: source, .. } => materialize(error, source),
        PrepareError::Store(source) => (Storage, format!("{error}: {}", object(source))),
    }
}

/// The text of `error`, with its cause `source` if a recorded object could not
/// be read. Any other cause is an inconsistent record, which `error` places.
fn materialize(error: &dyn std::error::Error, source: &MaterializeError) -> (ErrorKind, String) {
    match unreadable(source) {
        Some(cause) => (ErrorKind::Storage, format!("{error}: {cause}")),
        None => (ErrorKind::Internal, error.to_string()),
    }
}

fn unreadable(error: &MaterializeError) -> Option<String> {
    match error {
        MaterializeError::Store(source) => Some(object(source)),
        MaterializeError::Decode(_) => Some("a recorded object could not be decoded".into()),
        MaterializeError::TraceEntry { source, .. } => unreadable(source),
        MaterializeError::TraceNote { source, .. } => Some(api(source)),
        // A new variant loses its cause here, and shows nothing that it should not.
        _ => None,
    }
}

/// The message of a session's error describes only its own layer, with ids and
/// numbers. Its cause can quote what the session recorded.
fn session(error: &SessionError) -> String {
    match error {
        SessionError::Store(source) => format!("{error}: {}", object(source)),
        SessionError::Journal(source) => format!("{error}: {}", journal(source)),
        SessionError::Transition(_) => ErrorChain::new(error).to_string(),
        SessionError::HeadMoved { .. }
        | SessionError::Refused { .. }
        | SessionError::Decode { .. }
        | SessionError::NotFound(_)
        | SessionError::EpochStarted(_)
        | SessionError::NoEpoch
        | SessionError::NoticeHistory { .. }
        | SessionError::InputObject { .. }
        | SessionError::Encode(_)
        | SessionError::Plan(_)
        | SessionError::PlanRecord { .. } => error.to_string(),
    }
}

fn api(error: &ApiError) -> String {
    match error {
        ApiError::Journal(source) => journal(source),
        ApiError::Object(source) => object(source),
        ApiError::Decode(_) | ApiError::Apply(_) => "a recorded event could not be read".into(),
        ApiError::Json(_) | ApiError::Text(_) => "a recorded object could not be decoded".into(),
        ApiError::Missing(_)
        | ApiError::Unavailable { .. }
        | ApiError::ReversedRange { .. }
        | ApiError::Unfinished(_) => error.to_string(),
    }
}

/// The message of a [`JournalError`] holds ids and numbers. A message of SQLite
/// can have more than that, so this takes the result code with its fixed
/// description.
fn journal(error: &JournalError) -> String {
    match error {
        JournalError::Sqlite(source) | JournalError::Schema(SchemaError::Sqlite(source)) => {
            match source.get_ref().sqlite_error() {
                Some(code) => format!("{error}: {code}"),
                None => error.to_string(),
            }
        }
        JournalError::Check(source) => format!("{error}: {}", source.kind()),
        _ => error.to_string(),
    }
}

/// The kind of a system's error has no path. Its own text can have one.
fn object(error: &ObjectError) -> String {
    match error {
        ObjectError::Io(source) => format!("{error}: {}", source.kind()),
        ObjectError::NotFound(_)
        | ObjectError::Corrupt { .. }
        | ObjectError::InvalidMediaType(_) => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;

    use verona_config::{layer::Layer, load::ConfigError};
    use verona_model::id::{IdGen, SystemIdGen};
    use verona_permissions::paths::PathPolicyError;
    use verona_permissions::remember::RememberError;
    use verona_prompt::template::TemplateError;
    use verona_store::journal::SqliteJournal;
    use verona_types::Blake3Digest;

    use super::*;

    /// A path, a credential and a part of the conversation. None may show.
    const PRIVATE: &str = "/home/ada/fixture-secret/the-prompt";

    fn path() -> PathBuf {
        PRIVATE.into()
    }

    fn io() -> io::Error {
        io::Error::new(io::ErrorKind::PermissionDenied, PRIVATE)
    }

    /// An error of `serde_json` that quotes the text it could not decode.
    fn json() -> serde_json::Error {
        let error = serde_json::from_value::<u64>(PRIVATE.into()).unwrap_err();
        assert!(error.to_string().contains(PRIVATE), "{error}");
        error
    }

    fn configuration() -> ConfigError {
        ConfigError::Io {
            layer: Layer::User,
            path: path(),
            source: io(),
        }
    }

    /// Checks the kind and the text of errors that hold something private.
    fn check<const N: usize>(cases: [(LoopError, ErrorKind, &str); N]) {
        for (error, kind, message) in cases {
            let whole = ErrorChain::new(&error).to_string();
            assert!(whole.contains("ada"), "nothing to hide: {whole}");
            assert_eq!(describe(&error), (kind, message.into()), "{whole}");
        }
    }

    #[test]
    fn a_client_reads_why_the_storage_failed_and_nothing_private() {
        check([
            (
                LoopError::Session(SessionError::Journal(JournalError::Check(io()))),
                ErrorKind::Storage,
                "the journal failed: cannot check whether the session's file exists: permission denied",
            ),
            (
                LoopError::Session(SessionError::Store(io().into())),
                ErrorKind::Storage,
                "the object store failed: object store I/O failed: permission denied",
            ),
            (
                LoopError::Session(SessionError::Encode(json())),
                ErrorKind::Storage,
                "could not encode",
            ),
            (
                LoopError::BudgetHistory(ApiError::Json(json())),
                ErrorKind::Storage,
                "could not read budget history: a recorded object could not be decoded",
            ),
            (
                LoopError::BudgetLock(io()),
                ErrorKind::Storage,
                "could not lock the session family budget: permission denied",
            ),
            (
                LoopError::CompactionInput(MaterializeError::Decode(json())),
                ErrorKind::Storage,
                "could not compact working context: a recorded object could not be decoded",
            ),
            (
                LoopError::Schedule(ScheduleError::Spill(SpillError::Store(io().into()))),
                ErrorKind::Storage,
                "could not save a large output: object store I/O failed: permission denied",
            ),
            (
                LoopError::Prepare(PrepareError::Store(io().into())),
                ErrorKind::Storage,
                "the invocation could not be prepared: could not store a frozen object: \
                 object store I/O failed: permission denied",
            ),
        ]);
    }

    #[test]
    fn a_client_reads_the_code_of_sqlite_when_a_journal_cannot_be_opened() {
        let dir = tempfile::tempdir().unwrap();
        // The directory is no database.
        let error = SqliteJournal::open(dir.path()).map(drop).unwrap_err();
        let (kind, message) = describe(&LoopError::BudgetHistory(error.into()));
        assert_eq!(kind, ErrorKind::Storage);
        assert_eq!(
            message,
            "could not read budget history: SQLite error while preparing the store database: \
             Error code 14: unable to open database file"
        );
    }

    #[test]
    fn a_client_reads_what_failed_and_nothing_private() {
        check([
            (
                LoopError::BudgetNotice(TemplateError::Io {
                    path: path(),
                    source: io(),
                }),
                ErrorKind::Internal,
                "could not render the budget notice",
            ),
            (
                LoopError::Output(OutputError::Mismatch(PRIVATE.into())),
                ErrorKind::Internal,
                "final response does not satisfy the output contract",
            ),
            (
                LoopError::Schedule(ScheduleError::Remember(RememberError::SharedLink(path()))),
                ErrorKind::Internal,
                "could not update remembered approvals",
            ),
            (
                LoopError::Schedule(ScheduleError::Paths(PathPolicyError::Root {
                    path: path(),
                    source: io(),
                })),
                ErrorKind::Internal,
                "could not protect the execution roots",
            ),
            (
                LoopError::Settings(SettingsError::Config(configuration())),
                ErrorKind::Internal,
                CONFIGURATION,
            ),
            (
                LoopError::Role(RoleError::Config(configuration())),
                ErrorKind::RoleResolution,
                CONFIGURATION,
            ),
            (
                LoopError::Prepare(PrepareError::Lower(LowerError::Encode {
                    message: PRIVATE.into(),
                })),
                ErrorKind::Internal,
                "the invocation could not be prepared: the adapter could not lower the request",
            ),
        ]);
    }

    #[test]
    fn a_client_reads_the_reason_that_a_request_does_not_fit() {
        let compaction = "the compacted context still exceeds the resolved model's limit";
        let fit = crate::prepare::FitFailure::new("too many items");
        for (error, message) in [
            (
                LoopError::Compaction(compaction),
                format!("could not compact working context: {compaction}"),
            ),
            (
                LoopError::Prepare(fit.into()),
                "the invocation could not be prepared: the request does not fit: too many items"
                    .into(),
            ),
        ] {
            assert_eq!(describe(&error), (ErrorKind::Internal, message));
        }
    }

    #[test]
    fn an_object_that_cannot_be_read_is_a_failure_of_the_storage_at_any_depth() {
        let missing = Blake3Digest::of(b"missing");
        let error = LoopError::Prepare(PrepareError::Materialize {
            entry: SystemIdGen.next_id(),
            error: MaterializeError::TraceEntry {
                entry: SystemIdGen.next_id(),
                source: Box::new(MaterializeError::Store(ObjectError::NotFound(missing))),
            },
        });
        let (kind, message) = describe(&error);
        assert_eq!(kind, ErrorKind::Storage);
        let cause = format!(" could not be materialized: object {missing} not found");
        assert!(message.ends_with(&cause), "{message}");
    }
}
