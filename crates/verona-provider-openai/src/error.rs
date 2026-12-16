//! Map Responses errors to the common provider taxonomy (#196).

use std::time::Duration;

use serde_json::Value;
use verona_provider::error::{ErrorDetail, ProviderError};
use verona_provider::http::{HttpError, HttpStatusError};
use verona_types::error::ErrorChain;

/// Classify an unsuccessful HTTP response, preserving the status, provider
/// code, request ID, and retry delay where the operation is retryable.
#[must_use]
pub fn map_status_error(response: &HttpStatusError) -> ProviderError {
    let status = response.status.as_u16();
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
            status: Some(status),
            code: code.map(str::to_owned),
            request_id: response.request_id.clone(),
            message: message.to_owned(),
        },
        response.retry_after,
    )
}

pub(crate) fn classify(mut detail: ErrorDetail, retry_after: Option<Duration>) -> ProviderError {
    let code = detail.code.as_deref().unwrap_or_default();
    if matches!(detail.status, Some(401 | 403))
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
    if matches!(detail.status, Some(503 | 529))
        || matches!(
            code,
            "server_overloaded" | "overloaded" | "engine_overloaded"
        )
    {
        return ProviderError::Overloaded {
            detail,
            retry_after,
        };
    }
    if detail.status == Some(429) || matches!(code, "rate_limit_exceeded" | "rate_limit_error") {
        return ProviderError::RateLimited {
            detail,
            retry_after,
        };
    }
    if detail.status == Some(408) {
        return ProviderError::Network(detail);
    }
    if detail.status == Some(409) {
        return ProviderError::Server(detail);
    }
    if matches!(detail.status, Some(400..=499 | 501 | 505))
        || matches!(
            code,
            "invalid_request_error" | "invalid_prompt" | "model_not_found" | "invalid_value"
        )
    {
        return ProviderError::InvalidRequest(detail);
    }
    ProviderError::Server(detail)
}

/// Convert an HTTP setup, connection, timeout, body-read or status failure.
#[must_use]
pub fn map_http_error(error: HttpError) -> ProviderError {
    let request_id = error.request_id().map(str::to_owned);
    match error {
        HttpError::Admission(error) => ProviderError::Admission(error),
        HttpError::Status(status) => map_status_error(&status),
        other => {
            let detail = ErrorDetail {
                request_id,
                message: ErrorChain::new(&other).to_string(),
                ..Default::default()
            };
            match other {
                HttpError::Config(_) | HttpError::Request(_) => {
                    ProviderError::InvalidRequest(detail)
                }
                _ => ProviderError::Network(detail),
            }
        }
    }
}
