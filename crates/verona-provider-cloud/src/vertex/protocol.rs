//! Vertex Messages envelope and transport failures (#223).

use serde_json::{Map, Value};
use verona_provider::{
    adapter::{AdapterInfo, LoweredRequest},
    error::{ErrorDetail, LowerError, ProviderError},
    http::HttpError,
    request::CanonicalRequest,
};
use verona_provider_anthropic::{lower, wire::API_VERSION};
use verona_provider_compat::gemini;

use super::Publisher;

fn unsupported(what: &str) -> LowerError {
    LowerError::Unsupported { what: what.into() }
}

fn encode(error: &serde_json::Error) -> LowerError {
    LowerError::Encode {
        message: error.to_string(),
    }
}

pub(super) fn prepare(
    adapter: AdapterInfo,
    request: &CanonicalRequest,
) -> Result<LoweredRequest, LowerError> {
    if request
        .extras
        .get("vertex")
        .is_some_and(|fields| !fields.is_empty())
    {
        return Err(unsupported("extra Vertex fields"));
    }
    match Publisher::for_model(&request.model) {
        Some(Publisher::Gemini) => return gemini::lower_request(adapter, request),
        Some(Publisher::Claude) => {}
        None => return Err(unsupported("expected a Vertex Claude or Gemini model ID")),
    }

    // Vertex puts the publisher model in the path and the API version
    // inside the Messages body. The remaining JSON pointers are unchanged.
    let mut prepared = lower::lower_with_manual_tools(request)?;
    let mut body: Map<String, Value> =
        serde_json::from_slice(&prepared.body).map_err(|e| encode(&e))?;
    if body.contains_key("anthropic_version") || body.contains_key("anthropic_beta") {
        return Err(unsupported("reserved Vertex Messages field"));
    }
    for message in body["messages"].as_array().into_iter().flatten() {
        check_content(&message["content"])?;
    }
    body.remove("model");
    body.insert("anthropic_version".into(), Value::from(API_VERSION));
    prepared
        .headers
        .retain(|(key, _)| key != "anthropic-version");
    if prepared.headers.iter().any(|(key, value)| {
        key != "anthropic-beta"
            || http::HeaderValue::from_str(value).is_err()
            || value
                .split(',')
                .any(|v| v.trim().starts_with("inline-tools-"))
    }) {
        return Err(unsupported("invalid Vertex Messages header"));
    }
    prepared.body = serde_json::to_vec(&body).map_err(|e| encode(&e))?.into();
    prepared.adapter = adapter;
    Ok(prepared)
}

// Inspect only content positions. Tool arguments and schemas are user data,
// even when they happen to have fields named type or source.
fn check_content(content: &Value) -> Result<(), LowerError> {
    for block in content.as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("image" | "document")
                if matches!(block["source"]["type"].as_str(), Some("url" | "file")) =>
            {
                return Err(unsupported(
                    "Vertex Claude requires inline images and documents",
                ));
            }
            Some("tool_result") => check_content(&block["content"])?,
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn invalid() -> ProviderError {
    ProviderError::InvalidRequest(ErrorDetail::new("invalid frozen Vertex request"))
}

// Both publisher envelopes put the diagnostic in error.message. Avoid
// scanning echoed input in other fields or treating every 400 as overflow.
fn exceeds_context(body: &str) -> bool {
    let Ok(envelope) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let Some(message) = envelope["error"]["message"].as_str() else {
        return false;
    };
    let message = message.to_ascii_lowercase();
    message.contains(verona_provider_anthropic::error::PROMPT_TOO_LONG)
        || (message.contains("exceed")
            && (message.contains("input token count") || message.contains("input token limit")))
}

// A gateway error can quote the entire request. Retain the classification,
// request ID, status and retry hint without retaining the raw response body.
pub(super) fn http(error: HttpError) -> ProviderError {
    let status = match error {
        HttpError::Status(status) => status,
        HttpError::Admission(error) => return error.into(),
        HttpError::Config(_) | HttpError::Request(_) => return invalid(),
        other => {
            return ProviderError::Network(ErrorDetail {
                request_id: other.request_id().map(str::to_owned),
                ..ErrorDetail::new("Vertex transport failed")
            });
        }
    };
    let code = status.status.as_u16();
    let detail = ErrorDetail {
        status: Some(code),
        request_id: status.request_id,
        ..ErrorDetail::new("Vertex request failed")
    };
    let retry_after = status.retry_after;
    match code {
        400 if exceeds_context(&status.body) => ProviderError::ContextTooLong(detail),
        401 | 403 => ProviderError::Auth(detail),
        408 | 504 => ProviderError::Network(detail),
        413 => ProviderError::ContextTooLong(detail),
        429 => ProviderError::RateLimited {
            detail,
            retry_after,
        },
        503 | 529 => ProviderError::Overloaded {
            detail,
            retry_after,
        },
        300..=499 => ProviderError::InvalidRequest(detail),
        _ => ProviderError::Server(detail),
    }
}
