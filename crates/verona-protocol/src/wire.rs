//! JSON-RPC 2.0 for out-of-process engine clients (#286).
//!
//! Each UTF-8 line is a request, batch, reply, or notification. A connection
//! starts with `initialize`, offering protocol version 1 and optional
//! capabilities. The response lists the negotiated capabilities and the
//! command methods available on this connection.
//!
//! Command methods are `session/<command type>`, for example
//! `session/send_message`. Named params contain the command's fields and a
//! client-chosen `command_id`. The JSON-RPC request ID correlates one reply.
//! Retrying a command uses its original `command_id`, even across reconnects.
//! A successful command returns its session. A rejected command returns a
//! JSON-RPC error with the correlated rejection in `error.data`.
//!
//! Call `session/subscribe` with
//! `{session, after}` to follow its events strictly after a journal cursor.
//! `session/event` notifications carry canonical client events. Re-subscribing
//! replaces the session's previous cursor. A new connection can subscribe by
//! ID to an active writer, including a writer waiting for approval. A session
//! without an active writer replays its durable history and closes the feed. `session/unsubscribe` with
//! `{session}` stops that feed. Handles and subscriptions are connection-local.
//!
//! Optional `live_previews` enables ephemeral events. Optional
//! `pending_approvals` enables `session/approvals` notifications with a full
//! snapshot of unanswered questions, including those already pending when the
//! client subscribed. Approval answers are acknowledged by the active writer
//! and are deduplicated for that writer's lifetime (#401). Optional
//! `attachment_paths` reports that `session/send_message` accepts
//! `attachment_path` input parts, and changes nothing else.
//!
//! A minimal exchange starts with these two client frames:
//!
//! ```json
//! {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"version":1,"capabilities":["live_previews"]}}
//! ```
//! ```json
//! {"jsonrpc":"2.0","id":2,"method":"session/start_session","params":{"command_id":"start/1"}}
//! ```
//!
//! The second reply contains `result.session`. Pass that value to
//! `session/subscribe` and `session/send_message`. A read error produces
//! `session/subscription_error` with the session and typed error. An ended
//! feed produces `session/subscription_closed`.
//!
//! Valid JSON-RPC notifications receive no reply. A batch's command replies
//! form a single array, and event notifications remain separate frames.
//! Requests in a batch apply in order, so a request can name the session that
//! an earlier `session/start_session` or `session/resume_session` in the same
//! batch opened. Other frames and event notifications continue while a session
//! opens. A later frame can name the session once the open's reply arrives.
//! Messages, local commands and controls for one session apply in the order
//! sent, in one batch or in separate frames. Answers do not wait for them, and
//! an interrupt waits for them only while no turn runs.
//! Malformed JSON receives a parse error. An invalid UTF-8 frame or input
//! longer than [`MAX_FRAME_LEN`] receives an error and closes the connection.
//!
//! A durable session shutdown is still tracked in #399. Closing a transport
//! releases its handles and permits later resumption.

use async_trait::async_trait;
use futures::stream::BoxStream;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use verona_model::id::{OperationId, Seq, SessionId};

use crate::{
    command::{COMMANDS, ClientCommand, CommandMethod, Interaction},
    event::{
        ApprovalId, ApprovalIdSchema, ClientEvent, ErrorInfo, Rejection,
        model_schema::{OperationIdSchema, SeqSchema, SessionIdSchema},
    },
};

mod connection;
#[cfg(unix)]
mod local;
mod rpc;
pub use connection::{serve, serve_stdio};
#[cfg(unix)]
pub use local::LocalListener;

pub(crate) const INITIALIZE: &str = "initialize";
pub(crate) const SUBSCRIBE: &str = "session/subscribe";
pub(crate) const UNSUBSCRIBE: &str = "session/unsubscribe";
pub(crate) const EVENT: &str = "session/event";
pub(crate) const SUBSCRIPTION_CLOSED: &str = "session/subscription_closed";
pub(crate) const SUBSCRIPTION_ERROR: &str = "session/subscription_error";

const LIVE_PREVIEWS: &str = "live_previews";
const ATTACHMENT_PATHS: &str = "attachment_paths";

impl Interaction {
    const fn capability(self) -> &'static str {
        match self {
            Self::Approvals => "pending_approvals",
            Self::Questions => "structured_questions",
        }
    }

    pub(crate) const fn notification(self) -> &'static str {
        match self {
            Self::Approvals => "session/approvals",
            Self::Questions => "session/questions",
        }
    }
}

// Dispatch accepts exactly the commands in this connection's advertisement.
pub(crate) fn available_commands(
    capabilities: &[String],
) -> impl Iterator<Item = &'static CommandMethod> {
    COMMANDS.iter().filter(move |method| {
        method
            .requires
            .is_none_or(|feature| capabilities.iter().any(|cap| cap == feature.capability()))
    })
}

/// The Verona protocol version, independent of JSON-RPC's `"2.0"`.
pub const VERSION: u32 = 1;

/// Maximum inbound frame length in bytes, excluding its line terminator.
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// The client's first request on a connection. Unknown capabilities are ignored.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Initialize {
    /// Requested Verona protocol version.
    pub version: u32,
    /// Optional features this client understands.
    #[serde(default)]
    #[cfg_attr(test, ts(optional, as = "Option<_>"))]
    pub capabilities: Vec<String>,
}

/// The capabilities and command methods enabled for this connection.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Initialized {
    /// Negotiated Verona protocol version.
    pub version: u32,
    /// Optional features both peers support.
    pub capabilities: Vec<String>,
    /// Available command method names, including the `session/` prefix.
    pub commands: Vec<String>,
}

