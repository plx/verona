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
//! # Status mapping
//!
//! Owned by #748: Map HTTP status to `ProviderError` in one place.
//!
//! [`ProviderError::from_status`] maps a non-success HTTP status that no
//! error code explains. Every adapter uses it, so the same status gets the
//! same variant, and the same decision about a retry, from every provider:
//!
//! | Status | [`ProviderError`] | Retried | Why |
//! | --- | --- | --- | --- |
//! | 401, 403 | [`Auth`](ProviderError::Auth) | no | The same credential fails again. |
//! | 408 | [`Network`](ProviderError::Network) | yes | The request did not arrive in time, as when a connection stalls. |
//! | 409 | [`Server`](ProviderError::Server) | yes | A model call changes no resource of the caller's, so the conflict is the provider's own and can clear. |
//! | 413 | [`InvalidRequest`](ProviderError::InvalidRequest) | no | The body is over a limit in bytes, which says nothing about the context window. |
//! | 429 | [`RateLimited`](ProviderError::RateLimited) | yes | The account sent too much. Carries the server's retry hint. |
//! | 501, 505 | [`InvalidRequest`](ProviderError::InvalidRequest) | no | The server does not support the request, so it fails again. |
//! | 503, 529 | [`Overloaded`](ProviderError::Overloaded) | yes | The provider is short of capacity. Carries the server's retry hint. |
//! | 504 | [`Server`](ProviderError::Server) | yes | A gateway answered, so the connection works and the failure is behind it. |
//! | any other 4xx | [`InvalidRequest`](ProviderError::InvalidRequest) | no | The request itself is at fault. |
//! | any other 5xx | [`Server`](ProviderError::Server) | yes | The provider failed on its side. |
//! | any 3xx | [`InvalidRequest`](ProviderError::InvalidRequest) | no | The client follows no redirect, so it happens again. |
//! | anything else | [`InvalidRequest`](ProviderError::InvalidRequest) | no | The status says nothing about a retry. |
//!
//! The Retried column is [`is_retryable_status`] for every status.
//!
//! A server can overrule that column with an `x-should-retry` header
//! ([`HttpStatusError::should_retry`]):
//!
//! - `false` means no retry. A status that would be retried keeps its
//!   variant, which carries the `false` and is then not retryable: the cause
//!   is the same, so another provider can still be tried.
//! - `true` turns a status that would not be retried into
//!   [`Overloaded`](ProviderError::Overloaded), the variant for a temporary
//!   refusal that also carries the retry hint.
//! - 401 and 403 stay [`Auth`](ProviderError::Auth) either way, because a
//!   retry sends the same credential.
//! - A 3xx stays [`InvalidRequest`](ProviderError::InvalidRequest) either
//!   way, because a retry gets the same redirect.
//!
//! An adapter looks first for what its provider documents, such as an error
//! code in the body or a status with a meaning of its own. Its module docs
//! list those refinements. A refinement says why the request failed, so
//! `x-should-retry` does not change its variant. A refinement of a response to
//! one of the four retryable variants still passes the header on, so `false`
//! stops its retry too.
//! Everything else goes to [`ProviderError::from_status`].
//!
//! [`ProviderError::from_http`] maps the failures that have no status, and
//! [`ProviderError::malformed_stream`] a stream that breaks its protocol.
//! None of the three reads a response body or the text of an [`HttpError`].
//! The adapter chooses the message, because some providers echo private
//! input and an [`HttpError`]'s causes can contain the request URL.
//!
//! [`ProviderEvent`]: crate::event::ProviderEvent

use std::fmt;
use std::time::Duration;

use http::StatusCode;
use verona_content::item::Role;
use verona_types::{BlockIndex, ProviderRequestId, SummaryPartIndex, ToolCallId};

use crate::event::DecodedResponse;
use crate::http::{HttpError, HttpStatusError, is_retryable_status};
use crate::request::RequestSourceRef;

/// The [`ErrorDetail::code`] of a stream that breaks its provider's
/// protocol, such as a delta for a block that never started.
/// [`ProviderError::malformed_stream`] sets it.
pub const MALFORMED_STREAM: &str = "malformed_stream";

