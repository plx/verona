//! Shared classification for Google RPC errors in HTTP and SSE (#158).

use reqwest::StatusCode;
use serde_json::Value;
use verona_provider::{
    error::{ErrorDetail, ProviderError},
    http::{CredentialHeaderError, HttpError, HttpStatusError},
};
use verona_types::{ProviderRequestId, error::ErrorChain};

pub(super) fn invalid(reason: &'static str) -> ProviderError {
    ProviderError::InvalidRequest(ErrorDetail::new(reason))
}

pub(super) fn auth() -> ProviderError {
    ProviderError::Auth(ErrorDetail::new("Gemini requires an API key"))
}

/// The key is blank or cannot be a header. Neither text holds the key.
pub(super) fn unusable_key(error: &CredentialHeaderError) -> ProviderError {
    ProviderError::Auth(ErrorDetail::new(format!(
        "the Gemini API key is not a valid header value: {}",
        ErrorChain::new(error)
    )))
}

// Some failed requests return HTTP 200 and a terminal candidate. Keep
// the documented reason, never the free-form finishMessage or input.
pub(super) fn terminal(
    reason: &str,
    request_id: Option<&ProviderRequestId>,
) -> Option<ProviderError> {
    let detail = |message| ErrorDetail {
        request_id: request_id.cloned(),
        code: Some(reason.to_owned()),
        ..ErrorDetail::new(message)
    };
    Some(match reason {
        "MISSING_THOUGHT_SIGNATURE" => ProviderError::InvalidRequest(detail(
            "Gemini requires the original thought signature for this tool round",
        )),
        "PUP_LIMITED_DISABLED" => ProviderError::Auth(detail("Gemini account restricted")),
        "MALFORMED_RESPONSE" | "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" => {
            ProviderError::Server {
                detail: detail("Gemini returned an invalid candidate"),
                should_retry: None,
            }
        }
        _ => return None,
    })
}

pub(super) fn http(error: HttpError) -> ProviderError {
    ProviderError::from_http(
        error,
        |rejected| {
            let body = serde_json::from_str::<Value>(&rejected.body).unwrap_or_default();
            response(&body["error"], Some(rejected), rejected.request_id.clone())
        },
        |error| match error {
            HttpError::Request(_) | HttpError::Config(_) => "cannot build Gemini HTTP request",
            _ => "Gemini transport failed",
        },
    )
}

/// Classify a Google RPC error from a rejected request or, without
/// `rejected`, from a stream frame. See the [parent docs](super#errors).
pub(super) fn response(
    payload: &Value,
    rejected: Option<&HttpStatusError>,
    request_id: Option<ProviderRequestId>,
) -> ProviderError {
    // The code in a stream frame is the HTTP status the error stands for. A
    // number that is no HTTP status says nothing.
    let status = match rejected {
        Some(rejected) => Some(rejected.status),
        None => payload["code"]
            .as_u64()
            .and_then(|code| StatusCode::from_u16(code.try_into().ok()?).ok()),
    };
    let retry_after = rejected.and_then(|rejected| rejected.retry_after);
    let should_retry = rejected.and_then(|rejected| rejected.should_retry);
    let code = payload["status"].as_str().unwrap_or_default();
    // Providers and intermediaries can echo credentials or private request
    // fragments in the message. Only retain known status tags.
    let code = match code {
        "INVALID_ARGUMENT"
        | "PERMISSION_DENIED"
        | "UNAUTHENTICATED"
        | "RESOURCE_EXHAUSTED"
        | "NOT_FOUND"
        | "DEADLINE_EXCEEDED"
        | "UNAVAILABLE"
        | "INTERNAL"
        | "FAILED_PRECONDITION" => Some(code),
        _ => None,
    };
    let message = payload["message"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let bad_key = payload["details"]
        .as_array()
        .is_some_and(|items| items.iter().any(|item| item["reason"] == "API_KEY_INVALID"))
        || message.contains("api key not valid");
    let detail = ErrorDetail {
        status: status.map(|status| status.as_u16()),
        request_id,
        code: code.map(str::to_owned),
        message: "Gemini request failed".to_owned(),
    };
    match (detail.status, code) {
        (Some(401 | 403), _) | (_, Some("UNAUTHENTICATED" | "PERMISSION_DENIED")) => {
            ProviderError::Auth(detail)
        }
        _ if bad_key => ProviderError::Auth(detail),
        (_, Some("RESOURCE_EXHAUSTED")) => ProviderError::RateLimited {
            detail,
            retry_after,
            should_retry,
        },
        (_, Some("UNAVAILABLE")) => ProviderError::Overloaded {
            detail,
            retry_after,
            should_retry,
        },
        // A quota or a capacity limit can count input tokens too, so neither
        // status means a long prompt.
        (http, _)
            if !matches!(http, Some(429 | 503))
                && message.contains("input token count")
                && message.contains("exceed") =>
        {
            ProviderError::ContextTooLong(detail)
        }
        (_, Some("DEADLINE_EXCEEDED")) => ProviderError::Network {
            detail,
            should_retry,
        },
        (_, Some("INVALID_ARGUMENT" | "NOT_FOUND" | "FAILED_PRECONDITION")) => {
            ProviderError::InvalidRequest(detail)
        }
        _ => match status {
            Some(status) => ProviderError::from_status(status, detail, retry_after, should_retry),
            None => ProviderError::Server {
                detail,
                should_retry: None,
            },
        },
    }
}
