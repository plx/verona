//! Mapping Anthropic failures onto the provider error taxonomy.
//!
//! Owned by #93: Anthropic: client with auth, error mapping, and usage.
//!
//! [`map_http_error`] turns anything [`HttpClient`] can report while sending
//! a Messages request or reading its body into a [`ProviderError`], and
//! [`map_status_error`] does the same for a non-success response. Errors
//! that arrive inside a `200` stream as `error` events are mapped by the
//! stream decoder ([`crate::stream`]).
//!
//! # Mapping
//!
//! An error response's body names the failure in `error.type`. The API may
//! use a type with a status other than its usual one (it sends
//! `invalid_request_error` for several 4xx statuses and `timeout_error` with
//! a 500 as well as a 504), so the type decides first, and the status
//! decides only when the body has no type this module knows.
//!
//! | `error.type` | Usual status | [`ProviderError`] |
//! | --- | --- | --- |
//! | `authentication_error` | 401 | [`Auth`](ProviderError::Auth) |
//! | `billing_error` | 402 | [`Auth`](ProviderError::Auth) |
//! | `permission_error` | 403 | [`Auth`](ProviderError::Auth) |
//! | `rate_limit_error` | 429 | [`RateLimited`](ProviderError::RateLimited), with the `retry-after` hint |
//! | `overloaded_error` | 529 | [`Overloaded`](ProviderError::Overloaded), with the `retry-after` hint |
//! | `invalid_request_error` saying the prompt is too long | 400 | [`ContextTooLong`](ProviderError::ContextTooLong) |
//! | any other `invalid_request_error` | 400 | [`InvalidRequest`](ProviderError::InvalidRequest) |
//! | `not_found_error` | 404 | [`InvalidRequest`](ProviderError::InvalidRequest) |
//! | `request_too_large` | 413 | [`InvalidRequest`](ProviderError::InvalidRequest), code `request_too_large` |
//! | `api_error`, `timeout_error` | 500, 504 | [`Server`](ProviderError::Server) |
//!
//! Without a known type, 401, 402 and 403 are [`Auth`](ProviderError::Auth),
//! 429 is [`RateLimited`](ProviderError::RateLimited), 529 is
//! [`Overloaded`](ProviderError::Overloaded), a status worth retrying
//! ([`is_retryable_status`]: 408, 409 and most 5xx) is
//! [`Server`](ProviderError::Server), and anything else is
//! [`InvalidRequest`](ProviderError::InvalidRequest). That covers bodies a
//! proxy wrote, such as an HTML 413 page.
//!
//! The taxonomy has no variant for a request over the API's size limit in
//! bytes, so that is an [`InvalidRequest`](ProviderError::InvalidRequest)
//! whose [`ErrorDetail::code`] is [`REQUEST_TOO_LARGE`], the same mapping the
//! stream decoder uses.
//!
//! # Context too long
//!
//! The API reports input longer than the model's context window as a 400
//! `invalid_request_error` whose message says "prompt is too long", with no
//! error code. This module therefore reads the message for that one phrase
//! ([`PROMPT_TOO_LONG`]). If the wording ever changes, the error degrades to
//! [`InvalidRequest`](ProviderError::InvalidRequest), which is not retried
//! either. Input plus `max_tokens` over the window is not an error on
//! current models: the response stops with
//! [`ContextWindowExceeded`](verona_provider::event::StopReason::ContextWindowExceeded).
//!
//! # Detail
//!
//! Every mapped error carries an [`ErrorDetail`] with the API's message, the
//! HTTP status, the request id (from the `request-id` header, or the body's
//! `request_id` when the header is missing), and a code: the body's
//! `error.details.error_code` when it has one, such as
//! `enforced_spend_limit_reached` on a 429 for a monthly spend cap, and
//! otherwise `error.type`.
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
//! assert_eq!(detail.request_id.as_deref(), Some("req_1"));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! [`HttpClient`]: verona_provider::http::HttpClient

use serde_json::Value;
use verona_provider::error::{ErrorDetail, ProviderError};
use verona_provider::http::{HttpError, HttpStatusError, is_retryable_status};

use crate::wire::ErrorResponse;
use verona_types::error::ErrorChain;

/// The phrase in the message of a 400 `invalid_request_error` whose input is
/// longer than the model's context window. Matched without regard to case.
pub const PROMPT_TOO_LONG: &str = "prompt is too long";

/// The [`ErrorDetail::code`] of a request over the API's size limit in bytes:
/// the API's `request_too_large` error type, kept when the body lacks it.
pub const REQUEST_TOO_LARGE: &str = "request_too_large";

