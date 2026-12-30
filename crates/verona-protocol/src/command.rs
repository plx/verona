//! The commands a client sends. Owned by #96: Client event model.
//!
//! A [`ClientCommand`] pairs a [`Command`] with a client-chosen
//! [`ClientCommandId`]. The engine deduplicates a command submitted twice
//! under the same id (spec 3.2), and names the id on the durable events the
//! command causes, or on a [`Rejection`](crate::event::Rejection) if it does
//! not carry the command out, so a client can match its commands to their
//! effects.
//!
//! Commands that change the session are recorded as events before they take
//! effect (spec 3.1): a [`Command::SetControl`] shows up as a
//! [`Durable::ControlChanged`](crate::event::Durable::ControlChanged), a
//! [`Command::SendMessage`] as a
//! [`Durable::MessageReceived`](crate::event::Durable::MessageReceived).
//!
//! ```
//! use serde_json::json;
//! use verona_model::id::{IdGen, SequentialIdGen, SessionId};
//! use verona_protocol::command::{ClientCommand, Command, Control, PermissionMode};
//!
//! let session: SessionId = SequentialIdGen::new().next_id();
//! let command = ClientCommand::new(
//!     "cmd-7",
//!     Command::SetControl {
//!         session,
//!         control: Control::PermissionMode { mode: PermissionMode::AcceptEdits },
//!     },
//! );
//! assert_eq!(
//!     serde_json::to_value(&command)?,
//!     json!({
//!         "id": "cmd-7",
//!         "command": {
//!             "type": "set_control",
//!             "session": session.to_string(),
//!             "control": { "kind": "permission_mode", "mode": "accept-edits" },
//!         },
//!     })
//! );
//! # Ok::<(), serde_json::Error>(())
//! ```

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use verona_model::id::{OperationId, SessionId};
use verona_types::{AbsolutePath, LineNumber, MediaType, ModelId, ProviderId, RoleId};

use crate::event::model_schema::{OperationIdSchema, SessionIdSchema};
use crate::event::{ApprovalId, ApprovalIdSchema};

verona_types::string_id! {
    /// A client-chosen id for one command, unique among that client's
    /// commands. Any string will do; a UUID is a good choice.
    // The schema and the TypeScript bindings keep the name `CommandId`, which
    // clients already use. It is not the generated `verona_model::id::CommandId`.
    #[cfg_attr(test, derive(ts_rs::TS), ts(rename = "CommandId"))]
    #[derive(JsonSchema)]
    #[schemars(rename = "CommandId")]
    pub struct ClientCommandId(String);
}

/// One command from a client.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClientCommand {
    /// The command's id. Submitting the same id again does nothing more.
    pub id: ClientCommandId,
    /// What to do.
    pub command: Command,
}

impl ClientCommand {
    /// A command with the given id.
    #[must_use]
    pub fn new(id: impl Into<ClientCommandId>, command: Command) -> Self {
        Self {
            id: id.into(),
            command,
        }
    }
}

