//! Errors from preparing a request and from talking to a provider.
//!
//! Owned by #51: Define canonical content blocks and the provider interface.
//!
//! Three families, kept apart because the engine handles them differently:
//!
//! - [`ProtocolError`] and [`LowerError`]: the request could not be prepared.
//!   Nothing was sent. These are preparation failures (spec section 13.2).
//! - [`ProviderError`]: sending or streaming failed. Each one says whether
//!   it is worth retrying.
//! - [`EventSequenceError`]: a stream of [`ProviderEvent`]s broke the event
//!   contract, which points at a bug in an adapter.
//!
//! [`ProviderEvent`]: crate::event::ProviderEvent

use std::fmt;
use std::time::Duration;

use verona_content::item::Role;
use verona_types::{BlockIndex, SummaryPartIndex, ToolCallId};

use crate::event::DecodedResponse;
use crate::request::RequestSourceRef;

/// A provider-neutral protocol rule the request breaks.
///
/// [`CanonicalRequest::validate`](crate::request::CanonicalRequest::validate)
/// reports these. Each names the element at fault by its [`RequestSourceRef`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProtocolError {
    /// Two elements share a source reference, so a source map could not tell
    /// them apart.
    #[error("source reference {at} is used by more than one element")]
    DuplicateSource {
        /// The repeated reference.
        at: RequestSourceRef,
    },
    /// Two tool definitions share a name.
    #[error("tool {name} is defined more than once (again at {at})")]
    DuplicateToolName {
        /// The repeated name.
        name: String,
        /// The later definition.
        at: RequestSourceRef,
    },
    /// The tool choice forces a tool the preamble does not define.
    #[error("tool choice names {name}, which is not defined")]
    UnknownToolChoice {
        /// The undefined name.
        name: String,
    },
    /// An item has no blocks.
    #[error("item {at} has no content")]
    EmptyItem {
        /// The empty item.
        at: RequestSourceRef,
    },
    /// A block appears in an item whose role cannot hold it, such as a tool
    /// call in a user item.
    #[error("item {at} is {role} but block {block} is {kind}")]
    MisplacedBlock {
        /// The item.
        at: RequestSourceRef,
        /// The block's position in the item.
        block: usize,
        /// The block's kind, as [`ContentBlock::kind`] names it.
        ///
        /// [`ContentBlock::kind`]: verona_content::block::ContentBlock::kind
        kind: &'static str,
        /// The item's role.
        role: Role,
    },
    /// Two tool calls share an id.
    #[error("tool call id {call_id} is used again in {at}")]
    DuplicateToolCall {
        /// The repeated id.
        call_id: ToolCallId,
        /// The item with the later call.
        at: RequestSourceRef,
    },
    /// A tool call has no result in any later item.
    #[error("tool call {call_id} in {at} has no result")]
    ToolCallWithoutResult {
        /// The call's id.
        call_id: ToolCallId,
        /// The item with the call.
        at: RequestSourceRef,
    },
    /// A tool result answers no earlier call.
    #[error("tool result in {at} answers {call_id}, which no earlier item calls")]
    OrphanToolResult {
        /// The id the result names.
        call_id: ToolCallId,
        /// The item with the result.
        at: RequestSourceRef,
    },
    /// A tool call has more than one result.
    #[error("tool call {call_id} is answered again in {at}")]
    DuplicateToolResult {
        /// The call's id.
        call_id: ToolCallId,
        /// The item with the extra result.
        at: RequestSourceRef,
    },
}

/// Why an adapter could not lower a request. Nothing was sent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LowerError {
    /// The request breaks protocol rules, provider-neutral or the adapter's
    /// own.
    #[error("{}", ProtocolErrors(.0))]
    Protocol(Vec<ProtocolError>),
    /// The request asks for something this adapter or model cannot express,
    /// and dropping it silently would misrepresent the request.
    #[error("not supported: {what}")]
    Unsupported {
        /// What could not be expressed.
        what: String,
    },
    /// The body could not be encoded.
    #[error("could not encode the request body: {message}")]
    Encode {
        /// What went wrong.
        message: String,
    },
}

impl From<Vec<ProtocolError>> for LowerError {
    fn from(errors: Vec<ProtocolError>) -> Self {
        Self::Protocol(errors)
    }
}

/// Formats a list of protocol errors as one message.
struct ProtocolErrors<'a>(&'a [ProtocolError]);

impl fmt::Display for ProtocolErrors<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            [] => f.write_str("the request breaks the protocol"),
            [only] => write!(f, "the request breaks the protocol: {only}"),
            [first, rest @ ..] => write!(
                f,
                "the request breaks the protocol in {} ways, first: {first}",
                rest.len() + 1
            ),
        }
    }
}

/// What a provider said about a failure.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ErrorDetail {
    /// A human-readable message.
    pub message: String,
    /// The HTTP status, when there was a response.
    pub status: Option<u16>,
    /// The provider's error type or code, such as `"overloaded_error"`.
    pub code: Option<String>,
    /// The provider's request id for support tickets. Never log it in clear.
    pub request_id: Option<String>,
}

