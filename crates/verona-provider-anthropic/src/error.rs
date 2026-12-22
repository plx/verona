//! Mapping Anthropic failures onto the provider error taxonomy.
//!
//! Owned by #93: Anthropic: client with auth, error mapping, and usage.
//!
//! [`map_http_error`] turns anything [`HttpClient`] can report while sending
//! a Messages request or reading its body into a [`ProviderError`], and
//! [`map_status_error`] does the same for a non-success response. Errors
//! that arrive inside a `200` stream as `error` events are decoded by
//! [`crate::stream`], which maps them with the same table.
//!
//! # Mapping
//!
//! An error names its failure in `error.type`, which is read once as an
//! [`AnthropicErrorType`]. The API may use a type with a status other than
//! its usual one (it sends `invalid_request_error` for several 4xx statuses
//! and `timeout_error` with a 500 as well as a 504), so the type decides
//! first, in the same way for an error response and a stream's `error`
//! event.
//!
//! | `error.type` | [`AnthropicErrorType`] | Usual status | [`ProviderError`] |
//! | --- | --- | --- | --- |
//! | `authentication_error` | [`Authentication`](AnthropicErrorType::Authentication) | 401 | [`Auth`](ProviderError::Auth) |
//! | `billing_error` | [`Billing`](AnthropicErrorType::Billing) | 402 | [`Auth`](ProviderError::Auth) |
//! | `permission_error` | [`Permission`](AnthropicErrorType::Permission) | 403 | [`Auth`](ProviderError::Auth) |
//! | `rate_limit_error` | [`RateLimit`](AnthropicErrorType::RateLimit) | 429 | [`RateLimited`](ProviderError::RateLimited), with the `retry-after` hint |
//! | `overloaded_error` | [`Overloaded`](AnthropicErrorType::Overloaded) | 529 | [`Overloaded`](ProviderError::Overloaded), with the `retry-after` hint |
//! | `invalid_request_error` saying the prompt is too long | [`InvalidRequest`](AnthropicErrorType::InvalidRequest) | 400 | [`ContextTooLong`](ProviderError::ContextTooLong) |
//! | any other `invalid_request_error` | [`InvalidRequest`](AnthropicErrorType::InvalidRequest) | 400 | [`InvalidRequest`](ProviderError::InvalidRequest) |
//! | `not_found_error` | [`NotFound`](AnthropicErrorType::NotFound) | 404 | [`InvalidRequest`](ProviderError::InvalidRequest) |
//! | `request_too_large` | [`RequestTooLarge`](AnthropicErrorType::RequestTooLarge) | 413 | [`InvalidRequest`](ProviderError::InvalidRequest), code `request_too_large` |
//! | `conflict_error` | [`Conflict`](AnthropicErrorType::Conflict) | 409 | by its status, which is [`Server`](ProviderError::Server) |
//! | `api_error` | [`Api`](AnthropicErrorType::Api) | 500 | by its status, which is [`Server`](ProviderError::Server) |
//! | `timeout_error` | [`Timeout`](AnthropicErrorType::Timeout) | 504 | by its status, which is [`Server`](ProviderError::Server) |
//!
//! The last three types say no more than their status does. An error response
//! with one of them, or without a documented type (an
//! [`Unknown`](AnthropicErrorType::Unknown) one, or a body that is not an API
//! error object, such as an HTML page from a proxy), maps by its status. Two
//! statuses have a meaning of their own here:
//!
//! - 402 is [`Auth`](ProviderError::Auth), as for a `billing_error`: the
//!   account needs attention, not the request.
//! - 400 is [`ContextTooLong`](ProviderError::ContextTooLong) when the
//!   message says the prompt is too long.
//!
//! Every other status takes the
//! [shared default](verona_provider::error#status-mapping), which also
//! follows the response's `x-should-retry` header, as the API's
//! [documentation](https://platform.claude.com/docs/en/api/errors#retries)
//! asks. So an `api_error` with `x-should-retry: false` is still
//! [`Server`](ProviderError::Server) but is not retried. A stream's `error`
//! event has no status of its own, so when its type does not decide it is
//! [`Server`](ProviderError::Server).
//!
//! The header does not change the variant that a type decides. A
//! `rate_limit_error` or an `overloaded_error` carries the header, so with
//! `x-should-retry: false` it is not retried either. An `error` event has no
//! such header.
//!
//! The taxonomy has no variant for a request over the API's size limit in
//! bytes, so that is an [`InvalidRequest`](ProviderError::InvalidRequest)
//! whose [`ErrorDetail::code`] is [`REQUEST_TOO_LARGE`].
//!
//! # Context too long
//!
//! The API reports input longer than the model's context window as an
//! `invalid_request_error` whose message says "prompt is too long", with no
//! error code. [`is_prompt_too_long`] reads the message for that one phrase,
//! for error responses and stream `error` events alike, and the Bedrock and
//! Vertex adapters use it for the same Claude errors. If the wording ever
//! changes, the error degrades to
//! [`InvalidRequest`](ProviderError::InvalidRequest), which is not retried
//! either. Input plus `max_tokens` over the window is not an error on
//! current models: the response stops with
//! [`ContextWindowExceeded`](verona_provider::event::StopReason::ContextWindowExceeded).
//!
//! # Data retention
//!
//! An organization with zero data retention gets an `invalid_request_error`
//! for a model that Anthropic serves only with retention
//! ([data retention](https://platform.claude.com/docs/en/manage-claude/api-and-data-retention#model-specific-data-retention-requirements)).
//! The API has no code for it, so the message is read for one phrase, and the
//! error gets the code [`DATA_RETENTION_REQUIRED`]. For the Claude Mythos
//! models the API sends a `not_found_error` instead, which can also mean that
//! the organization has no access to the model. That error stays as it is.
//!
//! # Detail
//!
//! Every mapped error carries an [`ErrorDetail`] with the API's message and
//! a code: [`DATA_RETENTION_REQUIRED`] as above, the error's
//! `details.error_code` when it has one, such as
//! `enforced_spend_limit_reached` on a 429 for a monthly spend cap, and
//! otherwise `error.type`. An error response adds its HTTP status and the
//! request id from the `request-id` header, or from the body's `request_id`
//! when the header is missing. A stream's `error` event has no status, and
//! its request id is the event's own `request_id` when that is not empty,
//! and otherwise the one from the response headers.
//!
//! ```
//! use std::time::Duration;
//! use http::{HeaderMap, StatusCode};
//! use verona_provider::error::ProviderError;
//! use verona_provider::http::HttpStatusError;
//! use verona_provider_anthropic::error::map_status_error;
//!
//! let response = HttpStatusError {
//!     status: StatusCode::from_u16(529)?,
//!     headers: HeaderMap::new(),
//!     request_id: Some("req_1".into()),
//!     retry_after: Some(Duration::from_secs(3)),
//!     should_retry: None,
//!     body: r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#.into(),
//! };
//! let error = map_status_error(&response);
//! assert!(matches!(error, ProviderError::Overloaded { .. }));
//! assert_eq!(error.retry_after(), Some(Duration::from_secs(3)));
//! let detail = error.detail().expect("a detail");
//! assert_eq!(detail.code.as_deref(), Some("overloaded_error"));
//! assert_eq!(detail.request_id, Some("req_1".into()));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! [`HttpClient`]: verona_provider::http::HttpClient