/// The [`ErrorDetail::code`] of a refusal to serve a model to an organization
/// that keeps no data with the provider (#1258). An adapter that recognizes
/// the refusal sets it in place of the provider's code.
pub const DATA_RETENTION_REQUIRED: &str = "data_retention_required";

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
        /// What could not be expressed. A client of the engine reads this, so
        /// it holds no value of a setting, no path and no text of an item.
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
    pub request_id: Option<ProviderRequestId>,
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
///     should_retry: None,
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
        /// What the provider said about a retry, as
        /// [`HttpStatusError::should_retry`] holds it. The error is
        /// retryable unless this is `Some(false)`.
        should_retry: Option<bool>,
    },
    /// The provider is temporarily over capacity.
    #[error("provider overloaded: {detail}")]
    Overloaded {
        /// What the provider said.
        detail: ErrorDetail,
        /// How long the provider asked the caller to wait.
        retry_after: Option<Duration>,
        /// What the provider said about a retry, as
        /// [`HttpStatusError::should_retry`] holds it. The error is
        /// retryable unless this is `Some(false)`.
        should_retry: Option<bool>,
    },
    /// The provider rejected the request as malformed.
    #[error("invalid request: {0}")]
    InvalidRequest(ErrorDetail),
    /// The request is longer than the model's context window.
    #[error("context too long: {0}")]
    ContextTooLong(ErrorDetail),
    /// The connection failed or timed out.
    #[error("network error: {detail}")]
    Network {
        /// What failed.
        detail: ErrorDetail,
        /// What the provider said about a retry, as
        /// [`HttpStatusError::should_retry`] holds it. A failure without a
        /// rejected response has `None`. The error is retryable unless this
        /// is `Some(false)`.
        should_retry: Option<bool>,
    },
    /// The provider failed on its side.
    #[error("provider error: {detail}")]
    Server {
        /// What the provider said.
        detail: ErrorDetail,
        /// What the provider said about a retry, as
        /// [`HttpStatusError::should_retry`] holds it. A failure without a
        /// rejected response has `None`. The error is retryable unless this
        /// is `Some(false)`.
        should_retry: Option<bool>,
    },
    /// The stream ended early after some of the response had been decoded.
    #[error("stream interrupted")]
    StreamInterrupted {
        /// Why it ended.
        #[source]
        cause: Box<ProviderError>,
        /// Everything decoded before it ended.
        decoded: Box<DecodedResponse>,
    },
    /// The caller cancelled the request.
    #[error("cancelled")]
    Cancelled,
}

impl ProviderError {
    /// The error for a non-success `status` that the adapter has no better
    /// explanation for, by the [default mapping](self#status-mapping).
    ///
    /// `detail` is what the adapter chose to keep of the response; its
    /// [`status`](ErrorDetail::status) becomes `status`. `retry_after` and
    /// `should_retry` are the server's hints, as [`HttpStatusError`] holds
    /// them. Every retryable variant carries `should_retry` on, and only a
    /// rate limit or an overload carries `retry_after`.
    ///
    /// ```
    /// use http::StatusCode;
    /// use verona_provider::error::{ErrorDetail, ProviderError};
    ///
    /// let map = |status, should_retry| {
    ///     let detail = ErrorDetail::new("it failed");
    ///     ProviderError::from_status(status, detail, None, should_retry)
    /// };
    /// let error = map(StatusCode::INTERNAL_SERVER_ERROR, None);
    /// assert!(matches!(error, ProviderError::Server { .. }));
    /// assert!(error.is_retryable());
    /// // The server says that a retry cannot help.
    /// let error = map(StatusCode::INTERNAL_SERVER_ERROR, Some(false));
    /// assert!(matches!(error, ProviderError::Server { .. }));
    /// assert!(!error.is_retryable());
    /// ```
    #[must_use]
    pub fn from_status(
        status: StatusCode,
        mut detail: ErrorDetail,
        retry_after: Option<Duration>,
        should_retry: Option<bool>,
    ) -> Self {
        let code = status.as_u16();
        detail.status = Some(code);
        let by_status = is_retryable_status(status);
        if matches!(code, 401 | 403) {
            Self::Auth(detail)
        } else if code == 429 {
            Self::RateLimited {
                detail,
                retry_after,
                should_retry,
            }
        } else if status.is_redirection() {
            Self::InvalidRequest(detail)
        } else if matches!(code, 503 | 529) || (!by_status && should_retry == Some(true)) {
            Self::Overloaded {
                detail,
                retry_after,
                should_retry,
            }
        } else if !by_status {
            Self::InvalidRequest(detail)
        } else if code == 408 {
            Self::Network {
                detail,
                should_retry,
            }
        } else {
            Self::Server {
                detail,
                should_retry,
            }
        }
    }

