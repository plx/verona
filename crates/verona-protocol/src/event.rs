//! The events a client receives. Owned by #96: Client event model.
//!
//! A [`ClientEvent`] is durable, ephemeral, or a rejected command.
//!
//! - A **durable** event ([`DurableEvent`]) shows one journal event: a fact
//!   the harness recorded, such as a tool call finishing. It carries the
//!   session sequence number ([`Seq`]) of that journal event, so a client
//!   that reconnects can ask for everything after the last number it saw and
//!   miss nothing.
//! - An **ephemeral** event ([`EphemeralEvent`]) exists only on the live
//!   channel: text and reasoning deltas, tool progress, running token counts,
//!   transient notices and errors. It has no sequence number and is never
//!   replayed (spec 3.6).
//! - A **rejection** ([`Rejection`]) tells the client that submitted a
//!   command that the engine did not carry it out. It changed nothing, so
//!   there is nothing to record or replay.
//!
//! Nothing a client needs to rebuild the transcript is ephemeral. Deltas are
//! a preview: [`Durable::InvocationFinished`] carries the complete output, so
//! a replay shows each output part once, coalesced, where the live stream
//! showed its deltas and then the same finished event.
//!
//! # Sequence numbers
//!
//! Within a session, durable events reach a client in increasing sequence
//! order, each number at most once:
//!
//! - every durable event shows exactly one journal event, and a journal event
//!   yields at most one client event;
//! - numbers can skip, because not every journal event is shown to clients.
//!
//! So "after `n`" is always a clean place to resume, and a [`Cursor`] can drop
//! the overlap between a replay and the live stream by number alone.
//!
//! # Wire form
//!
//! Every type here serializes with serde and describes itself with
//! [`JsonSchema`], for the in-process API and the later wire protocol alike.
//! Field names and type tags are `snake_case`. The `delivery` field tells the
//! three kinds apart; the nested `event` object is tagged by `type`.
//!
//! ```
//! use serde_json::json;
//! use verona_model::id::{IdGen, InvocationId, SequentialIdGen, Seq, SessionId};
//! use verona_protocol::event::{ClientEvent, Durable, DurableEvent, Ephemeral, EphemeralEvent};
//!
//! let ids = SequentialIdGen::new();
//! let session: SessionId = ids.next_id();
//! let invocation: InvocationId = ids.next_id();
//!
//! let delta = ClientEvent::from(EphemeralEvent::new(
//!     session,
//!     Ephemeral::TextDelta { invocation, index: 0, text: "Hi".into() },
//! ));
//! assert_eq!(delta.seq(), None);
//! assert_eq!(
//!     serde_json::to_value(&delta)?,
//!     json!({
//!         "delivery": "ephemeral",
//!         "session": session.to_string(),
//!         "event": {
//!             "type": "text_delta",
//!             "invocation": invocation.to_string(),
//!             "index": 0,
//!             "text": "Hi",
//!         },
//!     })
//! );
//!
//! let resumed = ClientEvent::from(DurableEvent::new(
//!     session,
//!     Seq::new(7),
//!     ids.next_id(),
//!     1_765_000_000_000,
//!     Durable::SessionResumed {},
//! ));
//! assert_eq!(resumed.seq(), Some(Seq::new(7)));
//! # Ok::<(), serde_json::Error>(())
//! ```

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_model::id::{
    AttemptId, EventId, InvocationId, MessageId, OperationId, OutcomeId, ScopeId, Seq, SessionId,
};
use verona_model::scope::ClosureDisposition;

use crate::command::{ApprovalAnswer, CommandId, Control, Effort, InputPart, RememberScope};

/// Defines a string newtype for an id the protocol carries but does not
/// generate, such as one a client or a provider chose.
macro_rules! string_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[cfg_attr(test, derive(ts_rs::TS))]
        #[derive(
            Debug,
            Clone,
            PartialEq,
            Eq,
            PartialOrd,
            Ord,
            Hash,
            ::serde::Serialize,
            ::serde::Deserialize,
            ::schemars::JsonSchema,
        )]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// An id with the given text.
            #[must_use]
            pub fn new(id: impl Into<String>) -> Self {
                Self(id.into())
            }

            /// The id's text.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<&str> for $name {
            fn from(id: &str) -> Self {
                Self::new(id)
            }
        }

        impl From<String> for $name {
            fn from(id: String) -> Self {
                Self(id)
            }
        }
    };
}

pub(crate) use string_id;

/// JSON Schemas for the `verona-model` types that appear on the wire.
///
/// `verona-model` does no I/O and takes no schema dependency, so its types do
/// not implement [`JsonSchema`]. Each marker here describes one of them, for
/// use as `#[schemars(with = "...")]`. The descriptions match the text form
/// that `verona-model` serializes.
pub(crate) mod model_schema {
    use super::{Cow, JsonSchema, Schema, SchemaGenerator, json_schema};

    /// Defines a schema marker for a generated id type.
    macro_rules! id_schema {
        ($(#[$meta:meta])* $marker:ident, $name:literal, $prefix:literal) => {
            $(#[$meta])*
            #[derive(Debug)]
            pub(crate) struct $marker;

            impl JsonSchema for $marker {
                fn schema_name() -> Cow<'static, str> {
                    Cow::Borrowed($name)
                }

                fn json_schema(_: &mut SchemaGenerator) -> Schema {
                    json_schema!({
                        "type": "string",
                        "pattern": concat!("^", $prefix, "_[0-9a-f]{32}$"),
                        "description": concat!(
                            "A `", $name, "`: `", $prefix,
                            "_` followed by 32 lowercase hex digits."
                        ),
                    })
                }
            }
        };
    }

    id_schema!(
        /// [`SessionId`](verona_model::id::SessionId).
        SessionIdSchema,
        "SessionId",
        "ses"
    );
    id_schema!(
        /// [`EventId`](verona_model::id::EventId).
        EventIdSchema,
        "EventId",
        "evt"
    );
    id_schema!(
        /// [`ScopeId`](verona_model::id::ScopeId).
        ScopeIdSchema,
        "ScopeId",
        "scp"
    );
    id_schema!(
        /// [`AttemptId`](verona_model::id::AttemptId).
        AttemptIdSchema,
        "AttemptId",
        "att"
    );
    id_schema!(
        /// [`OutcomeId`](verona_model::id::OutcomeId).
        OutcomeIdSchema,
        "OutcomeId",
        "out"
    );
    id_schema!(
        /// [`InvocationId`](verona_model::id::InvocationId).
        InvocationIdSchema,
        "InvocationId",
        "inv"
    );
    id_schema!(
        /// [`OperationId`](verona_model::id::OperationId).
        OperationIdSchema,
        "OperationId",
        "opn"
    );
    id_schema!(
        /// [`MessageId`](verona_model::id::MessageId).
        MessageIdSchema,
        "MessageId",
        "msg"
    );

    /// [`Seq`](verona_model::id::Seq): a plain non-negative number.
    #[derive(Debug)]
    pub(crate) struct SeqSchema;

    impl JsonSchema for SeqSchema {
        fn schema_name() -> Cow<'static, str> {
            Cow::Borrowed("Seq")
        }

        fn json_schema(_: &mut SchemaGenerator) -> Schema {
            json_schema!({
                "type": "integer",
                "minimum": 0,
                "description": "A session sequence number: the order in which the harness \
                    committed the session's events. The first event is 1.",
            })
        }
    }
}