impl ErrorDetail {
    /// A detail with only a message.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }
}

impl fmt::Display for ErrorDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)?;
        if let Some(status) = self.status {
            write!(f, " (HTTP {status})")?;
        }
        Ok(())
    }
}

/// A failure while sending a request or reading its response.
///
/// ```
/// use std::time::Duration;
/// use verona_provider::error::{ErrorDetail, ProviderError};
///
/// let error = ProviderError::RateLimited {
///     detail: ErrorDetail::new("slow down"),
///     retry_after: Some(Duration::from_secs(3)),
/// };
/// assert!(error.is_retryable());
/// assert_eq!(error.retry_after(), Some(Duration::from_secs(3)));
/// assert!(!ProviderError::Auth(ErrorDetail::new("bad key")).is_retryable());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProviderError {
    /// Local request admission failed before the transport started. The
    /// configured queue wait has already been applied.
    #[error(transparent)]
    Admission(#[from] crate::ratelimit::RateLimitError),
    /// The credentials were missing, invalid or lack permission.
    #[error("authentication failed: {0}")]
    Auth(ErrorDetail),
    /// Too many requests for this account.
    #[error("rate limited: {detail}")]
    RateLimited {
        /// What the provider said.
        detail: ErrorDetail,
        /// How long the provider asked the caller to wait.
        retry_after: Option<Duration>,
    },
    /// The provider is temporarily over capacity.
    #[error("provider overloaded: {detail}")]
    Overloaded {
        /// What the provider said.
        detail: ErrorDetail,
        /// How long the provider asked the caller to wait.
        retry_after: Option<Duration>,
    },
    /// The provider rejected the request as malformed.
    #[error("invalid request: {0}")]
    InvalidRequest(ErrorDetail),
    /// The request is longer than the model's context window.
    #[error("context too long: {0}")]
    ContextTooLong(ErrorDetail),
    /// The connection failed or timed out.
    #[error("network error: {0}")]
    Network(ErrorDetail),
    /// The provider failed on its side.
    #[error("provider error: {0}")]
    Server(ErrorDetail),
    /// The stream ended early after some of the response had been decoded.
    #[error("stream interrupted: {cause}")]
    StreamInterrupted {
        /// Why it ended.
        cause: Box<ProviderError>,
        /// Everything decoded before it ended.
        decoded: Box<DecodedResponse>,
    },
    /// The caller cancelled the request.
    #[error("cancelled")]
    Cancelled,
}

impl ProviderError {
    /// The closed failure category, independent of any provider-supplied text.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Auth(_) => "auth",
            Self::RateLimited { .. } => "rate_limited",
            Self::Overloaded { .. } => "overloaded",
            Self::InvalidRequest(_) => "invalid_request",
            Self::ContextTooLong(_) => "context_too_long",
            Self::Network(_) => "network",
            Self::Server(_) => "server",
            Self::StreamInterrupted { .. } => "stream_interrupted",
            Self::Admission(_) => "admission",
            Self::Cancelled => "cancelled",
        }
    }

    /// Whether sending the same request again may succeed.
    ///
    /// For [`StreamInterrupted`](Self::StreamInterrupted) this follows the
    /// cause. Part of the response has already been handed to the caller,
    /// though, so the retry layer retries it only when the caller opts in.
    #[must_use]
    #[expect(
        clippy::same_name_method,
        reason = "the Retryable impl forwards here, so callers need not import the trait"
    )]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::RateLimited { .. }
            | Self::Overloaded { .. }
            | Self::Network(_)
            | Self::Server(_) => true,
            Self::Admission(_)
            | Self::Auth(_)
            | Self::InvalidRequest(_)
            | Self::ContextTooLong(_)
            | Self::Cancelled => false,
            Self::StreamInterrupted { cause, .. } => cause.is_retryable(),
        }
    }

    /// How long the provider asked the caller to wait before retrying.
    #[must_use]
    #[expect(
        clippy::same_name_method,
        reason = "the Retryable impl forwards here, so callers need not import the trait"
    )]
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimited { retry_after, .. } | Self::Overloaded { retry_after, .. } => {
                *retry_after
            }
            Self::StreamInterrupted { cause, .. } => cause.retry_after(),
            _ => None,
        }
    }

    /// The provider's detail, when it gave one.
    #[must_use]
    pub fn detail(&self) -> Option<&ErrorDetail> {
        match self {
            Self::Auth(detail)
            | Self::InvalidRequest(detail)
            | Self::ContextTooLong(detail)
            | Self::Network(detail)
            | Self::Server(detail)
            | Self::RateLimited { detail, .. }
            | Self::Overloaded { detail, .. } => Some(detail),
            Self::StreamInterrupted { cause, .. } => cause.detail(),
            Self::Admission(_) | Self::Cancelled => None,
        }
    }
}

