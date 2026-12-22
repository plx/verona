//! Map Responses errors to the common provider taxonomy (#196).
//!
//! An error names its failure in `error.code`, or in `error.type` when it has
//! no code. One classifier reads it for error responses and for a stream's
//! error events. It knows these codes:
//!
//! | Code or type | [`ProviderError`] |
//! | --- | --- |
//! | `insufficient_permissions`, `invalid_api_key`, `authentication_error`, `invalid_authentication`, `permission_denied`, `permission_error` | [`Auth`](ProviderError::Auth), with a fixed message |
//! | `insufficient_quota`, `billing_hard_limit_reached`, `billing_not_active`, `billing_error` | [`InvalidRequest`](ProviderError::InvalidRequest), because waiting cannot repair a 429 for a spent quota |
//! | `context_length_exceeded`, `context_window_exceeded` | [`ContextTooLong`](ProviderError::ContextTooLong) |
//! | `server_overloaded`, `overloaded`, `engine_overloaded` | [`Overloaded`](ProviderError::Overloaded) |
//! | `rate_limit_exceeded`, `rate_limit_error` | [`RateLimited`](ProviderError::RateLimited) |
//! | `invalid_request_error`, `invalid_prompt`, `model_not_found`, `invalid_value` | [`InvalidRequest`](ProviderError::InvalidRequest), unless the status is 408, 409, 429, 503 or 529 |
//!
//! The last row is limited because compatible servers put
//! `invalid_request_error` on failures of any kind, so a status that names a
//! temporary cause says more. Any other error response takes the
//! [shared default](verona_provider::error#status-mapping) for its status,
//! and any other stream error is [`Server`](ProviderError::Server). No status
//! has a meaning of its own here, but an error with a 401 or 403 is always
//! [`Auth`](ProviderError::Auth) with the fixed message, whatever its code.
//! `RateLimited` and `Overloaded` carry the response's `retry-after` and
//! `x-should-retry` headers. With `x-should-retry: false` they are not
//! retried.
//! Azure and Open Responses use this mapping too.

use serde_json::Value;
use verona_provider::error::{ErrorDetail, ProviderError};
use verona_provider::http::{HttpError, HttpStatusError};
use verona_types::error::ErrorChain;

/// Classify an unsuccessful HTTP response, preserving the status, provider
/// code, request ID, and retry delay where the operation is retryable.
#[must_use]
pub fn map_status_error(response: &HttpStatusError) -> ProviderError {
    let value: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
    let error = &value["error"];
    let code = error["code"].as_str().or_else(|| error["type"].as_str());
    let message = error["message"].as_str().unwrap_or_else(|| {
        response
            .status
            .canonical_reason()
            .unwrap_or("OpenAI request failed")
    });
    classify(
        ErrorDetail {
            status: Some(response.status.as_u16()),
            code: code.map(str::to_owned),
            request_id: response.request_id.clone(),
            message: message.to_owned(),
        },
        Some(response),
    )
}

/// Classify an error the API reported, in an error response (`response`) or
/// in a stream (`None`). See the [module docs](self) for the mapping.
pub(crate) fn classify(
    mut detail: ErrorDetail,
    response: Option<&HttpStatusError>,
) -> ProviderError {
    let status = response.map(|response| response.status.as_u16());
    let retry_after = response.and_then(|response| response.retry_after);
    let should_retry = response.and_then(|response| response.should_retry);
    let code = detail.code.as_deref().unwrap_or_default();
    if matches!(status, Some(401 | 403))
        || matches!(
            code,
            "insufficient_permissions"
                | "invalid_api_key"
                | "authentication_error"
                | "invalid_authentication"
                | "permission_denied"
                | "permission_error"
        )
    {
        // Authentication error bodies can echo the submitted credential.
        detail.message =
            "OpenAI rejected the credentials or access to the requested resource".into();
        return ProviderError::Auth(detail);
    }
    // Quota and billing failures also use 429. Waiting cannot repair them.
    if matches!(
        code,
        "insufficient_quota"
            | "billing_hard_limit_reached"
            | "billing_not_active"
            | "billing_error"
    ) {
        return ProviderError::InvalidRequest(detail);
    }
    if matches!(code, "context_length_exceeded" | "context_window_exceeded") {
        return ProviderError::ContextTooLong(detail);
    }
    if matches!(
        code,
        "server_overloaded" | "overloaded" | "engine_overloaded"
    ) {
        return ProviderError::Overloaded {
            detail,
            retry_after,
            should_retry,
        };
    }
    if matches!(code, "rate_limit_exceeded" | "rate_limit_error") {
        return ProviderError::RateLimited {
            detail,
            retry_after,
            should_retry,
        };
    }
    // Compatible servers use these for failures of any kind, so a status that
    // names a temporary cause says more than they do.
    let temporary = matches!(status, Some(408 | 409 | 429 | 503 | 529));
    if !temporary
        && matches!(
            code,
            "invalid_request_error" | "invalid_prompt" | "model_not_found" | "invalid_value"
        )
    {
        return ProviderError::InvalidRequest(detail);
    }
    match response {
        Some(response) => ProviderError::from_status(
            response.status,
            detail,
            response.retry_after,
            response.should_retry,
        ),
        None => ProviderError::Server {
            detail,
            should_retry: None,
        },
    }
}