use model_schema::{
    AttemptIdSchema, EventIdSchema, InvocationIdSchema, MessageIdSchema, OperationIdSchema,
    OutcomeIdSchema, ScopeIdSchema, SeqSchema, SessionIdSchema,
};

string_id!(
    /// The provider's id for one tool call, such as `toolu_01A…`. The model
    /// uses it to match a result to its call.
    ToolCallId
);

string_id!(
    /// Identifies one approval request. The answer names the same id.
    ApprovalId
);

/// One event a client receives: durable, ephemeral, or a rejected command.
///
/// Serialized with a `delivery` field of `"durable"`, `"ephemeral"` or
/// `"rejected"`.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "delivery", rename_all = "snake_case")]
pub enum ClientEvent {
    /// A recorded fact. Replayed when a client catches up.
    Durable(DurableEvent),
    /// A live-only update. Never replayed.
    Ephemeral(EphemeralEvent),
    /// A command the engine did not carry out. Sent to the client that
    /// submitted it, and never replayed.
    Rejected(Rejection),
}

impl ClientEvent {
    /// The session the event belongs to. `None` only for the rejection of a
    /// command that names no session, such as a `start_session`.
    #[must_use]
    pub const fn session(&self) -> Option<SessionId> {
        match self {
            Self::Durable(event) => Some(event.session),
            Self::Ephemeral(event) => Some(event.session),
            Self::Rejected(rejection) => rejection.session,
        }
    }

    /// The sequence number of a durable event, or `None` for any other.
    #[must_use]
    pub const fn seq(&self) -> Option<Seq> {
        match self {
            Self::Durable(event) => Some(event.seq),
            Self::Ephemeral(_) | Self::Rejected(_) => None,
        }
    }

    /// Whether the event is durable, and so is replayed on catch-up.
    #[must_use]
    pub const fn is_durable(&self) -> bool {
        matches!(self, Self::Durable(_))
    }

    /// The `type` tag of the nested event, such as `"text_delta"`, or
    /// `"rejected"` for a rejected command.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Durable(event) => event.event.kind(),
            Self::Ephemeral(event) => event.event.kind(),
            Self::Rejected(_) => "rejected",
        }
    }
}

impl From<DurableEvent> for ClientEvent {
    fn from(event: DurableEvent) -> Self {
        Self::Durable(event)
    }
}

impl From<EphemeralEvent> for ClientEvent {
    fn from(event: EphemeralEvent) -> Self {
        Self::Ephemeral(event)
    }
}

impl From<Rejection> for ClientEvent {
    fn from(rejection: Rejection) -> Self {
        Self::Rejected(rejection)
    }
}

/// A command the engine did not carry out, and why.
///
/// A rejected command changed nothing and recorded nothing. A command that
/// creates a session, such as a `start_session` with a working directory
/// that does not exist, is rejected before any session exists, so the
/// rejection names no session.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Rejection {
    /// The command.
    pub command: CommandId,
    /// The session the command named, if it named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(as = "Option<String>"))]
    #[schemars(with = "Option<SessionIdSchema>")]
    pub session: Option<SessionId>,
    /// Why the engine rejected it.
    pub error: ErrorInfo,
}

impl Rejection {
    /// A rejection of `command`, which named `session` if it named one.
    #[must_use]
    pub const fn new(command: CommandId, session: Option<SessionId>, error: ErrorInfo) -> Self {
        Self {
            command,
            session,
            error,
        }
    }
}

/// A durable event: one recorded journal event, as a client sees it.
///
/// The envelope fields follow the journal's (spec 3.2): the session, the
/// sequence number, the event id, when it was recorded, and the client
/// command that caused it.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DurableEvent {
    /// The session the event belongs to.
    #[cfg_attr(test, ts(as = "String"))]
    #[schemars(with = "SessionIdSchema")]
    pub session: SessionId,
    /// The sequence number of the journal event this shows. Resume after it.
    #[cfg_attr(test, ts(as = "u64"))]
    #[schemars(with = "SeqSchema")]
    pub seq: Seq,
    /// The id of the journal event this shows.
    #[cfg_attr(test, ts(as = "String"))]
    #[schemars(with = "EventIdSchema")]
    pub id: EventId,
    /// When the harness recorded the event, in milliseconds since the Unix
    /// epoch. Display only: order comes from `seq`.
    pub recorded_at_ms: i64,
    /// The client command that caused the event, when one did. A client
    /// matches its commands to their effects through it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<CommandId>,
    /// What happened.
    pub event: Durable,
}

impl DurableEvent {
    /// A durable event that no client command caused.
    #[must_use]
    pub const fn new(
        session: SessionId,
        seq: Seq,
        id: EventId,
        recorded_at_ms: i64,
        event: Durable,
    ) -> Self {
        Self {
            session,
            seq,
            id,
            recorded_at_ms,
            command: None,
            event,
        }
    }

    /// Records the client command that caused the event.
    #[must_use]
    pub fn with_command(mut self, command: CommandId) -> Self {
        self.command = Some(command);
        self
    }
}

/// An ephemeral event: a live-only update.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EphemeralEvent {
    /// The session the event belongs to.
    #[cfg_attr(test, ts(as = "String"))]
    #[schemars(with = "SessionIdSchema")]
    pub session: SessionId,
    /// What happened.
    pub event: Ephemeral,
}

impl EphemeralEvent {
    /// An ephemeral event for `session`.
    #[must_use]
    pub const fn new(session: SessionId, event: Ephemeral) -> Self {
        Self { session, event }
    }
}