/// What a client asks the engine to do. Tagged by `type`.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Command {
    /// Create a session and start it. The engine answers with a
    /// `session_started` event that names this command, then a
    /// `control_changed` event for each starting control.
    StartSession {
        /// The working directory. The engine's own when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(as = "Option<PathBuf>"))]
        #[schemars(with = "Option<PathBuf>")]
        cwd: Option<AbsolutePath>,
        /// Controls to set before the first message, in order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        controls: Vec<Control>,
    },
    /// Resume a session from its journal. The engine answers with a
    /// `session_resumed` event.
    ResumeSession {
        /// The session.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "SessionIdSchema")]
        session: SessionId,
    },
    /// Send the person's message. A message sent while the agent is working
    /// is received at once and reaches the model at the next opportunity.
    SendMessage {
        /// The session.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "SessionIdSchema")]
        session: SessionId,
        /// The message, in order.
        content: Vec<InputPart>,
    },
    /// Run a named local command as a plain expansion or contracted scope.
    InvokeCommand {
        /// The session that will run a registered local command.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "SessionIdSchema")]
        session: SessionId,
        /// Exact registered name, optionally prefixed with a slash.
        name: String,
        /// Positional arguments after tokenization.
        #[serde(default)]
        #[cfg_attr(test, ts(optional, as = "Option<_>"))]
        arguments: Vec<String>,
        /// Original argument text when available for whole-input substitutions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<String>,
        /// Requested tool grants the invoking client explicitly authorizes for this attempt.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        grants: Vec<String>,
    },
    /// Stop the current model request and cancel running tool calls. The
    /// session stays open and waits for the next message.
    Interrupt {
        /// The session.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "SessionIdSchema")]
        session: SessionId,
    },
    /// Answer a pending approval request.
    AnswerApproval {
        /// The session.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "SessionIdSchema")]
        session: SessionId,
        /// The request being answered.
        #[cfg_attr(test, ts(as = "ApprovalIdSchema"))]
        #[schemars(with = "ApprovalIdSchema")]
        approval: ApprovalId,
        /// The answer.
        answer: ApprovalAnswer,
    },
    /// Answer a pending structured question. The writer records the reply as a message.
    AnswerQuestion {
        /// Session that issued the question.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "SessionIdSchema")]
        session: SessionId,
        /// The ask-user operation being answered.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "OperationIdSchema")]
        operation: OperationId,
        /// A numbered option or a permitted free-text alternative.
        answer: QuestionAnswer,
    },
    /// Change a session control.
    SetControl {
        /// The session.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "SessionIdSchema")]
        session: SessionId,
        /// The control and its new value.
        control: Control,
    },
    /// Stop a session, or with no session, stop every session and the
    /// engine. Each session that stops records a `session_ended` event.
    Shutdown {
        /// The session to stop. Every session when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(as = "Option<String>"))]
        #[schemars(with = "Option<SessionIdSchema>")]
        session: Option<SessionId>,
    },
}

/// The host features that can gate a command and its subscription feed.
#[derive(Clone, Copy)]
pub(crate) enum Interaction {
    Approvals,
    Questions,
}

#[derive(Clone, Copy)]
pub(crate) struct CommandMethod {
    pub(crate) tag: &'static str,
    pub(crate) name: &'static str,
    pub(crate) requires: Option<Interaction>,
}

// Keep the exhaustive Rust match and the ordered methods together. Serde
// derives its tags independently from the enum above.
macro_rules! command_methods {
    (wire { $($variant:ident => $tag:literal, $requires:expr;)+ }
     local { $($local:ident => $local_tag:literal;)+ }) => {
        pub(crate) const COMMANDS: &[CommandMethod] = &[
            $(CommandMethod { tag: $tag, name: concat!("session/", $tag), requires: $requires },)+
        ];

        #[cfg(test)]
        pub(crate) const LOCAL_COMMANDS: &[&str] = &[$($local_tag,)+];

        const fn command_tag(command: &Command) -> &'static str {
            match command {
                $(Command::$variant { .. } => $tag,)+
                $(Command::$local { .. } => $local_tag,)+
            }
        }
    };
}

command_methods! {
    wire {
        StartSession => "start_session", None;
        ResumeSession => "resume_session", None;
        SendMessage => "send_message", None;
        InvokeCommand => "invoke_command", None;
        SetControl => "set_control", None;
        Interrupt => "interrupt", None;
        AnswerApproval => "answer_approval", Some(Interaction::Approvals);
        AnswerQuestion => "answer_question", Some(Interaction::Questions);
    }
    local {
        Shutdown => "shutdown";
    }
}

impl Command {
    /// The `type` tag this command serializes with, such as `"send_message"`.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        command_tag(self)
    }

    /// The session the command is for. `None` for a command that creates a
    /// session or acts on all of them.
    #[must_use]
    pub const fn session(&self) -> Option<SessionId> {
        match self {
            Self::StartSession { .. } => None,
            Self::Shutdown { session } => *session,
            Self::ResumeSession { session }
            | Self::SendMessage { session, .. }
            | Self::InvokeCommand { session, .. }
            | Self::Interrupt { session }
            | Self::AnswerApproval { session, .. }
            | Self::AnswerQuestion { session, .. }
            | Self::SetControl { session, .. } => Some(*session),
        }
    }
}

/// A client response to a pending ask-user operation.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum QuestionAnswer {
    /// Select an option from the question.
    Option {
        /// One-based position in the displayed list.
        number: u8,
    },
    /// Supply a different answer when the question permits one.
    Text {
        /// The person's complete answer.
        text: String,
    },
}