/// Convert an HTTP setup, connection, timeout, body-read or status failure.
#[must_use]
pub fn map_http_error(error: HttpError) -> ProviderError {
    ProviderError::from_http(error, map_status_error, |error| {
        ErrorChain::new(error).to_string()
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;

    /// Maps a rejected request and returns the error with its detail.
    fn rejected(
        status: u16,
        should_retry: Option<bool>,
        body: &Value,
    ) -> (HttpStatusError, ProviderError, ErrorDetail) {
        let response = HttpStatusError {
            status: status.try_into().unwrap(),
            headers: reqwest::header::HeaderMap::new(),
            request_id: Some("req-1".into()),
            retry_after: Some(Duration::from_secs(7)),
            should_retry,
            body: body.to_string(),
        };
        let error = map_status_error(&response);
        let detail = error.detail().unwrap().clone();
        assert_eq!(detail.status, Some(status));
        assert_eq!(detail.request_id.as_deref(), Some("req-1"));
        (response, error, detail)
    }

    #[test]
    fn a_body_without_a_known_code_takes_the_shared_default_for_its_status() {
        for status in 300..=599 {
            for should_retry in [None, Some(true), Some(false)] {
                for body in [
                    json!("bad gateway"),
                    json!({"error": {"code": "future_code", "message": "it failed"}}),
                ] {
                    let (response, error, detail) = rejected(status, should_retry, &body);
                    let expected = ProviderError::from_status(
                        response.status,
                        detail,
                        response.retry_after,
                        should_retry,
                    );
                    assert_eq!(error, expected, "{status} {should_retry:?} {body}");
                }
            }
        }
    }

    #[test]
    fn a_known_code_decides_the_class_and_the_header_only_stops_a_retry() {
        for (status, code, kind) in [
            (400, "invalid_api_key", "auth"),
            (429, "insufficient_quota", "invalid_request"),
            (400, "context_length_exceeded", "context_too_long"),
            (500, "context_window_exceeded", "context_too_long"),
            (500, "engine_overloaded", "overloaded"),
            (400, "rate_limit_exceeded", "rate_limited"),
            (503, "rate_limit_exceeded", "rate_limited"),
            (400, "invalid_prompt", "invalid_request"),
            (404, "model_not_found", "invalid_request"),
            (500, "invalid_prompt", "invalid_request"),
            (502, "invalid_request_error", "invalid_request"),
        ] {
            for should_retry in [None, Some(true), Some(false)] {
                let body = json!({"error": {"code": code, "message": "it failed"}});
                let (_, error, detail) = rejected(status, should_retry, &body);
                assert_eq!(error.kind(), kind, "{status} {code} {should_retry:?}");
                assert_eq!(detail.code.as_deref(), Some(code));
                let temporary = matches!(kind, "rate_limited" | "overloaded");
                assert_eq!(
                    error.is_retryable(),
                    temporary && should_retry != Some(false),
                    "{status} {code} {should_retry:?}"
                );
            }
        }
    }

    #[test]
    fn a_vague_code_does_not_hide_a_status_that_names_a_temporary_cause() {
        for (status, kind) in [
            (408, "network"),
            (409, "server"),
            (429, "rate_limited"),
            (503, "overloaded"),
            (529, "overloaded"),
        ] {
            let body = json!({"error": {"type": "invalid_request_error"}});
            for should_retry in [None, Some(false)] {
                let (_, error, _) = rejected(status, should_retry, &body);
                assert_eq!(error.kind(), kind, "{status} {should_retry:?}");
                assert_eq!(error.is_retryable(), should_retry.is_none(), "{status}");
            }
        }
    }
}