/// A recorded fact, as a client sees it. Tagged by `type`.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Durable {
    /// The session was created. Its starting configuration follows as
    /// separate events, such as [`Durable::ControlChanged`] (spec 3.1).
    SessionStarted {},
    /// The session was resumed from its journal. Anything that changed
    /// since it last ran follows as separate events, such as notices.
    SessionResumed {},
    /// The session stopped running. Resuming it later records
    /// [`Durable::SessionResumed`].
    SessionEnded {
        /// Why it stopped.
        reason: EndReason,
    },
    /// A user message was durably received. Whether and when the model sees
    /// it are separate facts (spec 12.3).
    MessageReceived {
        /// The message's id.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "MessageIdSchema")]
        message: MessageId,
        /// The message, in order.
        content: Vec<InputPart>,
    },
    /// A message arrived from a peer session with the sender's original stable ID.
    PeerMessageReceived {
        /// The message ID shared by both journals.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "MessageIdSchema")]
        message: MessageId,
        /// The sending session.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "SessionIdSchema")]
        sender: SessionId,
        /// Its message.sent event when the source was recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(as = "Option<String>"))]
        #[schemars(with = "Option<EventIdSchema>")]
        origin: Option<EventId>,
        /// The message this answers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(as = "Option<String>"))]
        #[schemars(with = "Option<MessageIdSchema>")]
        in_reply_to: Option<MessageId>,
        /// The received message in order.
        content: Vec<InputPart>,
    },
    /// A session control took effect, from a client command or the
    /// session's starting configuration.
    ControlChanged {
        /// The control and its new value.
        control: Control,
    },
    /// The harness sent a request to a model.
    InvocationStarted {
        /// The invocation's id. Deltas and the finished event name it.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "InvocationIdSchema")]
        invocation: InvocationId,
        /// The scope attempt the invocation works for, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(as = "Option<String>"))]
        #[schemars(with = "Option<AttemptIdSchema>")]
        attempt: Option<AttemptId>,
        /// The role the model serves, such as `main`.
        role: String,
        /// The provider, such as `anthropic`.
        provider: String,
        /// The model, as the provider names it.
        model: String,
        /// The reasoning effort asked of the model, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<Effort>,
    },
    /// A model request ended. `output` holds everything the model produced,
    /// coalesced: after an interruption or a failure, what arrived before it.
    InvocationFinished {
        /// The invocation's id.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "InvocationIdSchema")]
        invocation: InvocationId,
        /// How it ended.
        outcome: InvocationOutcome,
        /// The output parts, indexed as the deltas were.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        output: Vec<OutputPart>,
        /// The invocation's token counts.
        #[serde(default)]
        #[cfg_attr(test, ts(optional, as = "Option<_>"))]
        usage: Usage,
    },
    /// The harness took up a tool call: it will check permissions, perhaps
    /// ask for approval, and run it.
    ToolCallStarted {
        /// The operation that tracks the call.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "OperationIdSchema")]
        operation: OperationId,
        /// The invocation whose output made the call.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "InvocationIdSchema")]
        invocation: InvocationId,
        /// The provider's id for the call.
        call: ToolCallId,
        /// The tool's full name.
        tool: String,
        /// The arguments the model gave, as JSON matching the tool's input
        /// schema.
        arguments: Value,
    },
    /// A tool call ended, with what the model was told and what a client
    /// should show.
    ToolCallFinished {
        /// The operation that tracked the call.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "OperationIdSchema")]
        operation: OperationId,
        /// How it ended.
        status: ToolCallStatus,
        /// The result.
        result: ToolOutput,
    },
    /// A tool call needs a person's approval. Answer it with an
    /// `answer_approval` command.
    ApprovalRequested(ApprovalRequest),
    /// An approval request was settled.
    ApprovalResolved(ApprovalResolution),
    /// A scope attempt opened: a goal the agent is now working on.
    ScopeEntered {
        /// The scope: the goal.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "ScopeIdSchema")]
        scope: ScopeId,
        /// The attempt: this execution of the goal.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "AttemptIdSchema")]
        attempt: AttemptId,
        /// The attempt this one runs inside, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(as = "Option<String>"))]
        #[schemars(with = "Option<AttemptIdSchema>")]
        parent_attempt: Option<AttemptId>,
        /// The earlier attempt of the same scope this one retries, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(as = "Option<String>"))]
        #[schemars(with = "Option<AttemptIdSchema>")]
        retry_of: Option<AttemptId>,
        /// The goal's text.
        goal: String,
    },
    /// A scope attempt closed. When a transition closes several attempts at
    /// once, each closure is its own journal event and its own client event.
    ScopeClosed {
        /// The attempt's scope.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "ScopeIdSchema")]
        scope: ScopeId,
        /// The attempt that closed.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "AttemptIdSchema")]
        attempt: AttemptId,
        /// How it ended.
        disposition: Disposition,
        /// The outcome it produced, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(as = "Option<String>"))]
        #[schemars(with = "Option<OutcomeIdSchema>")]
        outcome: Option<OutcomeId>,
        /// A one-line summary of the outcome, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        headline: Option<String>,
    },
    /// A notice the harness recorded, such as "project instructions changed
    /// since this session last ran".
    Notice(Notice),
}

impl Durable {
    /// The `type` tag this event serializes with, such as `"tool_call_started"`.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::SessionStarted {} => "session_started",
            Self::SessionResumed {} => "session_resumed",
            Self::SessionEnded { .. } => "session_ended",
            Self::MessageReceived { .. } => "message_received",
            Self::PeerMessageReceived { .. } => "peer_message_received",
            Self::ControlChanged { .. } => "control_changed",
            Self::InvocationStarted { .. } => "invocation_started",
            Self::InvocationFinished { .. } => "invocation_finished",
            Self::ToolCallStarted { .. } => "tool_call_started",
            Self::ToolCallFinished { .. } => "tool_call_finished",
            Self::ApprovalRequested(_) => "approval_requested",
            Self::ApprovalResolved(_) => "approval_resolved",
            Self::ScopeEntered { .. } => "scope_entered",
            Self::ScopeClosed { .. } => "scope_closed",
            Self::Notice(_) => "notice",
        }
    }
}

/// A live-only update, as a client sees it. Tagged by `type`.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Ephemeral {
    /// An output block opened. The part carries any initial content, such
    /// as a tool call's id and name, before its first delta.
    BlockStarted {
        /// The invocation producing the block.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "InvocationIdSchema")]
        invocation: InvocationId,
        /// The block's position in the finished output.
        index: u32,
        /// The block as it arrived.
        part: OutputPart,
    },
    /// An output block closed. Other blocks can still be open.
    BlockStopped {
        /// The invocation producing the block.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "InvocationIdSchema")]
        invocation: InvocationId,
        /// The block's position in the finished output.
        index: u32,
    },
    /// A fragment of the JSON arguments for a tool call.
    ToolArgumentsDelta {
        /// The invocation producing the call.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "InvocationIdSchema")]
        invocation: InvocationId,
        /// The tool call's block.
        index: u32,
        /// The fragment, which can end in the middle of a JSON token.
        json: String,
    },
    /// More text for a numbered part of a provider's reasoning summary.
    ReasoningSummaryDelta {
        /// The invocation producing the summary.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "InvocationIdSchema")]
        invocation: InvocationId,
        /// The reasoning block.
        index: u32,
        /// The summary part in that block.
        part: usize,
        /// The new text.
        text: String,
    },
    /// More text for an output part.
    TextDelta {
        /// The invocation producing it.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "InvocationIdSchema")]
        invocation: InvocationId,
        /// The output part the text extends: its index in the finished
        /// event's `output`.
        index: u32,
        /// The new text.
        text: String,
    },
    /// More reasoning text for an output part.
    ReasoningDelta {
        /// The invocation producing it.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "InvocationIdSchema")]
        invocation: InvocationId,
        /// The output part the text extends: its index in the finished
        /// event's `output`.
        index: u32,
        /// The new text.
        text: String,
    },
    /// A running tool reported progress. The fields follow MCP progress
    /// notifications.
    ToolCallProgress {
        /// The operation running the call.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "OperationIdSchema")]
        operation: OperationId,
        /// How much is done. It increases with each update.
        progress: f64,
        /// The total amount, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total: Option<f64>,
        /// A short message, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// Token counts for a running invocation so far. The finished event
    /// carries the final counts.
    UsageUpdated {
        /// The invocation.
        #[cfg_attr(test, ts(as = "String"))]
        #[schemars(with = "InvocationIdSchema")]
        invocation: InvocationId,
        /// Its counts so far.
        usage: Usage,
    },
    /// A notice that is not recorded, such as "rate limited, retrying in 5
    /// seconds".
    Notice(Notice),
    /// Something in the session failed that no durable event records and
    /// no command caused. A command's failure is a [`Rejection`] instead.
    Error {
        /// What went wrong.
        error: ErrorInfo,
    },
}

