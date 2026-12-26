//! Translate the Messages envelope, retaining Anthropic's source map (#222).

use serde_json::{Map, Value, json};
use verona_catalog::{bedrock::claude, model::Catalog};
use verona_provider::{
    adapter::{AdapterInfo, Capabilities, LoweredRequest, MediaLimits},
    error::{LowerError, ProviderError},
    request::CanonicalRequest,
};
use verona_provider_anthropic::lower::{self, Route};
use verona_types::{ModelId, ProviderRequestId};

use super::error::malformed;

// InvokeModelWithResponseStream's body limit, in bytes, includes media.
const BODY_LIMIT: usize = 25_000_000;
const VERSION: &str = "bedrock-2023-05-31";

pub(super) fn capabilities(catalog: &Catalog, model: &ModelId) -> Capabilities {
    if claude(model.as_str()).is_none() {
        return Capabilities::default();
    }
    Capabilities {
        prompt_caching: true,
        max_cache_breakpoints: u32::try_from(lower::MAX_CACHE_BREAKPOINTS).ok(),
        reasoning: true,
        images: lower::accepts_images(catalog, model),
        // The runtime's InvokeModel operations do not accept document blocks.
        documents: false,
        media_limits: Some(MediaLimits {
            images: 20,
            pdf_pages: 0,
            inline_bytes: BODY_LIMIT,
        }),
        parallel_tool_calls: true,
    }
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
    let model = claude(request.model.as_str())
        .ok_or_else(|| unsupported("unknown Bedrock Claude model or profile"))?;
    if request
        .extras
        .get("bedrock")
        .is_some_and(|fields| !fields.is_empty())
    {
        return Err(unsupported("supply Messages extras under anthropic"));
    }
    let mut prepared = lower::lower_for(request, catalog, Route::PARTNER_OPERATED)?;
    let mut body: Map<String, Value> =
        serde_json::from_slice(&prepared.body).map_err(|e| encode(&e))?;
    if body.contains_key("anthropic_version") || body.contains_key("anthropic_beta") {
        return Err(unsupported("reserved Bedrock Messages field"));
    }
    // Deployment lives in the operation path. The operation itself selects
    // streaming. System, tools and messages keep their original JSON pointers.
    body.remove("model");
    body.remove("stream");
    for (key, value) in prepared.headers.drain(..) {
        match key.as_str() {
            "anthropic-version" => {
                body.insert("anthropic_version".into(), json!(VERSION));
            }
            "anthropic-beta" => {
                let flags: Vec<_> = value.split(',').map(str::trim).collect();
                if flags.iter().any(|flag| flag.starts_with("inline-tools-")) {
                    return Err(unsupported("Bedrock does not accept the inline-tools beta"));
                }
                body.insert("anthropic_beta".into(), json!(flags));
            }
            _ => return Err(unsupported("unknown Messages header")),
        }
    }
    let mut images = 0;
    for message in body["messages"].as_array().into_iter().flatten() {
        check_media(&message["content"], &mut images)?;
    }
    let bytes = serde_json::to_vec(&body).map_err(|e| encode(&e))?;
    if bytes.len() > BODY_LIMIT {
        return Err(unsupported("Bedrock request exceeds 25,000,000 bytes"));
    }
    prepared.adapter = adapter;
    prepared.model = model.deployment.into();
    prepared.body = bytes.into();
    Ok(prepared)
}

fn check_media(blocks: &Value, images: &mut usize) -> Result<(), LowerError> {
    for block in blocks.as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("document") => return Err(unsupported("documents require Bedrock Converse")),
            Some("image") => {
                *images += 1;
                let source = &block["source"];
                if source["type"] != "base64" {
                    return Err(unsupported("Bedrock images must be inline"));
                }
                // Four base64 characters per three decoded bytes.
                if *images > 20 || source["data"].as_str().is_none_or(|s| s.len() > 5_000_000) {
                    return Err(unsupported("Bedrock image count or size limit exceeded"));
                }
            }
            Some("tool_result") => check_media(&block["content"], images)?,
            _ => {}
        }
    }
    Ok(())
}

/// Each SDK chunk carries one JSON event. Reframe validated JSON as a
/// single data line for the shared decoder, even when the chunk spans lines.
pub(super) fn frame(
    payload: &[u8],
    request_id: Option<&ProviderRequestId>,
) -> Result<Vec<u8>, ProviderError> {
    #[expect(
        clippy::map_err_ignore,
        reason = "serde's error can quote the model's answer"
    )]
    let event: Value = serde_json::from_slice(payload).map_err(|_| malformed(request_id))?;
    if event["type"].as_str().is_none() {
        return Err(malformed(request_id));
    }
    let mut data = b"data: ".to_vec();
    #[expect(clippy::map_err_ignore, reason = "a JSON value always serializes")]
    serde_json::to_writer(&mut data, &event).map_err(|_| malformed(request_id))?;
    data.extend_from_slice(b"\n\n");
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use verona_provider::sse::SseParser;

    proptest::proptest! {
        #[test]
        fn a_chunk_preserves_arbitrary_text_in_one_event(text in "(?s).{0,384}") {
            let payload = json!({"type":"content_block_delta","delta":{"type":"text_delta","text":text}});
            let json = serde_json::to_vec_pretty(&payload).unwrap();
            let data = frame(&json, None).unwrap();
            let mut parser = SseParser::new();
            let events = parser.feed(&data).collect::<Vec<_>>();
            assert_eq!(events.len(), 1);
            assert_eq!(serde_json::from_str::<Value>(&events[0].data).unwrap(), payload);
        }
    }

    #[test]
    fn untyped_events_and_unsupported_media_fail_locally() {
        for payload in [b"{}".as_slice(), b"not-json"] {
            assert_eq!(
                frame(payload, Some(&"request-1".into())),
                Err(ProviderError::malformed_stream(
                    "invalid Bedrock stream event",
                    Some("request-1".into())
                ))
            );
        }
        let image = json!({"type":"image","source":{"type":"base64","data":"AAAA"}});
        let mut count = 19;
        check_media(&json!([image]), &mut count).unwrap();
        let nested = json!([{"type":"tool_result","content":[image]}]);
        assert!(check_media(&nested, &mut count).is_err());
        assert!(check_media(&json!([{"type":"document"}]), &mut 0).is_err());
        assert!(check_media(&json!([{"type":"image","source":{"type":"url"}}]), &mut 0).is_err());
    }
}