    /// The error for a failure to send a request or to read its response.
    ///
    /// - A rejected response ([`HttpError::Status`]) is what `status` makes
    ///   of it: the adapter's refinements, then
    ///   [`from_status`](Self::from_status).
    /// - A request that local admission refused stays
    ///   [`Admission`](Self::Admission).
    /// - An invalid client configuration, or a request that could not be
    ///   built, is [`InvalidRequest`](Self::InvalidRequest). Nothing was
    ///   sent, and sending again cannot help. So is a request that the client
    ///   refused because it cannot read a proxy variable, and a client that
    ///   was not built because it cannot read its proxy address. Their message
    ///   comes from the [`HttpError`], because it says what to correct and
    ///   holds nothing private.
    /// - A failed connection, a timeout and a broken response are
    ///   [`Network`](Self::Network).
    ///
    /// The last two carry the request id, when a response had arrived, and
    /// the text that `message` returns.
    #[must_use]
    pub fn from_http<M: Into<String>>(
        error: HttpError,
        status: impl FnOnce(&HttpStatusError) -> Self,
        message: impl FnOnce(&HttpError) -> M,
    ) -> Self {
        let detail = |error: &HttpError| ErrorDetail {
            request_id: error.request_id().cloned(),
            ..ErrorDetail::new(message(error))
        };
        match error {
            HttpError::Status(response) => status(&response),
            HttpError::Admission(error) => Self::Admission(error),
            HttpError::Proxy(_) | HttpError::ProxyAddress => {
                Self::InvalidRequest(ErrorDetail::new(error.to_string()))
            }
            HttpError::Config(_) | HttpError::Request(_) => Self::InvalidRequest(detail(&error)),
            HttpError::Connect(_)
            | HttpError::FirstByteTimeout { .. }
            | HttpError::IdleTimeout { .. }
            | HttpError::Transport { .. } => Self::Network {
                detail: detail(&error),
                should_retry: None,
            },
        }
    }

    /// The error for a stream that breaks its provider's protocol:
    /// [`Server`](Self::Server) with the code [`MALFORMED_STREAM`].
    ///
    /// A stream that ends too early is a [`Network`](Self::Network) error
    /// instead.
    #[must_use]
    pub fn malformed_stream(
        message: impl Into<String>,
        request_id: Option<ProviderRequestId>,
    ) -> Self {
        Self::Server {
            detail: ErrorDetail {
                code: Some(MALFORMED_STREAM.to_owned()),
                request_id,
                ..ErrorDetail::new(message)
            },
            should_retry: None,
        }
    }