impl Ephemeral {
    /// The `type` tag this event serializes with, such as `"text_delta"`.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::BlockStarted { .. } => "block_started",
            Self::BlockStopped { .. } => "block_stopped",
            Self::ToolArgumentsDelta { .. } => "tool_arguments_delta",
            Self::ReasoningSummaryDelta { .. } => "reasoning_summary_delta",
            Self::TextDelta { .. } => "text_delta",
            Self::ReasoningDelta { .. } => "reasoning_delta",
            Self::ToolCallProgress { .. } => "tool_call_progress",
            Self::UsageUpdated { .. } => "usage_updated",
            Self::Notice(_) => "notice",
            Self::Error { .. } => "error",
        }
    }
}

/// Why a session stopped running.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum EndReason {
    /// A client asked it to shut down.
    Shutdown,
    /// It could not go on.
    Failed {
        /// What went wrong.
        error: ErrorInfo,
    },
}

/// How a model request ended.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum InvocationOutcome {
    /// The model finished its response.
    Completed {
        /// Why the model stopped.
        stop: StopReason,
    },
    /// A client interrupted it. The output is what arrived before that.
    Interrupted,
    /// It failed. The output is what arrived before that.
    Failed {
        /// What went wrong.
        error: ErrorInfo,
    },
}

/// Why a model stopped.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum StopReason {
    /// The model finished its turn.
    EndTurn,
    /// The model wants tool results before it continues.
    ToolUse,
    /// The output limit was reached.
    MaxOutputTokens,
    /// The model generated a stop sequence.
    StopSequence {
        /// The sequence, when the provider reports it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sequence: Option<String>,
    },
    /// The provider paused a long turn, and the harness will continue it.
    Pause,
    /// The model declined to continue.
    Refusal,
    /// A content filter stopped the response.
    ContentFilter,
    /// The response filled the model's context window.
    ContextWindowExceeded,
    /// A reason this protocol does not name, as the provider spelled it.
    Other {
        /// The provider's name for the reason.
        name: String,
    },
}

/// One part of a model's output, complete.
///
/// The parts are in output order, and the deltas' `index` counts them.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum OutputPart {
    /// Text for the person.
    Text {
        /// The text.
        text: String,
    },
    /// The model's reasoning, or the provider's summary of it.
    Reasoning {
        /// The readable text. Empty when the provider sent only redacted or
        /// encrypted reasoning.
        text: String,
        /// Whether the provider withheld some or all of the reasoning.
        #[serde(default, skip_serializing_if = "is_false")]
        redacted: bool,
    },
    /// A tool call. [`Durable::ToolCallStarted`] follows with its operation.
    ToolCall {
        /// The provider's id for the call.
        call: ToolCallId,
        /// The tool's full name.
        tool: String,
        /// The arguments, as JSON matching the tool's input schema.
        arguments: Value,
    },
    /// Output this protocol does not describe yet, such as a call to a tool
    /// the provider runs. It keeps the indices of later parts aligned.
    Other {
        /// The canonical content block type, such as `server_tool_call`.
        block_type: String,
    },
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
const fn is_false(value: &bool) -> bool {
    !*value
}

/// Token counts for one invocation.
///
/// A count is absent when the provider did not report it, which is not the
/// same as zero.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, JsonSchema)]
pub struct Usage {
    /// Input tokens processed without the cache: neither read from it nor
    /// written to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// Generated tokens, reasoning included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    /// Input tokens read from the prompt cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    /// Input tokens written to the prompt cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    /// The part of `output_tokens` spent on reasoning, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

impl Usage {
    /// All input tokens: uncached, read from the cache, and written to it.
    #[must_use]
    pub fn total_input_tokens(&self) -> u64 {
        [
            self.input_tokens,
            self.cache_read_tokens,
            self.cache_write_tokens,
        ]
        .into_iter()
        .flatten()
        .fold(0, u64::saturating_add)
    }
}

/// How a tool call ended.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolCallStatus {
    /// The tool ran and succeeded.
    Succeeded,
    /// The tool ran, or tried to, and failed. The result explains why to the
    /// model.
    Failed,
    /// Permissions or a person refused the call, so it did not run.
    Denied,
    /// The call was cancelled, for example by an interrupt.
    Cancelled,
    /// The harness stopped waiting and cannot establish the external outcome.
    /// A later reconciliation can report the same operation's actual result.
    Unknown,
}

/// What a tool call returned: the content the model saw, and what a client
/// should show.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct ToolOutput {
    /// The model-facing content, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ToolContent>,
    /// A machine-readable value, matching the tool's output schema when it
    /// declares one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured: Option<Value>,
    /// A rendering for the client only, such as a diff. The model never sees
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rendering: Option<Rendering>,
}

impl ToolOutput {
    /// An output with one text block and nothing else.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ToolContent::Text { text: text.into() }],
            ..Self::default()
        }
    }

    /// Sets the client rendering.
    #[must_use]
    pub fn with_rendering(mut self, rendering: Rendering) -> Self {
        self.rendering = Some(rendering);
        self
    }
}

/// One block of the model-facing content of a tool result.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolContent {
    /// Plain text.
    Text {
        /// The text.
        text: String,
    },
    /// An image.
    Image {
        /// The IANA media type, such as `image/png`.
        media_type: String,
        /// The image bytes, base64-encoded.
        data: String,
    },
    /// An inline document, base64-encoded.
    Document {
        /// The document's media type.
        media_type: String,
        /// The bytes of the returned document.
        data: String,
        /// The display filename.
        title: String,
    },
}

/// A client-facing rendering of a tool result.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Rendering {
    /// Plain text.
    Text {
        /// The text.
        text: String,
    },
    /// Markdown.
    Markdown {
        /// The Markdown source.
        text: String,
    },
    /// Changes to one or more files.
    Diff {
        /// One entry per changed file, in the order the tool made them.
        files: Vec<FileDiff>,
    },
}

/// The change to one file, as a unified diff.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileDiff {
    /// The file's path as the tool reported it.
    pub path: String,
    /// The change in unified diff format.
    pub unified: String,
}

/// The question a client puts to a person about one tool call.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ApprovalRequest {
    /// The request's id. The answer names it.
    pub approval: ApprovalId,
    /// The operation the call runs as.
    #[cfg_attr(test, ts(as = "String"))]
    #[schemars(with = "OperationIdSchema")]
    pub operation: OperationId,
    /// The tool's full name.
    pub tool: String,
    /// What the call does, in brief: its command line, the paths it touches,
    /// or its arguments as compact JSON.
    pub summary: String,
    /// Why the harness asked.
    pub reason: ApprovalReason,
    /// The harness's explanation, such as
    /// ``ask: no rule matched and `Bash` is not read-only``.
    pub explanation: String,
    /// The allow rule that remembering the approval would add, in rule
    /// syntax, such as `allow Bash(command "cargo test")`. When absent, no
    /// rule could cover exactly this call, so a client should offer only
    /// allowing once and denying.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_rule: Option<String>,
}

/// Why the harness asked for approval.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ApprovalReason {
    /// An ask rule matched the call.
    Rule {
        /// The rule, in rule syntax.
        rule: String,
        /// The configuration layer the rule came from.
        layer: RuleLayer,
    },
    /// No rule matched, and the tool is not read-only.
    NotReadOnly,
}

/// The configuration layer a permission rule came from, spelled as in
/// configuration.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum RuleLayer {
    /// Policy set by an administrator.
    Managed,
    /// Rules given on the command line for one run.
    Flags,
    /// Rules remembered from approvals in this session.
    Session,
    /// The project's local, uncommitted configuration, for one checkout.
    Local,
    /// The person's own configuration for this project, kept outside it and
    /// shared by every worktree of it.
    Personal,
    /// The project's shared configuration.
    Project,
    /// The user's own configuration.
    User,
    /// Rules Verona ships with.
    Builtin,
}