use std::time::Duration;

use serde_json::Value;
use verona_provider::error::{DATA_RETENTION_REQUIRED, ErrorDetail, ProviderError};
use verona_provider::http::{HttpError, HttpStatusError};

use crate::wire::ErrorResponse;
use verona_types::ProviderRequestId;
use verona_types::error::ErrorChain;

/// The phrase in the message of an `invalid_request_error` whose input is
/// longer than the model's context window.
const PROMPT_TOO_LONG: &str = "prompt is too long";

/// The phrase in the message of an `invalid_request_error` for a model that
/// the organization's data retention does not allow, as documented on
/// 22 December 2026.
const NEEDS_DATA_RETENTION: &str = "must have data retention enabled";

/// The [`ErrorDetail::code`] of a request over the API's size limit in bytes:
/// the API's `request_too_large` error type, kept when the body lacks it.
pub const REQUEST_TOO_LARGE: &str = "request_too_large";

/// The most characters of a body that is not an API error object to keep as
/// the message. Proxies sometimes answer with a whole HTML page.
const MAX_RAW_MESSAGE_CHARS: usize = 512;

/// An error type the API names in `error.type`, in an error response's body
/// or a stream's `error` event.
///
/// The documented types each have a variant. A type the API adds later is
/// [`Unknown`](Self::Unknown), which maps by status when there is one (see
/// the [module docs](self)). The wire string itself is kept as the error's
/// [`ErrorDetail::code`], so nothing is lost.
///
/// ```
/// use verona_provider_anthropic::error::AnthropicErrorType;
///
/// assert_eq!(
///     AnthropicErrorType::parse("overloaded_error"),
///     AnthropicErrorType::Overloaded
/// );
/// assert_eq!(
///     AnthropicErrorType::parse("brand_new_error"),
///     AnthropicErrorType::Unknown
/// );
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnthropicErrorType {
    /// `invalid_request_error`: the request's format or content is wrong,
    /// usually with a 400 but also with other 4xx statuses.
    InvalidRequest,
    /// `authentication_error`: the credential is malformed, revoked or
    /// expired (401).
    Authentication,
    /// `billing_error`: the account's billing or payment details need
    /// attention (402).
    Billing,
    /// `permission_error`: the credential may not use the resource (403).
    Permission,
    /// `not_found_error`: the resource does not exist (404).
    NotFound,
    /// `conflict_error`: the request conflicts with the current state of a
    /// resource (409).
    Conflict,
    /// `request_too_large`: the request is over the size limit in bytes
    /// (413).
    RequestTooLarge,
    /// `rate_limit_error`: the account hit a rate limit or a spend limit
    /// (429).
    RateLimit,
    /// `api_error`: an unexpected error inside the API (500).
    Api,
    /// `timeout_error`: the request timed out while processing (504, and
    /// sometimes 500).
    Timeout,
    /// `overloaded_error`: the API is temporarily overloaded (529).
    Overloaded,
    /// Any other type, such as one the API adds later.
    Unknown,
}