    /// The closed failure category, independent of any provider-supplied text.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Auth(_) => "auth",
            Self::RateLimited { .. } => "rate_limited",
            Self::Overloaded { .. } => "overloaded",
            Self::InvalidRequest(_) => "invalid_request",
            Self::ContextTooLong(_) => "context_too_long",
            Self::Network { .. } => "network",
            Self::Server { .. } => "server",
            Self::StreamInterrupted { .. } => "stream_interrupted",
            Self::Admission(_) => "admission",
            Self::Cancelled => "cancelled",
        }
    }

    /// Whether sending the same request again may succeed. After a rate
    /// limit, an overload, a network error or a server error it may, unless
    /// the server said that a retry cannot help.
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
            Self::RateLimited { should_retry, .. }
            | Self::Overloaded { should_retry, .. }
            | Self::Network { should_retry, .. }
            | Self::Server { should_retry, .. } => should_retry.unwrap_or(true),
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
            | Self::Network { detail, .. }
            | Self::Server { detail, .. }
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
    use verona_types::error::ErrorChain;

    use super::*;
    use crate::http::{HttpClient, HttpConfig, ProxyConfig};
    use crate::ratelimit::RateLimitError;

    fn status(code: u16) -> StatusCode {
        StatusCode::from_u16(code).expect("a valid status")
    }

    /// Maps `code` with a retry hint, and checks that the detail and the hint
    /// arrive.
    fn from_status(code: u16, should_retry: Option<bool>) -> ProviderError {
        let after = Some(Duration::from_secs(7));
        let detail = ErrorDetail {
            code: Some("future_code".into()),
            request_id: Some("req_1".into()),
            ..ErrorDetail::new("it failed")
        };
        let error = ProviderError::from_status(status(code), detail.clone(), after, should_retry);
        assert_eq!(
            error.detail(),
            Some(&ErrorDetail {
                status: Some(code),
                ..detail
            })
        );
        let hinted = matches!(error.kind(), "rate_limited" | "overloaded");
        assert_eq!(error.retry_after(), after.filter(|_| hinted), "{code}");
        error
    }

    #[test]
    fn each_status_has_one_default_and_the_server_can_overrule_its_retry() {
        // The status, and its kind without `x-should-retry`, with `true` and
        // with `false`.
        let invalid = "invalid_request";
        let cases = [
            (302, invalid, invalid, invalid),
            (307, invalid, invalid, invalid),
            (308, invalid, invalid, invalid),
            (400, invalid, "overloaded", invalid),
            (401, "auth", "auth", "auth"),
            (402, invalid, "overloaded", invalid),
            (403, "auth", "auth", "auth"),
            (404, invalid, "overloaded", invalid),
            (408, "network", "network", "network"),
            (409, "server", "server", "server"),
            (413, invalid, "overloaded", invalid),
            (422, invalid, "overloaded", invalid),
            (429, "rate_limited", "rate_limited", "rate_limited"),
            (500, "server", "server", "server"),
            (501, invalid, "overloaded", invalid),
            (502, "server", "server", "server"),
            (503, "overloaded", "overloaded", "overloaded"),
            (504, "server", "server", "server"),
            (505, invalid, "overloaded", invalid),
            (529, "overloaded", "overloaded", "overloaded"),
            (599, "server", "server", "server"),
        ];
        for (code, absent, yes, no) in cases {
            assert_eq!(from_status(code, None).kind(), absent, "{code}");
            assert_eq!(from_status(code, Some(true)).kind(), yes, "{code} true");
            assert_eq!(from_status(code, Some(false)).kind(), no, "{code} false");
        }
    }

    #[test]
    fn the_default_retries_exactly_the_retryable_statuses() {
        for code in 100..=999 {
            assert_eq!(
                from_status(code, None).is_retryable(),
                is_retryable_status(status(code)),
                "{code}"
            );
            // The header decides, except for a redirect or a rejected
            // credential.
            let fixed = matches!(code, 300..=399 | 401 | 403);
            assert_eq!(from_status(code, Some(true)).is_retryable(), !fixed);
            assert!(!from_status(code, Some(false)).is_retryable(), "{code}");
        }
    }

    #[test]
    fn failures_without_a_status_keep_the_request_id_and_the_adapters_message() {
        let client = HttpClient::new(HttpConfig {
            proxy: ProxyConfig::Disabled,
            ..HttpConfig::default()
        })
        .expect("a client");
        let source = || client.post("not a URL").build().expect_err("a bad URL");
        let after = Duration::from_secs(5);
        let request_id = || Some(ProviderRequestId::new("req_1"));
        let cases = [
            (HttpError::Config(source()), "invalid_request", None),
            (HttpError::Request(source()), "invalid_request", None),
            (HttpError::Connect(source()), "network", None),
            (HttpError::FirstByteTimeout { after }, "network", None),
            (
                HttpError::IdleTimeout {
                    after,
                    request_id: request_id(),
                },
                "network",
                request_id(),
            ),
            (
                HttpError::Transport {
                    source: source(),
                    request_id: request_id(),
                },
                "network",
                request_id(),
            ),
        ];
        for (failure, kind, request_id) in cases {
            let name = format!("{failure:?}");
            let error = ProviderError::from_http(
                failure,
                |_| panic!("no response was rejected"),
                |_| "the call failed",
            );
            assert_eq!(error.kind(), kind, "{name}");
            let expected = ErrorDetail {
                request_id,
                ..ErrorDetail::new("the call failed")
            };
            assert_eq!(error.detail(), Some(&expected), "{name}");
        }

        let refused = RateLimitError::WaitExpired(after);
        let error = ProviderError::from_http(
            HttpError::Admission(refused.clone()),
            |_| panic!("nothing was sent"),
            |_| -> String { panic!("local admission has its own message") },
        );
        assert_eq!(error, ProviderError::Admission(refused));

        let error = ProviderError::from_http(
            HttpError::ProxyAddress,
            |_| panic!("nothing was sent"),
            |_| -> String { panic!("a proxy address has its own message") },
        );
        let expected = ErrorDetail::new(HttpError::ProxyAddress.to_string());
        assert_eq!(error, ProviderError::InvalidRequest(expected));
    }

    #[test]
    fn a_rejected_response_goes_to_the_adapters_status_mapping() {
        let response = HttpStatusError {
            status: status(503),
            headers: http::HeaderMap::new(),
            request_id: None,
            retry_after: None,
            should_retry: None,
            body: "private".into(),
        };
        let error = ProviderError::from_http(
            HttpError::Status(Box::new(response)),
            |response| {
                assert_eq!(response.body, "private");
                ProviderError::ContextTooLong(ErrorDetail::new("refined"))
            },
            |_| -> String { panic!("the status mapping writes the message") },
        );
        assert_eq!(
            error,
            ProviderError::ContextTooLong(ErrorDetail::new("refined"))
        );
    }

    #[test]
    fn a_malformed_stream_is_a_retryable_server_error_with_one_code() {
        let error = ProviderError::malformed_stream("an unknown block", Some("req_1".into()));
        assert_eq!(
            error,
            ProviderError::Server {
                detail: ErrorDetail {
                    message: "an unknown block".into(),
                    status: None,
                    code: Some("malformed_stream".into()),
                    request_id: Some("req_1".into()),
                },
                should_retry: None
            }
        );
        assert!(error.is_retryable());
    }

    #[test]
    fn retryability_follows_the_taxonomy_and_the_servers_answer() {
        let detail = ErrorDetail::new;
        let limited = |should_retry| ProviderError::RateLimited {
            detail: detail("r"),
            retry_after: None,
            should_retry,
        };
        let overloaded = |should_retry| ProviderError::Overloaded {
            detail: detail("o"),
            retry_after: Some(Duration::from_secs(1)),
            should_retry,
        };
        let network = |should_retry| ProviderError::Network {
            detail: detail("n"),
            should_retry,
        };
        let server = |should_retry| ProviderError::Server {
            detail: detail("s"),
            should_retry,
        };
        let retryable = [
            limited(None),
            limited(Some(true)),
            overloaded(None),
            overloaded(Some(true)),
            network(None),
            network(Some(true)),
            server(None),
            server(Some(true)),
        ];
        let final_ = [
            limited(Some(false)),
            overloaded(Some(false)),
            network(Some(false)),
            server(Some(false)),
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
            should_retry: None,
        });
        assert!(overloaded.is_retryable());
        assert_eq!(overloaded.retry_after(), Some(Duration::from_secs(2)));
        assert_eq!(
            overloaded.detail().and_then(|d| d.request_id.as_ref()),
            Some(&"req_1".into())
        );
        assert_eq!(overloaded.to_string(), "stream interrupted");
        assert_eq!(
            ErrorChain::new(&overloaded).to_string(),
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