/// The result of accepting a command or changing a subscription.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
pub struct SessionRef {
    /// Session involved.
    #[cfg_attr(test, ts(as = "String"))]
    #[schemars(with = "SessionIdSchema")]
    pub session: SessionId,
}

/// Begins a durable catch-up and live subscription.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
pub struct Subscribe {
    /// The session in this project.
    #[cfg_attr(test, ts(as = "String"))]
    #[schemars(with = "SessionIdSchema")]
    pub session: SessionId,
    /// Last durable sequence already received. Zero replays from the beginning.
    #[serde(default)]
    #[cfg_attr(test, ts(optional, as = "Option<u64>"))]
    #[schemars(with = "SeqSchema")]
    pub after: Seq,
}

/// Current unanswered question in a live writer, without a journal sequence.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PendingApproval {
    /// ID to pass to `session/answer_approval`.
    #[cfg_attr(test, ts(as = "ApprovalIdSchema"))]
    #[schemars(with = "ApprovalIdSchema")]
    pub approval: ApprovalId,
    /// Full tool name.
    pub tool: String,
    /// Command or operation to be approved.
    pub summary: String,
    /// Why the permission matcher asked.
    pub explanation: String,
    /// Rule the client can choose to remember.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_rule: Option<String>,
}

/// Replacement snapshot of a live writer's pending approvals.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Approvals {
    /// Session issuing the questions.
    #[cfg_attr(test, ts(as = "String"))]
    #[schemars(with = "SessionIdSchema")]
    pub session: SessionId,
    /// Current set. An empty vector withdraws previously shown questions.
    pub pending: Vec<PendingApproval>,
}

/// One structured question awaiting a person at a live writer.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PendingQuestion {
    /// Stable operation ID for the reply.
    #[cfg_attr(test, ts(as = "String"))]
    #[schemars(with = "OperationIdSchema")]
    pub operation: OperationId,
    /// Text presented to the person.
    pub question: String,
    /// Two to four ordered choices, numbered from one.
    pub options: Vec<String>,
    /// Whether the client may submit a written alternative.
    pub allow_free_text: bool,
}

/// Complete replacement snapshot of a session's outstanding structured questions.
#[cfg_attr(test, derive(ts_rs::TS))]
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Questions {
    /// The session to send answers to.
    #[cfg_attr(test, ts(as = "String"))]
    #[schemars(with = "SessionIdSchema")]
    pub session: SessionId,
    /// Current questions. An empty array withdraws all previous ones.
    pub pending: Vec<PendingQuestion>,
}

/// One event or pending-approval snapshot delivered by the host.
#[derive(Debug)]
pub enum FeedItem {
    /// Live previews were dropped. Committed events still follow in sequence.
    PreviewGap,
    /// A client-facing journal fact or live preview.
    Event(Box<ClientEvent>),
    /// Current pending approvals.
    Approvals(Approvals),
    /// Current structured questions.
    Questions(Questions),
}

/// A session's catch-up stream and its live command handle, if a writer exists.
pub struct Subscription<S> {
    /// Attached live writer. A read-only replay leaves this absent.
    pub active: Option<S>,
    /// Durable events after the cursor, followed by any live updates.
    pub feed: BoxStream<'static, Result<FeedItem, ErrorInfo>>,
}

impl<S: std::fmt::Debug> std::fmt::Debug for Subscription<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscription")
            .field("active", &self.active)
            .finish_non_exhaustive()
    }
}

/// The engine operations used by a local wire connection.
#[async_trait]
pub trait WireEngine: Send + Sync {
    /// The host's handle to a session opened on this connection.
    type Session: WireSession;

    /// Whether this host sends pending approval questions to clients.
    fn interactive_approvals(&self) -> bool;

    /// Whether clients may receive and answer structured ask-user questions.
    fn interactive_questions(&self) -> bool {
        false
    }

    /// Starts a session, reattaches a repeated start, or resumes a session.
    ///
    /// The connection keeps serving other frames and subscription feeds while
    /// this runs. Later requests in the same batch wait for it.
    ///
    /// # Errors
    ///
    /// Returns the original correlated engine rejection.
    async fn open(&self, command: ClientCommand) -> Result<Self::Session, Rejection>;

    /// Subscribes to a running writer or replays the project journal without opening one.
    ///
    /// The connection keeps serving subscription feeds and unfinished replies
    /// while this runs. The requests that follow it wait, in the same batch
    /// and in later frames, so a command sent after a subscribe finds the
    /// session attached and the feed in place.
    ///
    /// # Errors
    ///
    /// Returns a read error for a missing session or inaccessible history.
    async fn subscribe(
        &self,
        request: Subscribe,
        approvals: bool,
    ) -> Result<Subscription<Self::Session>, ErrorInfo>;
}

/// A session attached to the wire connection.
#[async_trait]
pub trait WireSession: Clone + Send + Sync + 'static {
    /// The durable session identifier.
    fn id(&self) -> SessionId;

    /// Watches pending structured questions, beginning with the current snapshot.
    fn questions(&self) -> Option<BoxStream<'static, Questions>> {
        None
    }

    /// Submits a command and waits for its acceptance by the writer.
    ///
    /// The connection polls each returned future once before it reads the next
    /// request, in the order that the client sent them. An implementation takes
    /// the command's place in the session's order on that first poll. It lets an
    /// answer or an interrupt pass commands that wait for the running turn.
    ///
    /// # Errors
    ///
    /// Returns the original correlated engine rejection.
    async fn submit(&self, command: ClientCommand) -> Result<(), Rejection>;
}