/// Lets [`RetryPolicy`](crate::retry::RetryPolicy) classify provider errors.
impl crate::retry::Retryable for ProviderError {
    fn is_retryable(&self) -> bool {
        Self::is_retryable(self)
    }

    fn retry_after(&self) -> Option<Duration> {
        Self::retry_after(self)
    }
}

/// A stream of [`ProviderEvent`]s broke the event contract.
///
/// [`ProviderEvent`]: crate::event::ProviderEvent
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EventSequenceError {
    /// A block started out of order. Indices count from zero in start order.
    #[error("block {found} started where block {expected} was due")]
    UnexpectedIndex {
        /// The index due next, which is the number of blocks started so far.
        /// A count, so it can exceed the last [`BlockIndex`].
        expected: usize,
        /// The index the event carried.
        found: BlockIndex,
    },
    /// An event names a block that never started.
    #[error("block {index} was never started")]
    UnknownBlock {
        /// The index the event carried.
        index: BlockIndex,
    },
    /// An event names a block that already stopped.
    #[error("block {index} has already stopped")]
    BlockStopped {
        /// The index the event carried.
        index: BlockIndex,
    },
    /// A delta does not fit the block it targets, such as text for a tool
    /// call.
    #[error("a {delta} delta cannot apply to {block} block {index}")]
    DeltaMismatch {
        /// The block's index.
        index: BlockIndex,
        /// The delta's kind.
        delta: &'static str,
        /// The block's kind.
        block: &'static str,
    },
    /// A reasoning summary part started out of order.
    #[error("summary part {found} of block {index} started where part {expected} was due")]
    SummaryPartOutOfOrder {
        /// The block's index.
        index: BlockIndex,
        /// The part due next, which is the number of parts started so far.
        expected: usize,
        /// The part the delta carried.
        found: SummaryPartIndex,
    },
    /// The response stopped before it started.
    #[error("the response stopped before it started")]
    StopBeforeStart,
    /// The response stopped while blocks were still open.
    #[error("the response stopped while blocks {open:?} were still open")]
    StopWithOpenBlocks {
        /// The indices of the open blocks, in order.
        open: Vec<BlockIndex>,
    },
    /// An event arrived after the response stopped.
    #[error("a {event} event arrived after the response stopped")]
    AfterStop {
        /// The event's kind, as [`ProviderEvent::kind`] names it.
        ///
        /// [`ProviderEvent::kind`]: crate::event::ProviderEvent::kind
        event: &'static str,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryability_follows_the_taxonomy() {
        let detail = ErrorDetail::new;
        let retryable = [
            ProviderError::RateLimited {
                detail: detail("r"),
                retry_after: None,
            },
            ProviderError::Overloaded {
                detail: detail("o"),
                retry_after: Some(Duration::from_secs(1)),
            },
            ProviderError::Network(detail("n")),
            ProviderError::Server(detail("s")),
        ];
        let final_ = [
            ProviderError::Auth(detail("a")),
            ProviderError::InvalidRequest(detail("i")),
            ProviderError::ContextTooLong(detail("c")),
            ProviderError::Cancelled,
        ];
        for error in &retryable {
            assert!(error.is_retryable(), "{error}");
        }
        for error in &final_ {
            assert!(!error.is_retryable(), "{error}");
        }
    }

    #[test]
    fn an_interruption_follows_its_cause() {
        let interrupted = |cause| ProviderError::StreamInterrupted {
            cause: Box::new(cause),
            decoded: Box::default(),
        };
        let overloaded = interrupted(ProviderError::Overloaded {
            detail: ErrorDetail {
                message: "busy".into(),
                status: Some(529),
                code: Some("overloaded_error".into()),
                request_id: Some("req_1".into()),
            },
            retry_after: Some(Duration::from_secs(2)),
        });
        assert!(overloaded.is_retryable());
        assert_eq!(overloaded.retry_after(), Some(Duration::from_secs(2)));
        assert_eq!(
            overloaded.detail().and_then(|d| d.request_id.as_deref()),
            Some("req_1")
        );
        assert_eq!(
            overloaded.to_string(),
            "stream interrupted: provider overloaded: busy (HTTP 529)"
        );
        assert!(!interrupted(ProviderError::Cancelled).is_retryable());

        let as_retryable: &dyn crate::retry::Retryable = &overloaded;
        assert!(as_retryable.is_retryable());
        assert_eq!(as_retryable.retry_after(), Some(Duration::from_secs(2)));
    }

    #[test]
    fn protocol_errors_read_as_one_message() {
        let one = LowerError::from(vec![ProtocolError::EmptyItem { at: "e1".into() }]);
        assert_eq!(
            one.to_string(),
            "the request breaks the protocol: item e1 has no content"
        );
        let two = LowerError::Protocol(vec![
            ProtocolError::EmptyItem { at: "e1".into() },
            ProtocolError::UnknownToolChoice { name: "x".into() },
        ]);
        assert_eq!(
            two.to_string(),
            "the request breaks the protocol in 2 ways, first: item e1 has no content"
        );
    }
}