/// The most characters of a body that is not an API error object to keep as
/// the message. Proxies sometimes answer with a whole HTML page.
const MAX_RAW_MESSAGE_CHARS: usize = 512;

/// Map a failure from [`HttpClient`](verona_provider::http::HttpClient) while
/// sending a Messages request or reading its response.
///
/// - [`HttpError::Status`] maps as [`map_status_error`] describes.
/// - Failing to connect, a first-byte or idle timeout, and a connection that
///   breaks while the body is read are [`ProviderError::Network`], carrying
///   the request id when a response had arrived.
/// - An invalid client configuration or a request that could not be built
///   never reached the API; both are
///   [`ProviderError::InvalidRequest`] with no status, since sending again
///   cannot help.
#[must_use]
pub fn map_http_error(error: HttpError) -> ProviderError {
    let request_id = error.request_id().map(str::to_owned);
    let detail = |message: String| ErrorDetail {
        message,
        status: None,
        code: None,
        request_id: request_id.clone(),
    };
    match error {
        HttpError::Status(status) => map_status_error(&status),
        HttpError::Admission(error) => ProviderError::Admission(error),
        HttpError::Config(_) | HttpError::Request(_) => {
            ProviderError::InvalidRequest(detail(ErrorChain::new(&error).to_string()))
        }
        HttpError::Connect(_)
        | HttpError::FirstByteTimeout { .. }
        | HttpError::IdleTimeout { .. }
        | HttpError::Transport { .. } => {
            ProviderError::Network(detail(ErrorChain::new(&error).to_string()))
        }
    }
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
    let class = classify(kind, status, &message);
    let error_code = parsed.as_ref().and_then(|body| {
        body.error
            .extra
            .get("details")
            .and_then(|details| details.get("error_code"))
            .and_then(Value::as_str)
    });
    let code = error_code
        .or(kind)
        .map(str::to_owned)
        .or_else(|| (status == 413).then(|| REQUEST_TOO_LARGE.to_owned()));
    let request_id = response.request_id.clone().or_else(|| {
        parsed
            .as_ref()
            .and_then(|body| body.request_id.clone())
            .filter(|id| !id.is_empty())
    });
    let detail = ErrorDetail {
        message,
        status: Some(status),
        code,
        request_id,
    };
    let retry_after = response.retry_after;
    match class {
        Class::Auth => ProviderError::Auth(detail),
        Class::RateLimited => ProviderError::RateLimited {
            detail,
            retry_after,
        },
        Class::Overloaded => ProviderError::Overloaded {
            detail,
            retry_after,
        },
        Class::ContextTooLong => ProviderError::ContextTooLong(detail),
        Class::InvalidRequest => ProviderError::InvalidRequest(detail),
        Class::Server => ProviderError::Server(detail),
    }
}

/// The [`ProviderError`] variant a failure maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Auth,
    RateLimited,
    Overloaded,
    ContextTooLong,
    InvalidRequest,
    Server,
}

/// Choose a variant from the error type when it is known, and from the
/// status otherwise.
fn classify(kind: Option<&str>, status: u16, message: &str) -> Class {
    match kind {
        Some("authentication_error" | "permission_error" | "billing_error") => Class::Auth,
        Some("rate_limit_error") => Class::RateLimited,
        Some("overloaded_error") => Class::Overloaded,
        Some("invalid_request_error") if says_prompt_too_long(message) => Class::ContextTooLong,
        Some("invalid_request_error" | "not_found_error" | "request_too_large") => {
            Class::InvalidRequest
        }
        Some("api_error" | "timeout_error") => Class::Server,
        _ => match status {
            401..=403 => Class::Auth,
            429 => Class::RateLimited,
            529 => Class::Overloaded,
            400 if says_prompt_too_long(message) => Class::ContextTooLong,
            code if http::StatusCode::from_u16(code).is_ok_and(is_retryable_status) => {
                Class::Server
            }
            _ => Class::InvalidRequest,
        },
    }
}

