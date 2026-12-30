//! Project validated responses onto a small reviewable wire contract (#298).
//! Keep native event boundaries, model IDs, fixed labels, scores and usage.
//! No arbitrary response headers, free text, IDs or provider metadata.

use std::collections::HashMap;

use serde_json::{Value, json};
use verona_provider::sse::SseParser;
use verona_testkit::cassette::Body;

use super::{Anthropic, Check, Failure, INPUT, Jev, OUTPUT, Provider, Subq};

#[expect(
    clippy::map_err_ignore,
    reason = "a scheduled run has a provider's key and answer, and its log is public, so a failure gives only its kind"
)]
pub(super) fn sanitize(provider: Provider, bytes: &[u8]) -> Check<Vec<Body>> {
    if matches!(provider, Subq | Jev) {
        return decisions(provider, bytes);
    }
    std::str::from_utf8(bytes).map_err(|_| Failure::Contract)?;
    let mut parser = SseParser::new();
    let mut ids = HashMap::new();
    let mut chunks = Vec::new();
    for event in parser.feed(bytes) {
        let mut data: Value = serde_json::from_str(&event.data).map_err(|_| Failure::Contract)?;
        // Responses can explicitly report no counts until completion.
        // Keep the terminal snapshot subject to ordinary usage validation.
        if provider == Provider::OpenAi
            && matches!(
                data["type"].as_str(),
                Some("response.created" | "response.in_progress")
            )
            && let Some(response) = data.get_mut("response").and_then(Value::as_object_mut)
            && response.get("usage").is_some_and(Value::is_null)
        {
            response.remove("usage");
        }
        project(provider, &mut data, &mut ids)?;
        let prefix = if provider == Anthropic {
            let name = data["type"].as_str().ok_or(Failure::Contract)?;
            if name != event.event {
                return Err(Failure::Contract);
            }
            format!("event: {name}\n")
        } else {
            String::new()
        };
        chunks.push(Body::Text(format!("{prefix}data: {data}\n\n")));
    }
    if parser.finish() || chunks.is_empty() {
        return Err(Failure::Contract);
    }
    Ok(chunks)
}

fn decisions(provider: Provider, bytes: &[u8]) -> Check<Vec<Body>> {
    #[expect(
        clippy::map_err_ignore,
        reason = "a scheduled run has a provider's key and answer, and its log is public, so a failure gives only its kind"
    )]
    let data: Value = serde_json::from_slice(bytes).map_err(|_| Failure::Contract)?;
    if !data["error"].is_null() || !data["errors"].is_null() {
        return Err(Failure::Contract);
    }
    let usage = &data["usage"];
    let input = usage["input_tokens"].as_u64().ok_or(Failure::Contract)?;
    let output = usage["output_tokens"].as_u64().ok_or(Failure::Contract)?;
    if !(1..=INPUT).contains(&input) || output > u64::from(OUTPUT) {
        return Err(Failure::Budget);
    }
    // The native decoders reject unknown answer fields and require exactly
    // the two IDs, the two synthetic labels and finite, bounded numbers.
    let mut clean = json!({"model":data["model"], "answers":data["answers"],
        "usage":{"input_tokens": input, "output_tokens": output}});
    if provider == Jev {
        clean["usage"]["cost"] = usage["cost"].clone();
    }
    Ok(vec![Body::Text(clean.to_string())])
}

fn project(provider: Provider, data: &mut Value, ids: &mut HashMap<String, usize>) -> Check {
    let object = data.as_object_mut().ok_or(Failure::Contract)?;
    if ["error", "errors", "refusal"]
        .iter()
        .any(|k| object.get(*k).is_some_and(|v| !v.is_null()))
    {
        return Err(Failure::Contract);
    }
    let mut kept = serde_json::Map::new();
    for (key, mut value) in std::mem::take(object) {
        match key.as_str() {
            "model" | "modelVersion" if value == provider.model() => (),
            "id" | "item_id" | "responseId" => {
                let id = value
                    .as_str()
                    .filter(|x| !x.is_empty())
                    .ok_or(Failure::Contract)?;
                let next = ids.len();
                let index = ids.entry(id.to_owned()).or_insert(next);
                value = json!(format!("fixture_{index}"));
            }
            "text" | "delta" if value.is_string() => {
                let text = value.as_str().ok_or(Failure::Contract)?;
                value = json!("x".repeat(text.chars().count()));
            }
            "type" | "role" | "status" | "object" | "stop_reason" | "finishReason" => {
                if !value.is_null() && !value.as_str().is_some_and(allowed) {
                    return Err(Failure::Contract);
                }
            }
            "sequence_number"
            | "index"
            | "output_index"
            | "content_index"
            | "input_tokens"
            | "output_tokens"
            | "total_tokens"
            | "promptTokenCount"
            | "candidatesTokenCount"
            | "thoughtsTokenCount"
            | "totalTokenCount"
                if value.is_u64() => {}
            "thought" if value.is_boolean() => (),
            "delta" | "message" | "content_block" | "usage" | "response" | "item" | "part"
            | "usageMetadata" => project(provider, &mut value, ids)?,
            "content" if value.is_object() => project(provider, &mut value, ids)?,
            "content" | "output" | "parts" | "candidates" => {
                for part in value.as_array_mut().ok_or(Failure::Contract)? {
                    project(provider, part, ids)?;
                }
            }
            "model" | "modelVersion" => return Err(Failure::Contract),
            _ => continue,
        }
        kept.insert(key, value);
    }
    *object = kept;
    Ok(())
}

fn allowed(s: &str) -> bool {
    matches!(
        s,
        "assistant"
            | "model"
            | "STOP"
            | "end_turn"
            | "in_progress"
            | "completed"
            | "response"
            | "message"
            | "text"
            | "text_delta"
            | "output_text"
            | "message_start"
            | "message_delta"
            | "message_stop"
            | "ping"
            | "content_block_start"
            | "content_block_delta"
            | "content_block_stop"
            | "response.created"
            | "response.in_progress"
            | "response.output_item.added"
            | "response.output_item.done"
            | "response.content_part.added"
            | "response.content_part.done"
            | "response.output_text.delta"
            | "response.output_text.done"
            | "response.completed"
    )
}