/// The settled answer to an approval request.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ApprovalResolution {
    /// The request's id.
    pub approval: ApprovalId,
    /// The answer that applies. A fallback denial carries a message saying
    /// why no one answered.
    pub answer: ApprovalAnswer,
    /// Who answered.
    pub source: ApprovalSource,
    /// The rule added because the person chose to remember, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remembered: Option<RememberedRule>,
}

/// Who settled an approval request.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ApprovalSource {
    /// A person answered through a client.
    Person,
    /// No client can answer approvals, so the configured fallback applied.
    Headless,
    /// No one answered in time, so the configured fallback applied.
    TimedOut {
        /// The timeout that passed, in milliseconds.
        after_ms: u64,
    },
    /// The client could not ask anyone, so the configured fallback applied.
    Unavailable {
        /// The client's reason.
        reason: String,
    },
}

/// A rule added because a person chose to remember an approval.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RememberedRule {
    /// Where the rule is kept.
    pub scope: RememberScope,
    /// The allow rule, in rule syntax.
    pub rule: String,
}

/// How a scope attempt ended (spec 6.1). This describes execution and
/// control flow, not whether the goal's answer was good news.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Disposition {
    /// It finished normally.
    Completed,
    /// It failed.
    Failed,
    /// It was given up.
    Abandoned,
    /// An unwind passed through it on the way to a receiving attempt.
    Unwound,
    /// A successor scope with a revised goal replaced it.
    Superseded,
    /// A successor attempt carries its work forward.
    Continued,
}

// Every variant is named, so a disposition added to the data model fails to
// compile here until the protocol can carry it.
impl From<ClosureDisposition> for Disposition {
    fn from(disposition: ClosureDisposition) -> Self {
        match disposition {
            ClosureDisposition::Completed => Self::Completed,
            ClosureDisposition::Failed => Self::Failed,
            ClosureDisposition::Abandoned => Self::Abandoned,
            ClosureDisposition::Unwound => Self::Unwound,
            ClosureDisposition::Superseded => Self::Superseded,
            ClosureDisposition::Continued => Self::Continued,
        }
    }
}

/// A notice for the person.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Notice {
    /// How prominent it is.
    pub level: NoticeLevel,
    /// The text.
    pub text: String,
}

impl Notice {
    /// An informational notice.
    #[must_use]
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            level: NoticeLevel::Info,
            text: text.into(),
        }
    }

    /// A warning.
    #[must_use]
    pub fn warning(text: impl Into<String>) -> Self {
        Self {
            level: NoticeLevel::Warning,
            text: text.into(),
        }
    }
}

/// How prominent a notice is.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    /// For information.
    Info,
    /// Something the person should look at.
    Warning,
}

/// What went wrong.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ErrorInfo {
    /// The kind of failure.
    pub kind: ErrorKind,
    /// A human-readable message.
    pub message: String,
    /// The provider's request id, for a provider failure that has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

impl ErrorInfo {
    /// An error of `kind` with `message`.
    #[must_use]
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            request_id: None,
        }
    }

    /// Sets the provider's request id.
    #[must_use]
    pub fn with_request_id(mut self, request_id: impl Into<String>) -> Self {
        self.request_id = Some(request_id.into());
        self
    }
}

/// The kind of a failure.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorKind {
    /// A command was malformed or not valid in the session's state.
    InvalidCommand,
    /// A command named a session the engine does not know.
    UnknownSession,
    /// A command answered an approval request that is not pending.
    UnknownApproval,
    /// The requested role could not be resolved to a usable provider, model and settings.
    RoleResolution,
    /// The provider rejected the credentials.
    Auth,
    /// The provider is limiting this account's requests.
    RateLimited,
    /// The provider is temporarily over capacity.
    Overloaded,
    /// The provider rejected the request as malformed.
    InvalidRequest,
    /// The request is longer than the model's context window.
    ContextTooLong,
    /// The connection to the provider failed or timed out.
    Network,
    /// The provider failed on its side.
    Provider,
    /// Reading or writing the session's store failed.
    Storage,
    /// A failure inside the harness.
    Internal,
}

/// Tracks how far a client has read one session's durable events, so it can
/// resume after a disconnect without showing anything twice.
///
/// On reconnect, ask for the durable events after [`Cursor::last`] and
/// subscribe to the live stream. The two can overlap; pass every event to
/// [`Cursor::observe`] and show only those it accepts.
///
/// ```
/// use verona_model::id::{IdGen, SequentialIdGen, Seq};
/// use verona_protocol::event::{ClientEvent, Cursor, Durable, DurableEvent};
///
/// let ids = SequentialIdGen::new();
/// let session = ids.next_id();
/// let event = |seq| -> ClientEvent {
///     DurableEvent::new(session, Seq::new(seq), ids.next_id(), 0, Durable::SessionResumed {})
///         .into()
/// };
///
/// let mut cursor = Cursor::new(session);
/// assert!(cursor.observe(&event(1)));
/// assert!(cursor.observe(&event(3)));
/// assert_eq!(cursor.last(), Seq::new(3));
///
/// // A replay after a reconnect repeats what was already shown.
/// assert!(!cursor.observe(&event(3)));
/// assert!(cursor.observe(&event(4)));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    session: SessionId,
    last: Seq,
}

impl Cursor {
    /// A cursor for `session` that has seen nothing.
    #[must_use]
    pub const fn new(session: SessionId) -> Self {
        Self::after(session, Seq::ZERO)
    }

    /// A cursor for `session` that has seen everything through `last`.
    #[must_use]
    pub const fn after(session: SessionId, last: Seq) -> Self {
        Self { session, last }
    }

    /// The session this cursor reads.
    #[must_use]
    pub const fn session(&self) -> SessionId {
        self.session
    }

    /// The highest sequence number seen. Catch up from after it.
    #[must_use]
    pub const fn last(&self) -> Seq {
        self.last
    }

    /// Whether to show `event`, advancing past it if it is durable.
    ///
    /// Accepts an ephemeral event or a rejection for this session, and a
    /// durable event numbered after the last seen. Turns down a durable event
    /// already seen, and any event for another session or for none, such as
    /// the rejection of a `start_session`; match those to commands by id.
    pub fn observe(&mut self, event: &ClientEvent) -> bool {
        if event.session() != Some(self.session) {
            return false;
        }
        match event.seq() {
            None => true,
            Some(seq) if seq > self.last => {
                self.last = seq;
                true
            }
            Some(_) => false,
        }
    }
}

/// Helpers that the event and command tests share.
#[cfg(test)]
pub(crate) mod testing {
    use std::collections::BTreeSet;

    use serde::Serialize;
    use serde::de::DeserializeOwned;
    use serde_json::Value;

    /// The values of the `tag` property across the `oneOf` variants of the
    /// definition `def` in `schema`: the type tags the schema allows.
    pub(crate) fn schema_tags(schema: &Value, def: &str, tag: &str) -> BTreeSet<String> {
        let variants = schema["$defs"][def]["oneOf"]
            .as_array()
            .unwrap_or_else(|| panic!("`{def}` is a oneOf in the schema"));
        variants
            .iter()
            .map(|variant| {
                variant["properties"][tag]["const"]
                    .as_str()
                    .unwrap_or_else(|| panic!("a `{def}` variant has a `{tag}` const: {variant}"))
                    .to_owned()
            })
            .collect()
    }

