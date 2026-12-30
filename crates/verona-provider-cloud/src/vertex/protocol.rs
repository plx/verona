//! Vertex Messages envelope and transport failures (#223).

use http::StatusCode;
use serde_json::{Map, Value};
use verona_catalog::model::Catalog;
use verona_provider::{
    adapter::{AdapterInfo, Capabilities, LoweredRequest},
    error::{ErrorDetail, LowerError, ProviderError},
    http::{HttpError, HttpStatusError},
    request::CanonicalRequest,
};
use verona_provider_anthropic::{
    error::is_prompt_too_long,
    lower::{self, Route},
    wire::API_VERSION,
};
use verona_provider_compat::gemini;

use super::Publisher;

/// The largest [request](https://platform.claude.com/docs/en/api/overview#request-size-limits)
/// that Google-managed Claude takes, in bytes. The documentation says 30 MB,
/// which this reads as the smaller of its two meanings.
const CLAUDE_BODY_LIMIT: usize = 30_000_000;

/// What a Claude model supports on Vertex, given what it supports on the
/// Claude API.
pub(super) fn claude_capabilities(mut capabilities: Capabilities) -> Capabilities {
    if let Some(limits) = &mut capabilities.media_limits {
        limits.inline_bytes = CLAUDE_BODY_LIMIT;
    }
    capabilities
}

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
    catalog: &Catalog,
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
    let mut prepared = lower::lower_for(request, catalog, Route::PARTNER_OPERATED)?;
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
    let bytes = serde_json::to_vec(&body).map_err(|e| encode(&e))?;
    if bytes.len() > CLAUDE_BODY_LIMIT {
        return Err(unsupported(
            "Vertex Claude request exceeds 30,000,000 bytes",
        ));
    }
    prepared.body = bytes.into();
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

const INVALID: &str = "invalid frozen Vertex request";

pub(super) fn invalid() -> ProviderError {
    ProviderError::InvalidRequest(ErrorDetail::new(INVALID))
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
    let lower = message.to_ascii_lowercase();
    is_prompt_too_long(message)
        || (lower.contains("exceed")
            && (lower.contains("input token count") || lower.contains("input token limit")))
}

// A gateway error can quote the entire request. Retain the classification,
// request ID, status and retry hint without retaining the raw response body.
pub(super) fn http(error: HttpError) -> ProviderError {
    ProviderError::from_http(error, rejected, |error| match error {
        HttpError::Config(_) | HttpError::Request(_) => INVALID,
        _ => "Vertex transport failed",
    })
}

/// Classify a rejected request. See the [parent docs](super#errors).
fn rejected(response: &HttpStatusError) -> ProviderError {
    let status = response.status;
    let detail = ErrorDetail {
        status: Some(status.as_u16()),
        request_id: response.request_id.clone(),
        ..ErrorDetail::new("Vertex request failed")
    };
    if status == StatusCode::BAD_REQUEST && exceeds_context(&response.body) {
        return ProviderError::ContextTooLong(detail);
    }
    ProviderError::from_status(status, detail, response.retry_after, response.should_retry)
}