impl AnthropicErrorType {
    /// The type that the wire string `kind` names. Matching is exact, as the
    /// API spells types in lower case.
    #[must_use]
    pub fn parse(kind: &str) -> Self {
        match kind {
            "invalid_request_error" => Self::InvalidRequest,
            "authentication_error" => Self::Authentication,
            "billing_error" => Self::Billing,
            "permission_error" => Self::Permission,
            "not_found_error" => Self::NotFound,
            "conflict_error" => Self::Conflict,
            "request_too_large" => Self::RequestTooLarge,
            "rate_limit_error" => Self::RateLimit,
            "api_error" => Self::Api,
            "timeout_error" => Self::Timeout,
            "overloaded_error" => Self::Overloaded,
            _ => Self::Unknown,
        }
    }
}

/// Whether `message` reports input longer than the model's context window:
/// it contains "prompt is too long", in any case.
///
/// Claude uses the same phrase on Bedrock and Vertex, so those adapters use
/// this check too.
///
/// ```
/// use verona_provider_anthropic::error::is_prompt_too_long;
///
/// assert!(is_prompt_too_long("Prompt is too long: 1000001 tokens > 1000000 maximum"));
/// assert!(!is_prompt_too_long("max_tokens: too big"));
/// ```
#[must_use]
pub fn is_prompt_too_long(message: &str) -> bool {
    message
        .as_bytes()
        .windows(PROMPT_TOO_LONG.len())
        .any(|window| window.eq_ignore_ascii_case(PROMPT_TOO_LONG.as_bytes()))
}