    /// Checks that every sample matches `schema` and survives a serde round
    /// trip unchanged.
    pub(crate) fn assert_valid_and_round_trips<T>(schema: &Value, samples: &[T])
    where
        T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let validator = jsonschema::validator_for(schema).expect("the schema compiles");
        for sample in samples {
            let json = serde_json::to_value(sample).expect("serializes");
            let errors: Vec<String> = validator
                .iter_errors(&json)
                .map(|error| format!("{error} at {}", error.instance_path()))
                .collect();
            assert!(
                errors.is_empty(),
                "{json} does not match the schema: {errors:?}"
            );
            let back: T = serde_json::from_value(json).expect("deserializes");
            assert_eq!(&back, sample);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::{Value, json};
    use verona_model::id::{IdGen, SequentialIdGen};

    use super::testing::{assert_valid_and_round_trips, schema_tags};
    use super::*;
    use crate::command::PermissionMode;

    /// Deterministic ids for the samples.
    struct Ids {
        session: SessionId,
        invocation: InvocationId,
        operation: OperationId,
        scope: ScopeId,
        attempt: AttemptId,
        parent: AttemptId,
        idgen: SequentialIdGen,
    }

    impl Ids {
        fn new() -> Self {
            let idgen = SequentialIdGen::new();
            Self {
                session: idgen.next_id(),
                invocation: idgen.next_id(),
                operation: idgen.next_id(),
                scope: idgen.next_id(),
                attempt: idgen.next_id(),
                parent: idgen.next_id(),
                idgen,
            }
        }

        fn durable(&self, seq: u64, event: Durable) -> ClientEvent {
            let recorded_at_ms = 1_765_000_000_000 + i64::try_from(seq).expect("small");
            DurableEvent::new(
                self.session,
                Seq::new(seq),
                self.idgen.next_id(),
                recorded_at_ms,
                event,
            )
            .into()
        }

        fn ephemeral(&self, event: Ephemeral) -> ClientEvent {
            EphemeralEvent::new(self.session, event).into()
        }
    }

    /// One sample of every event, in the order a session might produce them.
    #[expect(
        clippy::too_many_lines,
        reason = "one literal per event type reads best as a single list"
    )]
    fn samples(ids: &Ids) -> Vec<ClientEvent> {
        let call = ToolCallId::new("toolu_01");
        let arguments = json!({"command": "cargo test"});
        vec![
            match ids.durable(1, Durable::SessionStarted {}) {
                ClientEvent::Durable(event) => event.with_command(CommandId::new("cmd-1")).into(),
                ClientEvent::Ephemeral(_) | ClientEvent::Rejected(_) => unreachable!(),
            },
            ids.durable(
                2,
                Durable::ControlChanged {
                    control: Control::PermissionMode {
                        mode: PermissionMode::AcceptEdits,
                    },
                },
            ),
            ids.durable(
                3,
                Durable::MessageReceived {
                    message: ids.idgen.next_id(),
                    content: vec![InputPart::text("Run the tests.")],
                },
            ),
            ids.durable(
                4,
                Durable::ScopeEntered {
                    scope: ids.scope,
                    attempt: ids.attempt,
                    parent_attempt: Some(ids.parent),
                    retry_of: None,
                    goal: "Make the test suite pass.".into(),
                },
            ),
            ids.durable(
                5,
                Durable::InvocationStarted {
                    invocation: ids.invocation,
                    attempt: Some(ids.attempt),
                    role: "main".into(),
                    provider: "anthropic".into(),
                    model: "claude-opus-5-5".into(),
                    effort: Some(Effort::High),
                },
            ),
            ids.ephemeral(Ephemeral::BlockStarted {
                invocation: ids.invocation,
                index: 0,
                part: OutputPart::Reasoning {
                    text: String::new(),
                    redacted: false,
                },
            }),
            ids.ephemeral(Ephemeral::ReasoningSummaryDelta {
                invocation: ids.invocation,
                index: 0,
                part: 0,
                text: "Planning the check.".into(),
            }),
            ids.ephemeral(Ephemeral::ReasoningDelta {
                invocation: ids.invocation,
                index: 0,
                text: "The user wants".into(),
            }),
            ids.ephemeral(Ephemeral::BlockStopped {
                invocation: ids.invocation,
                index: 0,
            }),
            ids.ephemeral(Ephemeral::TextDelta {
                invocation: ids.invocation,
                index: 1,
                text: "Running".into(),
            }),
            ids.ephemeral(Ephemeral::ToolArgumentsDelta {
                invocation: ids.invocation,
                index: 2,
                json: "{".into(),
            }),
            ids.ephemeral(Ephemeral::UsageUpdated {
                invocation: ids.invocation,
                usage: Usage {
                    input_tokens: Some(12),
                    cache_read_tokens: Some(4_000),
                    ..Usage::default()
                },
            }),
            ids.durable(
                6,
                Durable::InvocationFinished {
                    invocation: ids.invocation,
                    outcome: InvocationOutcome::Completed {
                        stop: StopReason::ToolUse,
                    },
                    output: vec![
                        OutputPart::Reasoning {
                            text: "The user wants the tests run.".into(),
                            redacted: false,
                        },
                        OutputPart::Text {
                            text: "Running the tests.".into(),
                        },
                        OutputPart::ToolCall {
                            call: call.clone(),
                            tool: "Bash".into(),
                            arguments: arguments.clone(),
                        },
                    ],
                    usage: Usage {
                        input_tokens: Some(12),
                        output_tokens: Some(85),
                        cache_read_tokens: Some(4_000),
                        cache_write_tokens: Some(150),
                        reasoning_tokens: Some(40),
                    },
                },
            ),
            ids.durable(
                7,
                Durable::ToolCallStarted {
                    operation: ids.operation,
                    invocation: ids.invocation,
                    call,
                    tool: "Bash".into(),
                    arguments,
                },
            ),
            ids.durable(
                8,
                Durable::ApprovalRequested(ApprovalRequest {
                    approval: ApprovalId::new("toolu_01"),
                    operation: ids.operation,
                    tool: "Bash".into(),
                    summary: "cargo test".into(),
                    reason: ApprovalReason::NotReadOnly,
                    explanation: "ask: no rule matched and `Bash` is not read-only".into(),
                    suggested_rule: Some(r#"allow Bash(command "cargo test")"#.into()),
                }),
            ),
            ids.durable(
                9,
                Durable::ApprovalResolved(ApprovalResolution {
                    approval: ApprovalId::new("toolu_01"),
                    answer: ApprovalAnswer::AllowAndRemember {
                        scope: RememberScope::Project,
                    },
                    source: ApprovalSource::Person,
                    remembered: Some(RememberedRule {
                        scope: RememberScope::Project,
                        rule: r#"allow Bash(command "cargo test")"#.into(),
                    }),
                }),
            ),
            ids.ephemeral(Ephemeral::ToolCallProgress {
                operation: ids.operation,
                progress: 3.0,
                total: Some(10.0),
                message: Some("3 of 10 crates".into()),
            }),
            ids.durable(
                10,
                Durable::ToolCallFinished {
                    operation: ids.operation,
                    status: ToolCallStatus::Succeeded,
                    result: ToolOutput::text("test result: ok. 12 passed").with_rendering(
                        Rendering::Markdown {
                            text: "**12 passed**".into(),
                        },
                    ),
                },
            ),
            ids.ephemeral(Ephemeral::Notice(Notice::info(
                "Rate limited; retrying in 5 seconds.",
            ))),
            ids.durable(
                11,
                Durable::ScopeClosed {
                    scope: ids.scope,
                    attempt: ids.attempt,
                    disposition: Disposition::Completed,
                    outcome: Some(ids.idgen.next_id()),
                    headline: Some("All 12 tests pass.".into()),
                },
            ),
            ids.durable(
                12,
                Durable::Notice(Notice::warning("Project instructions changed.")),
            ),
            ids.ephemeral(Ephemeral::Error {
                error: ErrorInfo::new(ErrorKind::Storage, "the journal is read-only"),
            }),
            Rejection::new(
                CommandId::new("cmd-9"),
                Some(ids.session),
                ErrorInfo::new(ErrorKind::UnknownApproval, "no pending approval `x`"),
            )
            .into(),
            ids.durable(
                13,
                Durable::PeerMessageReceived {
                    sender: ids.idgen.next_id(),
                    message: ids.idgen.next_id(),
                    origin: Some(ids.idgen.next_id()),
                    in_reply_to: Some(ids.idgen.next_id()),
                    content: vec![InputPart::text("Child finished the test run.")],
                },
            ),
            ids.durable(14, Durable::SessionResumed {}),
            ids.durable(
                15,
                Durable::SessionEnded {
                    reason: EndReason::Shutdown,
                },
            ),
        ]
    }

    /// Samples of the nested enums the main samples leave out.
    #[expect(
        clippy::too_many_lines,
        reason = "one literal per variant reads best as a single list"
    )]
    fn more_samples(ids: &Ids) -> Vec<ClientEvent> {
        let finished = |outcome, output| Durable::InvocationFinished {
            invocation: ids.invocation,
            outcome,
            output,
            usage: Usage::default(),
        };
        vec![
            ids.durable(
                20,
                finished(
                    InvocationOutcome::Failed {
                        error: ErrorInfo::new(ErrorKind::Overloaded, "overloaded")
                            .with_request_id("req_1"),
                    },
                    vec![OutputPart::Other {
                        block_type: "server_tool_call".into(),
                    }],
                ),
            ),
            ids.durable(
                21,
                finished(
                    InvocationOutcome::Interrupted,
                    vec![OutputPart::Reasoning {
                        text: String::new(),
                        redacted: true,
                    }],
                ),
            ),
            ids.durable(
                22,
                finished(
                    InvocationOutcome::Completed {
                        stop: StopReason::StopSequence {
                            sequence: Some("END".into()),
                        },
                    },
                    Vec::new(),
                ),
            ),
            ids.durable(
                23,
                finished(
                    InvocationOutcome::Completed {
                        stop: StopReason::Other {
                            name: "model_context_window_exceeded".into(),
                        },
                    },
                    Vec::new(),
                ),
            ),
            ids.durable(
                24,
                Durable::ToolCallFinished {
                    operation: ids.operation,
                    status: ToolCallStatus::Denied,
                    result: ToolOutput {
                        content: vec![
                            ToolContent::Text {
                                text: "Denied by the person.".into(),
                            },
                            ToolContent::Image {
                                media_type: "image/png".into(),
                                data: "iVBORw0KGgo=".into(),
                            },
                        ],
                        structured: Some(json!({"denied": true})),
                        rendering: Some(Rendering::Diff {
                            files: vec![FileDiff {
                                path: "src/lib.rs".into(),
                                unified: "@@ -1 +1 @@\n-a\n+b\n".into(),
                            }],
                        }),
                    },
                },
            ),
            ids.durable(
                25,
                Durable::ApprovalRequested(ApprovalRequest {
                    approval: ApprovalId::new("toolu_02"),
                    operation: ids.operation,
                    tool: "Bash".into(),
                    summary: "rm -rf target".into(),
                    reason: ApprovalReason::Rule {
                        rule: "ask Bash(command \"rm *\")".into(),
                        layer: RuleLayer::Personal,
                    },
                    explanation: "ask: rule 0 of the personal layer".into(),
                    suggested_rule: None,
                }),
            ),
            ids.durable(
                26,
                Durable::ApprovalResolved(ApprovalResolution {
                    approval: ApprovalId::new("toolu_02"),
                    answer: ApprovalAnswer::Deny {
                        message: Some("No one answered within 30 seconds.".into()),
                    },
                    source: ApprovalSource::TimedOut { after_ms: 30_000 },
                    remembered: None,
                }),
            ),
            ids.durable(
                27,
                Durable::ScopeClosed {
                    scope: ids.scope,
                    attempt: ids.attempt,
                    disposition: Disposition::Unwound,
                    outcome: None,
                    headline: None,
                },
            ),
            ids.durable(
                28,
                Durable::SessionEnded {
                    reason: EndReason::Failed {
                        error: ErrorInfo::new(ErrorKind::Storage, "disk full"),
                    },
                },
            ),
            Rejection::new(
                CommandId::new("cmd-30"),
                None,
                ErrorInfo::new(ErrorKind::InvalidCommand, "no such directory: /nope"),
            )
            .into(),
        ]
    }

    fn event_schema() -> Value {
        serde_json::to_value(schemars::schema_for!(ClientEvent)).expect("schema serializes")
    }

    #[test]
    fn events_serialize_as_snapshotted() {
        let ids = Ids::new();
        insta::assert_json_snapshot!("events", samples(&ids));
    }

    #[test]
    fn json_schema_export_is_snapshotted() {
        insta::assert_json_snapshot!("client_event_schema", event_schema());
    }

    #[test]
    fn every_sample_matches_the_schema_and_round_trips() {
        let ids = Ids::new();
        let schema = event_schema();
        assert_valid_and_round_trips(&schema, &samples(&ids));
        assert_valid_and_round_trips(&schema, &more_samples(&ids));
    }

    #[test]
    fn samples_cover_every_event_type() {
        let schema = event_schema();
        let ids = Ids::new();
        let events = samples(&ids);
        let seen = |delivery: &str| -> BTreeSet<String> {
            events
                .iter()
                .filter(|event| {
                    serde_json::to_value(event).expect("serializes")["delivery"] == delivery
                })
                .map(|event| event.kind().to_owned())
                .collect()
        };
        assert_eq!(seen("durable"), schema_tags(&schema, "Durable", "type"));
        assert_eq!(seen("ephemeral"), schema_tags(&schema, "Ephemeral", "type"));
        assert_eq!(seen("rejected"), BTreeSet::from(["rejected".to_owned()]));
        let deliveries: BTreeSet<String> = schema["oneOf"]
            .as_array()
            .expect("ClientEvent is a oneOf")
            .iter()
            .map(|variant| {
                variant["properties"]["delivery"]["const"]
                    .as_str()
                    .expect("a delivery const")
                    .to_owned()
            })
            .collect();
        assert_eq!(
            deliveries,
            BTreeSet::from(["durable", "ephemeral", "rejected"].map(str::to_owned))
        );
    }

    #[test]
    fn kind_matches_the_serialized_type_tag() {
        let ids = Ids::new();
        for event in samples(&ids).into_iter().chain(more_samples(&ids)) {
            let json = serde_json::to_value(&event).expect("serializes");
            let tag = match event {
                ClientEvent::Rejected(_) => &json["delivery"],
                _ => &json["event"]["type"],
            };
            assert_eq!(*tag, event.kind(), "{json}");
        }
    }

    #[test]
    fn only_durable_events_carry_a_sequence_number() {
        let ids = Ids::new();
        for event in samples(&ids) {
            let json = serde_json::to_value(&event).expect("serializes");
            assert_eq!(json["delivery"] == "durable", event.is_durable());
            assert_eq!(json.get("seq").is_some(), event.is_durable(), "{json}");
            assert_eq!(event.seq().is_some(), event.is_durable());
            assert_eq!(event.session(), Some(ids.session));
        }
    }

    #[test]
    fn a_durable_event_without_a_sequence_number_is_rejected() {
        let ids = Ids::new();
        let json = json!({
            "delivery": "durable",
            "session": ids.session.to_string(),
            "id": ids.idgen.next_id::<EventId>().to_string(),
            "recorded_at_ms": 0,
            "event": {"type": "session_resumed"},
        });
        assert!(serde_json::from_value::<ClientEvent>(json.clone()).is_err());
        assert!(!jsonschema::is_valid(&event_schema(), &json));
    }

    #[test]
    fn an_ephemeral_type_is_not_a_durable_event() {
        let ids = Ids::new();
        let json = json!({
            "delivery": "durable",
            "session": ids.session.to_string(),
            "seq": 3,
            "id": ids.idgen.next_id::<EventId>().to_string(),
            "recorded_at_ms": 0,
            "event": {"type": "text_delta", "invocation": ids.invocation.to_string(), "index": 0, "text": "x"},
        });
        assert!(serde_json::from_value::<ClientEvent>(json.clone()).is_err());
        assert!(!jsonschema::is_valid(&event_schema(), &json));
    }

    #[test]
    fn ids_of_the_wrong_kind_are_rejected() {
        let ids = Ids::new();
        let mut json =
            serde_json::to_value(ids.durable(1, Durable::SessionResumed {})).expect("serializes");
        json["session"] = json!(ids.scope.to_string());
        assert!(serde_json::from_value::<ClientEvent>(json.clone()).is_err());
        assert!(!jsonschema::is_valid(&event_schema(), &json));
    }

    #[test]
    fn each_closure_disposition_converts_to_the_disposition_with_its_wire_name() {
        let pairs = [
            (ClosureDisposition::Completed, Disposition::Completed),
            (ClosureDisposition::Failed, Disposition::Failed),
            (ClosureDisposition::Abandoned, Disposition::Abandoned),
            (ClosureDisposition::Unwound, Disposition::Unwound),
            (ClosureDisposition::Superseded, Disposition::Superseded),
            (ClosureDisposition::Continued, Disposition::Continued),
        ];
        for (closure, expected) in pairs {
            // Fails to compile when the data model gains a disposition, so
            // the list above grows with it.
            match closure {
                ClosureDisposition::Completed
                | ClosureDisposition::Failed
                | ClosureDisposition::Abandoned
                | ClosureDisposition::Unwound
                | ClosureDisposition::Superseded
                | ClosureDisposition::Continued => {}
            }
            let converted = Disposition::from(closure);
            assert_eq!(converted, expected);
            let wire = serde_json::to_value(closure).expect("serializes");
            assert_eq!(serde_json::to_value(converted).expect("serializes"), wire);
        }
        let distinct: BTreeSet<String> = pairs
            .iter()
            .map(|(_, disposition)| serde_json::to_string(disposition).expect("serializes"))
            .collect();
        assert_eq!(distinct.len(), pairs.len());
    }

    #[test]
    fn usage_totals_input_tokens_and_omits_unreported_counts() {
        let usage = Usage {
            input_tokens: Some(10),
            cache_read_tokens: Some(200),
            cache_write_tokens: Some(30),
            ..Usage::default()
        };
        assert_eq!(usage.total_input_tokens(), 240);
        assert_eq!(Usage::default().total_input_tokens(), 0);
        assert_eq!(
            serde_json::to_value(Usage::default()).expect("serializes"),
            json!({})
        );
    }

    #[test]
    fn a_replay_after_the_last_seen_number_completes_the_stream() {
        let ids = Ids::new();
        let live = samples(&ids);

        // A client sees the live stream up to the invocation start, then
        // drops off.
        let cut = live
            .iter()
            .position(|event| event.kind() == "invocation_started")
            .expect("the samples start an invocation");
        let mut cursor = Cursor::new(ids.session);
        let mut shown: Vec<ClientEvent> = Vec::new();
        for event in &live[..=cut] {
            if cursor.observe(event) {
                shown.push(event.clone());
            }
        }
        assert_eq!(cursor.last(), Seq::new(5));

        // On reconnect it asks for everything after its last number. The
        // engine replays durable events only, and the replay overlaps the
        // live stream it resubscribed to.
        let replay = live
            .iter()
            .filter(|event| event.seq().is_some_and(|seq| seq > Seq::new(3)));
        for event in replay {
            if cursor.observe(event) {
                shown.push(event.clone());
            }
        }

        // It has every durable event exactly once, in order, including the
        // finished invocation that holds the text it missed as deltas.
        let durable = |events: &[ClientEvent]| -> Vec<ClientEvent> {
            events.iter().filter(|e| e.is_durable()).cloned().collect()
        };
        assert_eq!(durable(&shown), durable(&live));
        let finished = shown
            .iter()
            .find_map(|event| match event {
                ClientEvent::Durable(DurableEvent {
                    event: Durable::InvocationFinished { output, .. },
                    ..
                }) => Some(output),
                _ => None,
            })
            .expect("the replay includes the finished invocation");
        assert_eq!(
            finished[1],
            OutputPart::Text {
                text: "Running the tests.".into()
            }
        );
    }

    #[test]
    fn cursor_ignores_other_sessions_and_passes_ephemeral_events() {
        let ids = Ids::new();
        let other: SessionId = ids.idgen.next_id();
        let mut cursor = Cursor::after(ids.session, Seq::new(10));

        let delta = ids.ephemeral(Ephemeral::TextDelta {
            invocation: ids.invocation,
            index: 0,
            text: "x".into(),
        });
        assert!(cursor.observe(&delta));
        assert!(cursor.observe(&delta), "ephemeral events never advance it");
        assert_eq!(cursor.last(), Seq::new(10));

        let elsewhere = DurableEvent::new(
            other,
            Seq::new(11),
            ids.idgen.next_id(),
            0,
            Durable::SessionResumed {},
        );
        assert!(!cursor.observe(&elsewhere.into()));
        let error = || ErrorInfo::new(ErrorKind::InvalidCommand, "no");
        let sessionless = Rejection::new(CommandId::new("cmd-1"), None, error());
        assert!(!cursor.observe(&sessionless.into()));
        let mine = Rejection::new(CommandId::new("cmd-2"), Some(ids.session), error());
        assert!(cursor.observe(&mine.into()));
        assert!(!cursor.observe(&ids.durable(10, Durable::SessionResumed {})));
        assert!(cursor.observe(&ids.durable(11, Durable::SessionResumed {})));
        assert_eq!(cursor.session(), ids.session);
        assert_eq!(cursor.last(), Seq::new(11));
    }
}
