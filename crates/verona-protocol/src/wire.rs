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
//! After starting or resuming a session, call `session/subscribe` with
//! `{session, after}` to follow its events strictly after a journal cursor.
//! `session/event` notifications carry canonical client events. Re-subscribing
//! replaces the session's previous cursor. `session/unsubscribe` with
//! `{session}` stops that feed. Handles and subscriptions are connection-local.
//!
//! Optional `live_previews` enables ephemeral events. Optional
//! `pending_approvals` enables `session/approvals` notifications with a full
//! snapshot of unanswered questions, including those already pending when the
//! client subscribed. Approval answers are acknowledged by the active writer
//! and are deduplicated for that writer's lifetime (#401).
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
//! Malformed JSON receives a parse error. An invalid UTF-8 frame or input
//! longer than [`MAX_FRAME_LEN`] receives an error and closes the connection.
//!
//! A durable session shutdown is still tracked in #399. Closing a transport
//! releases its handles and permits later resumption.

use async_trait::async_trait;
use futures::stream::BoxStream;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use verona_model::id::{Seq, SessionId};

use crate::{
    command::ClientCommand,
    event::{
        ApprovalId, ClientEvent, ErrorInfo, Rejection,
        model_schema::{SeqSchema, SessionIdSchema},
    },
};

mod connection;
#[cfg(unix)]
mod local;
mod rpc;
pub use connection::{serve, serve_stdio};
#[cfg(unix)]
pub use local::LocalListener;

/// The Verona protocol version, independent of JSON-RPC's `"2.0"`.
pub const VERSION: u32 = 1;

/// Maximum inbound frame length in bytes, excluding its line terminator.
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// The client's first request on a connection. Unknown capabilities are ignored.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Initialize {
    /// Requested Verona protocol version.
    pub version: u32,
    /// Optional features this client understands.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// The capabilities and command methods enabled for this connection.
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
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
pub struct SessionRef {
    /// Session involved.
    #[schemars(with = "SessionIdSchema")]
    pub session: SessionId,
}

/// Begins a durable catch-up and live subscription.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
pub struct Subscribe {
    /// A session opened on this connection.
    #[schemars(with = "SessionIdSchema")]
    pub session: SessionId,
    /// Last durable sequence already received. Zero replays from the beginning.
    #[serde(default)]
    #[schemars(with = "SeqSchema")]
    pub after: Seq,
}

/// Current unanswered question in a live writer, without a journal sequence.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PendingApproval {
    /// ID to pass to `session/answer_approval`.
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
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Approvals {
    /// Session issuing the questions.
    #[schemars(with = "SessionIdSchema")]
    pub session: SessionId,
    /// Current set. An empty vector withdraws previously shown questions.
    pub pending: Vec<PendingApproval>,
}

/// One event or pending-approval snapshot delivered by the host.
#[derive(Debug)]
pub enum FeedItem {
    /// A client-facing journal fact or live preview.
    Event(Box<ClientEvent>),
    /// Current pending approvals.
    Approvals(Approvals),
}

/// The engine operations used by a local wire connection.
pub trait WireEngine: Send + Sync {
    /// The host's handle to a session opened on this connection.
    type Session: WireSession;

    /// Whether this host sends pending approval questions to clients.
    fn interactive_approvals(&self) -> bool;

    /// Starts a session, reattaches a repeated start, or resumes a session.
    ///
    /// # Errors
    ///
    /// Returns the original correlated engine rejection.
    fn open(&self, command: ClientCommand) -> Result<Self::Session, Rejection>;
}

/// A session attached to the wire connection.
#[async_trait]
pub trait WireSession: Send + Sync {
    /// The durable session identifier.
    fn id(&self) -> SessionId;

    /// Submits a command and waits for its acceptance by the writer.
    ///
    /// # Errors
    ///
    /// Returns the original correlated engine rejection.
    async fn submit(&self, command: ClientCommand) -> Result<(), Rejection>;

    /// Catches up from the supplied cursor, then follows the live writer.
    ///
    /// # Errors
    ///
    /// Returns a read error when this session cannot be followed.
    fn subscribe(
        &self,
        after: Seq,
        approvals: bool,
    ) -> Result<BoxStream<'static, Result<FeedItem, ErrorInfo>>, ErrorInfo>;
}