/// One part of a message from the person.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum InputPart {
    /// Text.
    Text {
        /// The text.
        text: String,
    },
    /// An explicit filesystem path, URL or file line selection to resolve in the session environment.
    Attachment {
        /// The user's reference, for example `src/lib.rs#L2-L7`.
        reference: String,
    },
    /// A file or directory named by a literal path. It resolves in the session
    /// environment like a path or line selection in an `attachment` reference,
    /// but the path is never read as mention syntax, so `#L12`, a leading `@`
    /// and `://` are part of the name.
    AttachmentPath {
        /// The path, for example `/work/notes#L12`. A relative path is
        /// resolved against the environment's primary root, normally the
        /// project directory.
        path: String,
        /// The lines of a text file to attach, like a `#L2-L7` selection in
        /// an `attachment` reference. Absent, the whole file or directory
        /// is attached.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lines: Option<LineRange>,
    },
    /// An image.
    Image {
        /// The IANA media type, such as `image/png`.
        // Read leniently, because submitted parts are recorded and read back,
        // and parts recorded before this field had a type may hold text that
        // does not validate. The engine rejects a new part whose media type
        // does not validate. A plain comment, so the schema and bindings keep
        // their description.
        #[serde(deserialize_with = "MediaType::deserialize_recorded")]
        #[schemars(with = "String")]
        #[cfg_attr(test, ts(as = "String"))]
        media_type: MediaType,
        /// The image bytes, base64-encoded.
        data: String,
    },
}

impl InputPart {
    /// A text part.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
}

/// An inclusive range of lines in a text file, counted from 1. `start` is at
/// least 1 and `end` is not before it, so `{"start":10,"end":20}` names lines
/// 10 through 20 and `{"start":7,"end":7}` names line 7 alone.
#[cfg_attr(test, derive(ts_rs::TS), ts(as = "LineRangeFields"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(into = "LineRangeFields")]
#[schemars(with = "LineRangeFields")]
pub struct LineRange(verona_types::LineRange);

impl LineRange {
    /// Lines `start` through `end`, both included. `None` when `start` is 0
    /// or `end` is before `start`; deserializing refuses those too.
    ///
    /// ```
    /// use verona_protocol::command::LineRange;
    ///
    /// let lines = LineRange::new(10, 20).expect("a valid range");
    /// assert_eq!((lines.start(), lines.end()), (10, 20));
    /// assert_eq!(LineRange::new(0, 3), None);
    /// assert_eq!(LineRange::new(20, 10), None);
    /// ```
    #[must_use]
    pub const fn new(start: u64, end: u64) -> Option<Self> {
        let (Ok(start), Ok(end)) = (LineNumber::new(start), LineNumber::new(end)) else {
            return None;
        };
        match verona_types::LineRange::new(start, end) {
            Ok(lines) => Some(Self(lines)),
            Err(_) => None,
        }
    }

    /// The first line, counted from 1.
    #[must_use]
    pub const fn start(self) -> u64 {
        self.0.start().get()
    }

    /// The last line, counted from 1.
    #[must_use]
    pub const fn end(self) -> u64 {
        self.0.end().get()
    }
}

impl From<LineRange> for verona_types::LineRange {
    fn from(lines: LineRange) -> Self {
        lines.0
    }
}

/// The two integers that a [`LineRange`] serializes as. They also give the
/// schema and the TypeScript type.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(inline)]
struct LineRangeFields {
    /// The first line, counted from 1.
    #[schemars(range(min = 1))]
    start: u64,
    /// The last line, which is not before `start`.
    #[schemars(range(min = 1))]
    end: u64,
}

impl From<LineRange> for LineRangeFields {
    fn from(lines: LineRange) -> Self {
        Self {
            start: lines.start(),
            end: lines.end(),
        }
    }
}

impl<'de> Deserialize<'de> for LineRange {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// The unchecked wire form.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Unchecked {
            start: u64,
            end: u64,
        }
        let Unchecked { start, end } = Unchecked::deserialize(deserializer)?;
        Self::new(start, end).ok_or_else(|| {
            serde::de::Error::custom(format_args!(
                "line range {start}-{end} must start at line 1 or later and not end before it starts"
            ))
        })
    }
}