/// Whether `message` reports input longer than the context window.
fn says_prompt_too_long(message: &str) -> bool {
    message.to_ascii_lowercase().contains(PROMPT_TOO_LONG)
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
    use std::time::Duration;

    use http::{HeaderMap, StatusCode};
    use serde_json::json;

    use super::*;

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

    fn variant(error: &ProviderError) -> &'static str {
        match error {
            ProviderError::Auth(_) => "auth",
            ProviderError::RateLimited { .. } => "rate_limited",
            ProviderError::Overloaded { .. } => "overloaded",
            ProviderError::InvalidRequest(_) => "invalid_request",
            ProviderError::ContextTooLong(_) => "context_too_long",
            ProviderError::Network(_) => "network",
            ProviderError::Server(_) => "server",
            ProviderError::StreamInterrupted { .. } => "stream_interrupted",
            ProviderError::Admission(_) => "admission",
            ProviderError::Cancelled => "cancelled",
        }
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
            (429, "rate_limit_error", "Rate limited", "rate_limited"),
            (500, "api_error", "Internal server error", "server"),
            (504, "timeout_error", "Request timed out", "server"),
            (529, "overloaded_error", "Overloaded", "overloaded"),
        ];
        for (status, kind, message, expected) in cases {
            let error = map_status_error(&response(status, api_body(kind, message)));
            assert_eq!(variant(&error), expected, "{status} {kind}");
            let detail = error.detail().expect("a detail");
            assert_eq!(detail.message, message);
            assert_eq!(detail.status, Some(status));
            assert_eq!(detail.code.as_deref(), Some(kind));
            assert_eq!(detail.request_id.as_deref(), Some("req_body"));
        }
    }

    #[test]
    fn the_type_wins_over_the_status() {
        // The API sends `timeout_error` with a 500 and `invalid_request_error`
        // with 4xx statuses other than 400.
        let error = map_status_error(&response(500, api_body("timeout_error", "slow")));
        assert_eq!(variant(&error), "server");
        let error = map_status_error(&response(422, api_body("invalid_request_error", "no")));
        assert_eq!(variant(&error), "invalid_request");
        let error = map_status_error(&response(
            413,
            api_body("invalid_request_error", "Prompt is too long"),
        ));
        assert_eq!(variant(&error), "context_too_long");
    }

    #[test]
    fn unknown_types_and_raw_bodies_map_by_status() {
        let cases = [
            (400, "invalid_request"),
            (401, "auth"),
            (402, "auth"),
            (403, "auth"),
            (404, "invalid_request"),
            (408, "server"),
            (409, "server"),
            (413, "invalid_request"),
            (429, "rate_limited"),
            (500, "server"),
            (501, "invalid_request"),
            (502, "server"),
            (503, "server"),
            (529, "overloaded"),
        ];
        for (status, expected) in cases {
            let unknown = map_status_error(&response(status, api_body("brand_new_error", "x")));
            assert_eq!(variant(&unknown), expected, "{status} with an unknown type");
            assert_eq!(
                unknown.detail().and_then(|d| d.code.as_deref()),
                Some("brand_new_error")
            );
            let raw = map_status_error(&response(status, "<html>upstream said no</html>"));
            assert_eq!(variant(&raw), expected, "{status} with a raw body");
            assert_eq!(
                raw.detail().map(|d| d.message.as_str()),
                Some("<html>upstream said no</html>")
            );
        }
    }

    #[test]
    fn a_raw_413_keeps_the_request_too_large_code() {
        let error = map_status_error(&response(413, "<html>413 Request Entity Too Large</html>"));
        assert_eq!(variant(&error), "invalid_request");
        let detail = error.detail().expect("a detail");
        assert_eq!(detail.code.as_deref(), Some(REQUEST_TOO_LARGE));
        assert_eq!(detail.status, Some(413));
    }

    #[test]
    fn a_raw_400_saying_the_prompt_is_too_long_is_still_recognized() {
        let error = map_status_error(&response(400, "prompt is too long"));
        assert_eq!(variant(&error), "context_too_long");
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
        assert_eq!(variant(&error), "rate_limited");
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
            error.detail().and_then(|d| d.request_id.as_deref()),
            Some("req_header")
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
            "provider error: Service Unavailable (HTTP 503)"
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
        assert_eq!(variant(&error), "network");
        assert!(error.is_retryable());

        let error = map_http_error(HttpError::IdleTimeout {
            after: Duration::from_secs(5),
            request_id: Some("req_idle".into()),
        });
        assert_eq!(variant(&error), "network");
        assert_eq!(
            error.detail().and_then(|d| d.request_id.as_deref()),
            Some("req_idle")
        );
    }

    #[test]
    fn status_errors_pass_through_the_http_mapping() {
        let error = map_http_error(HttpError::Status(Box::new(response(
            401,
            api_body("authentication_error", "invalid x-api-key"),
        ))));
        assert_eq!(variant(&error), "auth");
        assert!(!error.is_retryable());
    }
}
