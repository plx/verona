//! Shared classification for Google RPC errors in HTTP and SSE (#158).

use std::time::Duration;

use serde_json::Value;
use verona_provider::{
    error::{ErrorDetail, ProviderError},
    http::HttpError,
};

pub(super) fn invalid(reason: &'static str) -> ProviderError {
    ProviderError::InvalidRequest(ErrorDetail::new(reason))
}

pub(super) fn auth() -> ProviderError {
    ProviderError::Auth(ErrorDetail::new("Gemini requires an API key"))
}

// Some failed requests return HTTP 200 and a terminal candidate. Keep
// the documented reason, never the free-form finishMessage or input.
pub(super) fn terminal(reason: &str, request_id: Option<&str>) -> Option<ProviderError> {
    let detail = |message| ErrorDetail {
        request_id: request_id.map(str::to_owned),
        code: Some(reason.to_owned()),
        ..ErrorDetail::new(message)
    };
    Some(match reason {
        "MISSING_THOUGHT_SIGNATURE" => ProviderError::InvalidRequest(detail(
            "Gemini requires the original thought signature for this tool round",
        )),
        "PUP_LIMITED_DISABLED" => ProviderError::Auth(detail("Gemini account restricted")),
        "MALFORMED_RESPONSE" | "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" => {
            ProviderError::Server(detail("Gemini returned an invalid candidate"))
        }
        _ => return None,
    })
}

pub(super) fn http(error: HttpError) -> ProviderError {
    match error {
        HttpError::Status(status) => {
            let body = serde_json::from_str::<Value>(&status.body).unwrap_or_default();
            response(
                &body["error"],
                Some(status.status.as_u16()),
                status.request_id,
                status.retry_after,
            )
        }
        HttpError::Admission(error) => error.into(),
        HttpError::Request(_) | HttpError::Config(_) => invalid("cannot build Gemini HTTP request"),
        other => ProviderError::Network(ErrorDetail {
            request_id: other.request_id().map(str::to_owned),
            ..ErrorDetail::new("Gemini transport failed")
        }),
    }
}

pub(super) fn response(
    payload: &Value,
    http_status: Option<u16>,
    request_id: Option<String>,
    retry_after: Option<Duration>,
) -> ProviderError {
    let status = http_status.or_else(|| payload["code"].as_u64()?.try_into().ok());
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
        status,
        request_id,
        code: code.map(str::to_owned),
        message: "Gemini request failed".to_owned(),
    };
    match (status, code) {
        (Some(401 | 403), _) | (_, Some("UNAUTHENTICATED" | "PERMISSION_DENIED")) => {
            ProviderError::Auth(detail)
        }
        _ if bad_key => ProviderError::Auth(detail),
        (Some(429), _) | (_, Some("RESOURCE_EXHAUSTED")) => ProviderError::RateLimited {
            detail,
            retry_after,
        },
        (Some(503), _) | (_, Some("UNAVAILABLE")) => ProviderError::Overloaded {
            detail,
            retry_after,
        },
        (Some(413), _) => ProviderError::ContextTooLong(detail),
        _ if message.contains("input token count") && message.contains("exceed") => {
            ProviderError::ContextTooLong(detail)
        }
        (Some(408 | 504), _) | (_, Some("DEADLINE_EXCEEDED")) => ProviderError::Network(detail),
        (Some(300..=499), _)
        | (_, Some("INVALID_ARGUMENT" | "NOT_FOUND" | "FAILED_PRECONDITION")) => {
            ProviderError::InvalidRequest(detail)
        }
        _ => ProviderError::Server(detail),
    }
}