/// A session control: a setting a person can change while the session runs.
/// Tagged by `kind`.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Control {
    /// The role the session's main loop runs as, such as `main`.
    Role {
        /// The role's name.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "String")]
        role: RoleId,
    },
    /// Pin a role to a provider and model for the rest of the session,
    /// overriding preferences.
    ModelOverride {
        /// The role to pin, such as `main` or `summarizer`.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "String")]
        role: RoleId,
        /// The provider, such as `anthropic`.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "String")]
        provider: ProviderId,
        /// The model, as the provider names it.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "String")]
        model: ModelId,
        /// The reasoning effort, replacing any from preferences.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<Effort>,
    },
    /// Remove a role's model override, so preferences choose again.
    ClearModelOverride {
        /// The role.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "String")]
        role: RoleId,
    },
    /// How permissive the session is for tool calls no rule settles.
    PermissionMode {
        /// The mode.
        mode: PermissionMode,
    },
}

/// How much reasoning effort to ask of a model. A provider adapter maps each
/// level to the nearest one its API supports.
// The client protocol's mirror of `verona_types::ReasoningEffort`, kept
// here so that its JSON Schema and TypeScript binding are generated with
// the protocol. The two convert with `From`, level for level. This note is not
// a doc comment because the schema's description comes from those.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    /// No extended reasoning.
    None,
    /// The least reasoning a model offers while still reasoning.
    Minimal,
    /// Low effort: fast and cheap.
    Low,
    /// Medium effort.
    Medium,
    /// High effort.
    High,
    /// Extra-high effort for long-horizon work.
    Xhigh,
    /// The most effort a model offers.
    Max,
}

impl From<verona_types::ReasoningEffort> for Effort {
    fn from(effort: verona_types::ReasoningEffort) -> Self {
        use verona_types::ReasoningEffort as Shared;
        match effort {
            Shared::None => Self::None,
            Shared::Minimal => Self::Minimal,
            Shared::Low => Self::Low,
            Shared::Medium => Self::Medium,
            Shared::High => Self::High,
            Shared::Xhigh => Self::Xhigh,
            Shared::Max => Self::Max,
        }
    }
}

impl From<Effort> for verona_types::ReasoningEffort {
    fn from(effort: Effort) -> Self {
        match effort {
            Effort::None => Self::None,
            Effort::Minimal => Self::Minimal,
            Effort::Low => Self::Low,
            Effort::Medium => Self::Medium,
            Effort::High => Self::High,
            Effort::Xhigh => Self::Xhigh,
            Effort::Max => Self::Max,
        }
    }
}

/// How permissive a session is for tool calls that no rule settles.
///
/// Modes are spelled as in configuration: `default`, `accept-edits`, `plan`
/// and `bypass`.
// The client protocol's mirror of `verona_types::PermissionMode`, kept
// here so that its JSON Schema and TypeScript binding are generated with
// the protocol. The two convert with `From`, mode for mode. This note is not
// a doc comment because the schema's description comes from those.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum PermissionMode {
    /// Read-only tools run, and anything else asks unless a rule allows it.
    #[default]
    Default,
    /// Like `default`, and file edits inside the workspace run without
    /// asking.
    AcceptEdits,
    /// Read-only planning: a tool that is not read-only is denied.
    Plan,
    /// Everything runs unless a deny or ask rule covers it.
    Bypass,
}

impl From<verona_types::PermissionMode> for PermissionMode {
    fn from(mode: verona_types::PermissionMode) -> Self {
        use verona_types::PermissionMode as Shared;
        match mode {
            Shared::Default => Self::Default,
            Shared::AcceptEdits => Self::AcceptEdits,
            Shared::Plan => Self::Plan,
            Shared::Bypass => Self::Bypass,
        }
    }
}

impl From<PermissionMode> for verona_types::PermissionMode {
    fn from(mode: PermissionMode) -> Self {
        match mode {
            PermissionMode::Default => Self::Default,
            PermissionMode::AcceptEdits => Self::AcceptEdits,
            PermissionMode::Plan => Self::Plan,
            PermissionMode::Bypass => Self::Bypass,
        }
    }
}