/// Map a failure from [`HttpClient`](verona_provider::http::HttpClient) while
/// sending a Messages request or reading its response.
///
/// [`HttpError::Status`] maps as [`map_status_error`] describes, and the
/// rest as [`ProviderError::from_http`] does, with the error and its causes
/// as the message.
#[must_use]
pub fn map_http_error(error: HttpError) -> ProviderError {
    ProviderError::from_http(error, map_status_error, |error| {
        ErrorChain::new(error).to_string()
    })
}

/// Map a non-success response from the Messages API.
///
/// See the [module docs](self) for the mapping. A body that is not an API
/// error object maps by status alone, with the start of the body (or the
/// status's reason phrase, if the body is empty) as the message.
#[must_use]
pub fn map_status_error(response: &HttpStatusError) -> ProviderError {
    let status = response.status.as_u16();
    let parsed = serde_json::from_str::<ErrorResponse>(&response.body).ok();
    let kind = parsed.as_ref().map(|body| body.error.kind.as_str());
    let message = parsed
        .as_ref()
        .map_or_else(|| raw_message(response), |body| body.error.message.clone());
    let class = classify(kind.map(AnthropicErrorType::parse), Some(status), &message);
    let details = parsed
        .as_ref()
        .and_then(|body| body.error.extra.get("details"));
    let code = error_code(kind, details, &message)
        .map(str::to_owned)
        .or_else(|| (status == 413).then(|| REQUEST_TOO_LARGE.to_owned()));
    let request_id = response.request_id.clone().or_else(|| {
        parsed
            .as_ref()
            .and_then(|body| body.request_id.clone())
            .filter(|id| !id.is_empty())
            .map(ProviderRequestId::from)
    });
    let detail = ErrorDetail {
        message,
        status: Some(status),
        code,
        request_id,
    };
    match class {
        Some(class) => class.error(detail, response.retry_after, response.should_retry),
        None => ProviderError::from_status(
            response.status,
            detail,
            response.retry_after,
            response.should_retry,
        ),
    }
}

/// The [`ProviderError`] variant that the API's own error reporting picks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    Auth,
    RateLimited,
    Overloaded,
    ContextTooLong,
    InvalidRequest,
    Server,
}

impl Class {
    /// The error of this class. Only the retryable classes carry
    /// `should_retry`, and only rate limits and overloads `retry_after`.
    pub(crate) fn error(
        self,
        detail: ErrorDetail,
        retry_after: Option<Duration>,
        should_retry: Option<bool>,
    ) -> ProviderError {
        match self {
            Self::Auth => ProviderError::Auth(detail),
            Self::RateLimited => ProviderError::RateLimited {
                detail,
                retry_after,
                should_retry,
            },
            Self::Overloaded => ProviderError::Overloaded {
                detail,
                retry_after,
                should_retry,
            },
            Self::ContextTooLong => ProviderError::ContextTooLong(detail),
            Self::InvalidRequest => ProviderError::InvalidRequest(detail),
            Self::Server => ProviderError::Server {
                detail,
                should_retry,
            },
        }
    }
}

/// Classify an error the API reported, in an error response or a stream's
/// `error` event, by what the API documents.
///
/// A documented `kind` decides first, unless it only restates its status.
/// Then a response's `status` may have a meaning of its own. `message` tells
/// a prompt that is too long from other invalid requests. `None` means that
/// nothing here decides: a response takes the shared default for its status,
/// and a stream event, which has none, is a server error.
pub(crate) fn classify(
    kind: Option<AnthropicErrorType>,
    status: Option<u16>,
    message: &str,
) -> Option<Class> {
    use AnthropicErrorType as Type;
    match kind {
        Some(Type::Authentication | Type::Permission | Type::Billing) => Some(Class::Auth),
        Some(Type::RateLimit) => Some(Class::RateLimited),
        Some(Type::Overloaded) => Some(Class::Overloaded),
        Some(Type::InvalidRequest) if is_prompt_too_long(message) => Some(Class::ContextTooLong),
        Some(Type::InvalidRequest | Type::NotFound | Type::RequestTooLarge) => {
            Some(Class::InvalidRequest)
        }
        Some(Type::Api | Type::Timeout | Type::Conflict | Type::Unknown) | None => match status {
            // A billing problem, whatever wrote the body.
            Some(402) => Some(Class::Auth),
            Some(400) if is_prompt_too_long(message) => Some(Class::ContextTooLong),
            _ => None,
        },
    }
}