/// A person's answer to an approval request. Tagged by `kind`.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ApprovalAnswer {
    /// Run this call, and ask again next time.
    AllowOnce,
    /// Run this call, and keep the request's suggested rule so the next
    /// identical call runs without asking. With no suggested rule, this is
    /// the same as allowing once.
    AllowAndRemember {
        /// Where to keep the rule.
        scope: RememberScope,
    },
    /// Refuse this call.
    Deny {
        /// What to tell the model, if anything.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

/// Where a remembered approval rule is kept.
///
/// Scopes are spelled as in configuration: `session`, `project`,
/// `shared-project` and `user`.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum RememberScope {
    /// For the rest of this session.
    Session,
    /// For this project, for this person only: in their personal settings
    /// for the project, which every worktree of it shares and which are
    /// never committed.
    Project,
    /// For everyone who works on this project: in the project's shared
    /// configuration, which is usually committed.
    SharedProject,
    /// For every project of this person.
    User,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::{Value, json};
    use verona_model::id::{IdGen, ScopeId, SequentialIdGen};

    use super::*;
    use crate::event::testing::{assert_valid_and_round_trips, schema_tags};

    /// One sample of every command, plus the nested variants.
    fn samples() -> Vec<ClientCommand> {
        let session: SessionId = SequentialIdGen::new().next_id();
        vec![
            ClientCommand::new(
                "cmd-1",
                Command::StartSession {
                    cwd: Some(PathBuf::from("/work/repo").try_into().unwrap()),
                    controls: vec![
                        Control::Role {
                            role: "main".into(),
                        },
                        Control::ModelOverride {
                            role: "main".into(),
                            provider: "anthropic".into(),
                            model: "claude-opus-5-5".into(),
                            effort: Some(Effort::Xhigh),
                        },
                        Control::PermissionMode {
                            mode: PermissionMode::Plan,
                        },
                    ],
                },
            ),
            ClientCommand::new("cmd-2", Command::ResumeSession { session }),
            ClientCommand::new(
                "cmd-3",
                Command::SendMessage {
                    session,
                    content: vec![
                        InputPart::text("What is in this screenshot?"),
                        InputPart::Image {
                            media_type: MediaType::IMAGE_PNG,
                            data: "iVBORw0KGgo=".into(),
                        },
                        InputPart::Attachment {
                            reference: "image.png".into(),
                        },
                        InputPart::AttachmentPath {
                            path: "/work/notes#L12".into(),
                            lines: None,
                        },
                        InputPart::AttachmentPath {
                            path: "/work/src/lib.rs".into(),
                            lines: LineRange::new(2, 7),
                        },
                    ],
                },
            ),
            ClientCommand::new("cmd-4", Command::Interrupt { session }),
            ClientCommand::new(
                "cmd-5",
                Command::AnswerApproval {
                    session,
                    approval: ApprovalId::new("toolu_01"),
                    answer: ApprovalAnswer::AllowAndRemember {
                        scope: RememberScope::Session,
                    },
                },
            ),
            ClientCommand::new(
                "cmd-6",
                Command::SetControl {
                    session,
                    control: Control::ClearModelOverride {
                        role: "main".into(),
                    },
                },
            ),
            ClientCommand::new(
                "cmd-7",
                Command::Shutdown {
                    session: Some(session),
                },
            ),
            ClientCommand::new(
                "cmd-8",
                Command::InvokeCommand {
                    session,
                    name: "review".into(),
                    arguments: vec!["main".into()],
                    input: None,
                    grants: vec!["read".into()],
                },
            ),
            ClientCommand::new(
                "cmd-9",
                Command::AnswerQuestion {
                    session,
                    operation: SequentialIdGen::new().next_id(),
                    answer: QuestionAnswer::Option { number: 2 },
                },
            ),
        ]
    }

    #[test]
    fn a_start_refuses_a_relative_working_directory_where_it_is_read() {
        let read = |cwd: &str| {
            serde_json::from_value::<Command>(json!({"type": "start_session", "cwd": cwd}))
        };
        for cwd in ["/work/repo", "/work/./repo/../repo/"] {
            let command = read(cwd).unwrap();
            assert_eq!(
                serde_json::to_value(command).unwrap(),
                json!({"type": "start_session", "cwd": cwd})
            );
        }
        for cwd in ["rel", "./rel", "~/rel", ""] {
            let error = read(cwd).unwrap_err().to_string();
            assert_eq!(error, format!("{cwd:?} is not an absolute path"));
        }
    }

    /// Commands that cover the nested variants the main samples leave out.
    fn more_samples() -> Vec<ClientCommand> {
        let session: SessionId = SequentialIdGen::new().next_id();
        let answer = |id: &str, answer| {
            ClientCommand::new(
                id,
                Command::AnswerApproval {
                    session,
                    approval: ApprovalId::new("toolu_02"),
                    answer,
                },
            )
        };
        let mut commands = vec![
            ClientCommand::new(
                "cmd-20",
                Command::StartSession {
                    cwd: None,
                    controls: Vec::new(),
                },
            ),
            ClientCommand::new("cmd-21", Command::Shutdown { session: None }),
            ClientCommand::new(
                "cmd-26",
                Command::AnswerQuestion {
                    session,
                    operation: SequentialIdGen::new().next_id(),
                    answer: QuestionAnswer::Text {
                        text: "Violet".into(),
                    },
                },
            ),
            answer("cmd-22", ApprovalAnswer::AllowOnce),
            answer(
                "cmd-25",
                ApprovalAnswer::AllowAndRemember {
                    scope: RememberScope::SharedProject,
                },
            ),
            answer("cmd-23", ApprovalAnswer::Deny { message: None }),
            answer(
                "cmd-24",
                ApprovalAnswer::Deny {
                    message: Some("Use the test runner instead.".into()),
                },
            ),
        ];
        for (n, mode) in [
            PermissionMode::Default,
            PermissionMode::AcceptEdits,
            PermissionMode::Bypass,
        ]
        .into_iter()
        .enumerate()
        {
            commands.push(ClientCommand::new(
                format!("cmd-3{n}"),
                Command::SetControl {
                    session,
                    control: Control::PermissionMode { mode },
                },
            ));
        }
        commands
    }

    fn command_schema() -> Value {
        serde_json::to_value(schemars::schema_for!(ClientCommand)).expect("schema serializes")
    }

    #[test]
    fn commands_serialize_as_snapshotted() {
        insta::assert_json_snapshot!("commands", samples());
    }

    #[test]
    fn json_schema_export_is_snapshotted() {
        insta::assert_json_snapshot!("client_command_schema", command_schema());
    }

    #[test]
    fn every_sample_matches_the_schema_and_round_trips() {
        let schema = command_schema();
        assert_valid_and_round_trips(&schema, &samples());
        assert_valid_and_round_trips(&schema, &more_samples());
    }

    #[test]
    fn samples_cover_every_command_type() {
        let seen: BTreeSet<String> = samples()
            .iter()
            .map(|command| command.command.kind().to_owned())
            .collect();
        assert_eq!(seen, schema_tags(&command_schema(), "Command", "type"));
    }

    #[test]
    fn kind_matches_the_serialized_type_tag() {
        for command in samples().into_iter().chain(more_samples()) {
            let json = serde_json::to_value(&command).expect("serializes");
            assert_eq!(json["command"]["type"], command.command.kind(), "{json}");
        }
    }

    #[test]
    fn session_names_the_target_session() {
        let session: SessionId = SequentialIdGen::new().next_id();
        for command in samples().into_iter().chain(more_samples()) {
            let expected = match &command.command {
                Command::StartSession { .. } | Command::Shutdown { session: None } => None,
                _ => Some(session),
            };
            assert_eq!(command.command.session(), expected, "{command:?}");
        }
    }

    #[test]
    fn permission_modes_are_spelled_as_in_configuration() {
        let names: Vec<Value> = [
            PermissionMode::Default,
            PermissionMode::AcceptEdits,
            PermissionMode::Plan,
            PermissionMode::Bypass,
        ]
        .iter()
        .map(|mode| serde_json::to_value(mode).expect("serializes"))
        .collect();
        assert_eq!(
            names,
            vec![
                json!("default"),
                json!("accept-edits"),
                json!("plan"),
                json!("bypass")
            ]
        );
        assert_eq!(PermissionMode::default(), PermissionMode::Default);
    }

    #[test]
    fn remember_scopes_are_spelled_as_in_configuration() {
        let names: Vec<Value> = [
            RememberScope::Session,
            RememberScope::Project,
            RememberScope::SharedProject,
            RememberScope::User,
        ]
        .iter()
        .map(|scope| serde_json::to_value(scope).expect("serializes"))
        .collect();
        assert_eq!(
            names,
            vec![
                json!("session"),
                json!("project"),
                json!("shared-project"),
                json!("user")
            ]
        );
    }

    #[test]
    fn a_session_id_of_the_wrong_kind_is_rejected() {
        let scope: ScopeId = SequentialIdGen::new().next_id();
        let json = json!({
            "id": "cmd-1",
            "command": {"type": "interrupt", "session": scope.to_string()},
        });
        assert!(serde_json::from_value::<ClientCommand>(json.clone()).is_err());
        assert!(!jsonschema::is_valid(&command_schema(), &json));
    }

    #[test]
    fn a_line_range_starts_at_line_one_and_does_not_end_before_it_starts() {
        let one = LineRange::new(7, 7).expect("one line");
        assert_eq!((one.start(), one.end()), (7, 7));
        let ten_to_twenty = r#"{"start":10,"end":20}"#;
        let range: LineRange = serde_json::from_str(ten_to_twenty).unwrap();
        assert_eq!(Some(range), LineRange::new(10, 20));
        assert_eq!(serde_json::to_string(&range).unwrap(), ten_to_twenty);
        let schema = command_schema();
        for (start, end) in [(0, 0), (0, 3), (20, 10)] {
            assert_eq!(LineRange::new(start, end), None);
            let part = json!({"kind": "attachment_path", "path": "a.rs",
                "lines": {"start": start, "end": end}});
            let error = serde_json::from_value::<InputPart>(part.clone()).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "line range {start}-{end} must start at line 1 or later and not end before it starts"
                )
            );
            let command = json!({"id": "cmd-1", "command": {"type": "send_message",
                "session": SequentialIdGen::new().next_id::<SessionId>().to_string(),
                "content": [part]}});
            // The schema states the lower bound; only the parser can order the ends.
            assert_eq!(jsonschema::is_valid(&schema, &command), start != 0);
        }
        let extra = json!({"start": 1, "end": 2, "column": 4});
        assert!(serde_json::from_value::<LineRange>(extra).is_err());
        // An invalid-params reply sends these texts to the client.
        for (lines, message) in [
            (
                json!(5),
                "invalid type: integer `5`, expected struct Unchecked",
            ),
            (json!({"start": 1}), "missing field `end`"),
        ] {
            let part = json!({"kind": "attachment_path", "path": "a.rs", "lines": lines});
            let error = serde_json::from_value::<InputPart>(part).unwrap_err();
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn a_literal_path_without_lines_keeps_its_earlier_wire_form() {
        let earlier = json!({"kind": "attachment_path", "path": "/w/notes#L12"});
        let part: InputPart = serde_json::from_value(earlier.clone()).unwrap();
        assert_eq!(
            part,
            InputPart::AttachmentPath {
                path: "/w/notes#L12".into(),
                lines: None
            }
        );
        assert_eq!(serde_json::to_value(&part).unwrap(), earlier);
    }

    #[test]
    fn an_unknown_command_type_is_rejected() {
        let json = json!({"id": "cmd-1", "command": {"type": "reboot"}});
        assert!(serde_json::from_value::<ClientCommand>(json.clone()).is_err());
        assert!(!jsonschema::is_valid(&command_schema(), &json));
    }

    #[test]
    fn effort_converts_level_for_level_with_the_same_wire_name() {
        for shared in verona_types::ReasoningEffort::ALL {
            let mirror = Effort::from(shared);
            assert_eq!(verona_types::ReasoningEffort::from(mirror), shared);
            assert_eq!(
                serde_json::to_value(mirror).unwrap(),
                serde_json::to_value(shared).unwrap()
            );
        }
    }

    #[test]
    fn permission_mode_converts_mode_for_mode_with_the_same_wire_name() {
        for shared in verona_types::PermissionMode::ALL {
            let mirror = PermissionMode::from(shared);
            assert_eq!(verona_types::PermissionMode::from(mirror), shared);
            assert_eq!(
                serde_json::to_value(mirror).unwrap(),
                serde_json::to_value(shared).unwrap()
            );
        }
    }

    /// The engine rejects an image part whose media type does not validate,
    /// but a recorded part must still read back with its bytes.
    #[test]
    fn an_image_part_keeps_any_media_type_text() {
        for text in ["image/PNG", "png"] {
            let json = format!(r#"{{"kind":"image","media_type":"{text}","data":"iVBORw0KGgo="}}"#);
            let part: InputPart = serde_json::from_str(&json).expect("the part reads");
            assert_eq!(serde_json::to_string(&part).expect("serializes"), json);
            let InputPart::Image { media_type, .. } = &part else {
                panic!("expected an image part");
            };
            assert_eq!(media_type.as_str(), text);
            assert_eq!(media_type.validate().is_ok(), text == "image/PNG");
        }
    }
}