/// The [`ErrorDetail::code`] of an error object with type `kind`, `details`
/// and `message`: [`DATA_RETENTION_REQUIRED`] when the message says so, the
/// details' `error_code` when there is one, and otherwise the type.
pub(crate) fn error_code<'a>(
    kind: Option<&'a str>,
    details: Option<&'a Value>,
    message: &str,
) -> Option<&'a str> {
    if kind.map(AnthropicErrorType::parse) == Some(AnthropicErrorType::InvalidRequest)
        && message.contains(NEEDS_DATA_RETENTION)
    {
        return Some(DATA_RETENTION_REQUIRED);
    }
    details
        .and_then(|details| details.get("error_code"))
        .and_then(Value::as_str)
        .or(kind)
}

/// A message for a body that is not an API error object.
fn raw_message(response: &HttpStatusError) -> String {
    let body = response.body.trim();
    if body.is_empty() {
        return response
            .status
            .canonical_reason()
            .unwrap_or("the request failed")
            .to_owned();
    }
    match body.char_indices().nth(MAX_RAW_MESSAGE_CHARS) {
        Some((cut, _)) => format!("{}…", &body[..cut]),
        None => body.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use http::{HeaderMap, StatusCode};
    use serde_json::json;

    use verona_provider::sse::SseEvent;

    use super::*;
    use crate::stream::StreamDecoder;

    fn response(status: u16, body: impl Into<String>) -> HttpStatusError {
        HttpStatusError {
            status: StatusCode::from_u16(status).expect("valid status"),
            headers: HeaderMap::new(),
            request_id: None,
            retry_after: None,
            should_retry: None,
            body: body.into(),
        }
    }

    fn api_body(kind: &str, message: &str) -> String {
        json!({
            "type": "error",
            "error": {"type": kind, "message": message},
            "request_id": "req_body",
        })
        .to_string()
    }

    #[test]
    fn every_documented_type_maps_by_type() {
        let cases = [
            (
                400,
                "invalid_request_error",
                "max_tokens: too big",
                "invalid_request",
            ),
            (
                400,
                "invalid_request_error",
                "prompt is too long: 1000123 tokens > 1000000 maximum",
                "context_too_long",
            ),
            (401, "authentication_error", "invalid x-api-key", "auth"),
            (402, "billing_error", "Billing error", "auth"),
            (403, "permission_error", "Permission denied", "auth"),
            (
                404,
                "not_found_error",
                "model: claude-nope",
                "invalid_request",
            ),
            (
                413,
                "request_too_large",
                "Request too large",
                "invalid_request",
            ),
            (409, "conflict_error", "Conflict", "server"),
            (429, "rate_limit_error", "Rate limited", "rate_limited"),
            (500, "api_error", "Internal server error", "server"),
            (504, "timeout_error", "Request timed out", "server"),
            (529, "overloaded_error", "Overloaded", "overloaded"),
        ];
        for (status, kind, message, expected) in cases {
            let error = map_status_error(&response(status, api_body(kind, message)));
            assert_eq!(error.kind(), expected, "{status} {kind}");
            let detail = error.detail().expect("a detail");
            assert_eq!(detail.message, message);
            assert_eq!(detail.status, Some(status));
            assert_eq!(detail.code.as_deref(), Some(kind));
            assert_eq!(detail.request_id, Some("req_body".into()));
        }
    }

    #[test]
    fn every_documented_type_parses_and_others_are_unknown() {
        use AnthropicErrorType as Type;
        let cases = [
            ("invalid_request_error", Type::InvalidRequest),
            ("authentication_error", Type::Authentication),
            ("billing_error", Type::Billing),
            ("permission_error", Type::Permission),
            ("not_found_error", Type::NotFound),
            ("conflict_error", Type::Conflict),
            ("request_too_large", Type::RequestTooLarge),
            ("rate_limit_error", Type::RateLimit),
            ("api_error", Type::Api),
            ("timeout_error", Type::Timeout),
            ("overloaded_error", Type::Overloaded),
            ("brand_new_error", Type::Unknown),
            ("Overloaded_Error", Type::Unknown),
            ("", Type::Unknown),
        ];
        for (kind, expected) in cases {
            assert_eq!(AnthropicErrorType::parse(kind), expected, "{kind:?}");
        }
    }

    #[test]
    fn the_prompt_too_long_phrase_matches_in_any_case() {
        assert!(is_prompt_too_long(
            "prompt is too long: 1000123 tokens > 1000000 maximum"
        ));
        assert!(is_prompt_too_long("Prompt is too long"));
        assert!(is_prompt_too_long("input rejected: PROMPT IS TOO LONG."));
        assert!(!is_prompt_too_long("prompt is too lon"));
        assert!(!is_prompt_too_long("the prompt was too long"));
        assert!(!is_prompt_too_long(""));
        // Non-ASCII text around the phrase is fine.
        assert!(is_prompt_too_long("é prompt is too long é"));
    }

    /// One error object, sent once as an error response's body with `status`
    /// and once as a stream's `error` event.
    fn both_ways(status: u16, error: &Value) -> (ProviderError, ProviderError) {
        let body = json!({"type": "error", "error": error, "request_id": "req_both"}).to_string();
        let from_response = map_status_error(&response(status, body.clone()));
        let event = SseEvent {
            event: "error".into(),
            data: body,
            id: String::new(),
        };
        let from_stream = StreamDecoder::new()
            .decode(&event)
            .expect_err("an error event fails the stream");
        (from_response, from_stream)
    }

    #[test]
    fn responses_and_stream_events_classify_alike() {
        let documented = [
            (400, "invalid_request_error", "invalid_request"),
            (401, "authentication_error", "auth"),
            (402, "billing_error", "auth"),
            (403, "permission_error", "auth"),
            (404, "not_found_error", "invalid_request"),
            (409, "conflict_error", "server"),
            (413, "request_too_large", "invalid_request"),
            (429, "rate_limit_error", "rate_limited"),
            (500, "api_error", "server"),
            (504, "timeout_error", "server"),
            (529, "overloaded_error", "overloaded"),
        ];
        let mut cases: Vec<(u16, Value, &str, &str)> = documented
            .into_iter()
            .map(|(status, kind, expected)| {
                let error = json!({"type": kind, "message": "it failed"});
                (status, error, expected, kind)
            })
            .collect();
        cases.push((
            400,
            json!({
                "type": "invalid_request_error",
                "message": "Prompt is too long: 1000001 tokens > 1000000 maximum",
            }),
            "context_too_long",
            "invalid_request_error",
        ));
        cases.push((
            429,
            json!({
                "type": "rate_limit_error",
                "message": "You have reached your API usage limits.",
                "details": {"error_code": "enforced_spend_limit_reached"},
            }),
            "rate_limited",
            "enforced_spend_limit_reached",
        ));
        let no_retention = "In order to access this model, your organization or workspace must \
                            have data retention enabled.";
        for (status, kind, code) in [
            (400, "invalid_request_error", DATA_RETENTION_REQUIRED),
            // Only the documented type has the meaning.
            (404, "not_found_error", "not_found_error"),
        ] {
            let error = json!({"type": kind, "message": no_retention});
            cases.push((status, error, "invalid_request", code));
        }

        for (status, error, expected, code) in cases {
            let (from_response, from_stream) = both_ways(status, &error);
            assert_eq!(from_response.kind(), expected, "{status} {error}");
            assert_eq!(from_stream.kind(), expected, "stream {error}");
            let response_detail = from_response.detail().expect("a detail");
            let stream_detail = from_stream.detail().expect("a detail");
            assert_eq!(response_detail.code.as_deref(), Some(code), "{error}");
            assert_eq!(stream_detail.code.as_deref(), Some(code), "stream {error}");
            assert_eq!(response_detail.message, stream_detail.message);
            assert_eq!(response_detail.request_id, Some("req_both".into()));
            assert_eq!(stream_detail.request_id, Some("req_both".into()));
            assert_eq!(response_detail.status, Some(status));
            assert_eq!(stream_detail.status, None);
        }
    }

    #[test]
    fn without_a_status_an_unknown_or_missing_type_is_a_server_error() {
        for message in ["it failed", "prompt is too long"] {
            for error in [
                json!({"type": "brand_new_error", "message": message}),
                json!({"message": message}),
            ] {
                let (_, from_stream) = both_ways(500, &error);
                assert_eq!(from_stream.kind(), "server", "{error}");
            }
        }
    }

    #[test]
    fn the_type_wins_over_the_status() {
        // The API sends `timeout_error` with a 500 and `invalid_request_error`
        // with 4xx statuses other than 400.
        let error = map_status_error(&response(500, api_body("timeout_error", "slow")));
        assert_eq!(error.kind(), "server");
        let error = map_status_error(&response(422, api_body("invalid_request_error", "no")));
        assert_eq!(error.kind(), "invalid_request");
        let error = map_status_error(&response(
            413,
            api_body("invalid_request_error", "Prompt is too long"),
        ));
        assert_eq!(error.kind(), "context_too_long");
    }

    #[test]
    fn unknown_types_and_raw_bodies_map_by_status() {
        for status in 300..=599 {
            for should_retry in [None, Some(true), Some(false)] {
                for (body, code) in [
                    (api_body("brand_new_error", "x"), Some("brand_new_error")),
                    ("<html>upstream said no</html>".to_owned(), None),
                ] {
                    let mut failed = response(status, body);
                    failed.retry_after = Some(Duration::from_secs(2));
                    failed.should_retry = should_retry;
                    let error = map_status_error(&failed);
                    let detail = error.detail().expect("a detail").clone();
                    let code = code.or((status == 413).then_some(REQUEST_TOO_LARGE));
                    assert_eq!(detail.code.as_deref(), code, "{status}");
                    let expected = if status == 402 {
                        ProviderError::Auth(detail)
                    } else {
                        let after = failed.retry_after;
                        ProviderError::from_status(failed.status, detail, after, should_retry)
                    };
                    assert_eq!(error, expected, "{status} {should_retry:?}");
                }
            }
        }
    }

    #[test]
    fn the_should_retry_header_decides_for_types_that_restate_their_status() {
        let retried = |status, kind, should_retry| {
            let mut failed = response(status, api_body(kind, "x"));
            failed.should_retry = should_retry;
            map_status_error(&failed).is_retryable()
        };
        for (status, kind) in [
            (500, "api_error"),
            (504, "timeout_error"),
            (500, "timeout_error"),
            (409, "conflict_error"),
        ] {
            let mut failed = response(status, api_body(kind, "x"));
            failed.should_retry = Some(false);
            assert_eq!(map_status_error(&failed).kind(), "server", "{kind}");
            assert!(retried(status, kind, None), "{kind}");
            assert!(retried(status, kind, Some(true)), "{kind}");
            assert!(!retried(status, kind, Some(false)), "{kind}");
        }
        // These types decide, so the header does not change them.
        for (status, kind) in [
            (400, "invalid_request_error"),
            (401, "authentication_error"),
            (413, "request_too_large"),
        ] {
            for should_retry in [None, Some(true), Some(false)] {
                assert!(!retried(status, kind, should_retry), "{kind}");
            }
        }
    }

    #[test]
    fn a_rate_limit_or_an_overload_keeps_its_class_when_the_server_wants_no_retry() {
        for (status, kind, class) in [
            (429, "rate_limit_error", "rate_limited"),
            (529, "overloaded_error", "overloaded"),
            // The type decides the class, whatever the status.
            (500, "overloaded_error", "overloaded"),
        ] {
            for should_retry in [None, Some(true), Some(false)] {
                let mut failed = response(status, api_body(kind, "x"));
                failed.retry_after = Some(Duration::from_secs(90));
                failed.should_retry = should_retry;
                let error = map_status_error(&failed);
                assert_eq!(error.kind(), class, "{status} {kind}");
                assert_eq!(error.retry_after(), failed.retry_after);
                let retried = should_retry != Some(false);
                assert_eq!(error.is_retryable(), retried, "{kind} {should_retry:?}");
            }
        }
    }

    #[test]
    fn a_raw_413_keeps_the_request_too_large_code() {
        let error = map_status_error(&response(413, "<html>413 Request Entity Too Large</html>"));
        assert_eq!(error.kind(), "invalid_request");
        let detail = error.detail().expect("a detail");
        assert_eq!(detail.code.as_deref(), Some(REQUEST_TOO_LARGE));
        assert_eq!(detail.status, Some(413));
    }

    #[test]
    fn a_raw_400_saying_the_prompt_is_too_long_is_still_recognized() {
        let error = map_status_error(&response(400, "prompt is too long"));
        assert_eq!(error.kind(), "context_too_long");
    }

    #[test]
    fn retry_hints_ride_on_rate_limits_and_overloads() {
        for (status, kind) in [(429, "rate_limit_error"), (529, "overloaded_error")] {
            let mut failed = response(status, api_body(kind, "wait"));
            failed.retry_after = Some(Duration::from_millis(1500));
            let error = map_status_error(&failed);
            assert!(error.is_retryable(), "{kind}");
            assert_eq!(error.retry_after(), Some(Duration::from_millis(1500)));
        }
    }

    #[test]
    fn an_error_code_is_preferred_to_the_type() {
        let body = json!({
            "type": "error",
            "error": {
                "type": "rate_limit_error",
                "message": "You have reached your API usage limits.",
                "details": {"error_code": "enforced_spend_limit_reached"},
            },
            "request_id": "req_cap",
        });
        let error = map_status_error(&response(429, body.to_string()));
        assert_eq!(error.kind(), "rate_limited");
        assert_eq!(
            error.detail().and_then(|d| d.code.as_deref()),
            Some("enforced_spend_limit_reached")
        );
    }

    #[test]
    fn the_header_request_id_wins_over_the_body() {
        let mut failed = response(500, api_body("api_error", "oops"));
        failed.request_id = Some("req_header".into());
        let error = map_status_error(&failed);
        assert_eq!(
            error.detail().and_then(|d| d.request_id.as_ref()),
            Some(&"req_header".into())
        );
    }

    #[test]
    fn empty_and_long_raw_bodies_make_readable_messages() {
        let empty = map_status_error(&response(503, ""));
        assert_eq!(
            empty.detail().map(|d| d.message.as_str()),
            Some("Service Unavailable")
        );
        assert_eq!(
            empty.to_string(),
            "provider overloaded: Service Unavailable (HTTP 503)"
        );

        let long = "é".repeat(MAX_RAW_MESSAGE_CHARS * 2);
        let error = map_status_error(&response(502, long));
        let message = &error.detail().expect("a detail").message;
        assert_eq!(message.chars().count(), MAX_RAW_MESSAGE_CHARS + 1);
        assert!(message.ends_with('…'));
    }

    #[test]
    fn transport_failures_are_network_errors() {
        let error = map_http_error(HttpError::FirstByteTimeout {
            after: Duration::from_secs(5),
        });
        assert_eq!(error.kind(), "network");
        assert!(error.is_retryable());

        let error = map_http_error(HttpError::IdleTimeout {
            after: Duration::from_secs(5),
            request_id: Some("req_idle".into()),
        });
        assert_eq!(error.kind(), "network");
        assert_eq!(
            error.detail().and_then(|d| d.request_id.as_ref()),
            Some(&"req_idle".into())
        );
    }

    #[test]
    fn status_errors_pass_through_the_http_mapping() {
        let error = map_http_error(HttpError::Status(Box::new(response(
            401,
            api_body("authentication_error", "invalid x-api-key"),
        ))));
        assert_eq!(error.kind(), "auth");
        assert!(!error.is_retryable());
    }
}
