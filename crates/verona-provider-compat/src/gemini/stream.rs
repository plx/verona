//! Decode native streaming `GenerateContent` responses, one candidate at a time (#158).

use super::{GENERATED_ID, PROVIDER, error, valid_function};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use verona_content::block::{
    ContentBlock, NativePayload, ProviderBinding, ReasoningBlock, ToolCallBlock,
};
use verona_provider::{
    adapter::LoweredRequest,
    error::{ErrorDetail, EventSequenceError, ProviderError},
    event::{Delta, ProviderEvent, RawEvent, StopReason, Usage},
    sse::{SseDecoder, SseEvent},
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Chunk {
    response_id: Option<String>,
    model_version: Option<String>,
    #[serde(default)]
    candidates: Vec<Candidate>,
    usage_metadata: Option<Tokens>,
    prompt_feedback: Option<Value>,
    error: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Candidate {
    #[serde(default)]
    index: usize,
    content: Option<Content>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Content {
    role: Option<String>,
    #[serde(default)]
    parts: Vec<Part>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Part {
    text: Option<String>,
    #[serde(default)]
    thought: bool,
    thought_signature: Option<String>,
    function_call: Option<Call>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Call {
    id: Option<String>,
    name: String,
    #[serde(default = "empty_args")]
    args: Value,
    partial_args: Option<Value>,
    #[serde(default)]
    will_continue: bool,
}

fn empty_args() -> Value {
    json!({})
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tokens {
    #[serde(rename = "promptTokenCount")]
    prompt: Option<u64>,
    #[serde(rename = "cachedContentTokenCount")]
    cached: Option<u64>,
    #[serde(rename = "candidatesTokenCount")]
    candidates: Option<u64>,
    #[serde(rename = "thoughtsTokenCount")]
    thoughts: Option<u64>,
}

impl From<Tokens> for Usage {
    fn from(t: Tokens) -> Self {
        let cached = t.cached;
        let reasoning = t.thoughts;
        Self {
            input_tokens: t
                .prompt
                .map(|n| n.saturating_sub(cached.unwrap_or_default())),
            cache_read_tokens: cached,
            output_tokens: t
                .candidates
                .map(|n| n.saturating_add(reasoning.unwrap_or_default())),
            reasoning_tokens: reasoning,
            ..Self::default()
        }
    }
}

pub(super) struct Decoder {
    request_id: Option<String>,
    model: String,
    request_hash: blake3::Hash,
    calls: BTreeSet<String>,
    next: usize,
    text: Option<usize>,
    started: bool,
    done: bool,
}

impl Decoder {
    pub(super) fn new(request: &LoweredRequest, request_id: Option<String>) -> Self {
        Self {
            request_id,
            model: request.model.as_str().to_owned(),
            request_hash: blake3::hash(&request.body),
            calls: BTreeSet::new(),
            next: 0,
            text: None,
            started: false,
            done: false,
        }
    }

    fn broken(&self, reason: &'static str) -> ProviderError {
        ProviderError::Network(ErrorDetail {
            request_id: self.request_id.clone(),
            ..ErrorDetail::new(reason)
        })
    }

    fn start(&mut self, block: ContentBlock, events: &mut Vec<ProviderEvent>) -> usize {
        let index = self.next;
        self.next += 1;
        events.push(ProviderEvent::BlockStart { index, block });
        index
    }

    fn close_text(&mut self, events: &mut Vec<ProviderEvent>) {
        if let Some(index) = self.text.take() {
            events.push(ProviderEvent::BlockStop { index });
        }
    }

    fn thought(
        &mut self,
        text: String,
        signature: Option<String>,
        metadata: Value,
        events: &mut Vec<ProviderEvent>,
    ) {
        let block = ReasoningBlock {
            text,
            signature,
            native: Some(NativePayload {
                provider: PROVIDER.into(),
                value: metadata,
            }),
            binding: Some(ProviderBinding::model(PROVIDER, &self.model)),
            ..ReasoningBlock::default()
        };
        let index = self.start(block.into(), events);
        events.push(ProviderEvent::BlockStop { index });
    }

    fn call(
        &mut self,
        call: Call,
        signature: Option<String>,
        events: &mut Vec<ProviderEvent>,
    ) -> Result<(), ProviderError> {
        if !valid_function(&call.name)
            || !call.args.is_object()
            || call.partial_args.is_some()
            || call.will_continue
            || call
                .id
                .as_ref()
                .is_some_and(|id| id.trim().is_empty() || id.starts_with(GENERATED_ID))
        {
            return Err(self.broken("invalid or incomplete Gemini function call"));
        }
        self.close_text(events);
        let metadata = json!({"kind":"functionCall","id":call.id});
        let id = call
            .id
            .unwrap_or_else(|| format!("{GENERATED_ID}{}:{}", self.request_hash, self.next));
        if !self.calls.insert(id.clone()) {
            return Err(self.broken("duplicate Gemini function call ID"));
        }
        let index = self.start(ToolCallBlock::new(id, call.name, call.args).into(), events);
        events.push(ProviderEvent::BlockStop { index });
        if signature.is_some() {
            self.thought(String::new(), signature, metadata, events);
        }
        Ok(())
    }

    fn part(&mut self, part: Part, events: &mut Vec<ProviderEvent>) -> Result<(), ProviderError> {
        let signature = part.thought_signature;
        if signature.as_ref().is_some_and(String::is_empty) {
            return Err(self.broken("empty Gemini thought signature"));
        }
        match (part.text, part.function_call, part.thought) {
            (None, Some(call), false) => self.call(call, signature, events),
            (Some(text), None, true) => {
                self.close_text(events);
                self.thought(text, signature, json!({"kind":"thought"}), events);
                Ok(())
            }
            (Some(text), None, false) => {
                // Unsigned SSE fragments form one visible block. A signed
                // part must survive in its own original position on replay.
                if signature.is_some() {
                    self.close_text(events);
                }
                let empty = text.is_empty();
                if !empty {
                    let index = self
                        .text
                        .unwrap_or_else(|| self.start(ContentBlock::text(""), events));
                    self.text = Some(index);
                    events.push(ProviderEvent::BlockDelta {
                        index,
                        delta: Delta::Text { text },
                    });
                }
                if signature.is_some() {
                    self.close_text(events);
                    let kind = if empty { "empty" } else { "text" };
                    self.thought(String::new(), signature, json!({"kind":kind}), events);
                }
                Ok(())
            }
            _ => Err(self.broken("unexpected Gemini response part")),
        }
    }

    fn stop(&mut self, reason: &str, events: &mut Vec<ProviderEvent>) -> Result<(), ProviderError> {
        self.close_text(events);
        let reason = match reason {
            "STOP" if !self.calls.is_empty() => StopReason::ToolUse,
            "STOP" if self.next > 0 => StopReason::EndTurn,
            "STOP" => return Err(self.broken("empty Gemini candidate")),
            _ if !self.calls.is_empty() => return Err(self.broken("incomplete Gemini tool round")),
            "MAX_TOKENS" => StopReason::MaxOutputTokens,
            "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" => {
                StopReason::ContentFilter
            }
            other => StopReason::Other(other.to_owned()),
        };
        self.done = true;
        events.push(ProviderEvent::Stop { reason });
        Ok(())
    }
}

impl SseDecoder for Decoder {
    fn decode(&mut self, frame: &SseEvent) -> Result<Vec<ProviderEvent>, ProviderError> {
        let chunk: Chunk = serde_json::from_str(&frame.data)
            .map_err(|_| self.broken("malformed Gemini stream frame"))?;
        if let Some(payload) = chunk.error {
            return Err(error::response(
                &payload,
                None,
                self.request_id.clone(),
                None,
            ));
        }
        if chunk.candidates.len() > 1 {
            return Err(self.broken("multiple Gemini candidates"));
        }
        let mut events = Vec::new();
        if !self.started {
            self.started = true;
            events.push(ProviderEvent::ResponseStart {
                response_id: chunk.response_id,
                model: chunk.model_version,
            });
        }
        let mut finish = None;
        if let Some(candidate) = chunk.candidates.into_iter().next() {
            if candidate.index != 0 {
                return Err(self.broken("unexpected Gemini candidate index"));
            }
            if let Some(content) = candidate.content {
                if content.role.as_deref().is_some_and(|role| role != "model") {
                    return Err(self.broken("unexpected Gemini response role"));
                }
                for part in content.parts {
                    self.part(part, &mut events)?;
                }
            }
            finish = candidate.finish_reason;
        } else if chunk
            .prompt_feedback
            .as_ref()
            .is_some_and(|feedback| feedback["blockReason"].is_string())
        {
            finish = Some("SAFETY".into());
        } else if chunk.usage_metadata.is_none() {
            events.push(ProviderEvent::Passthrough(RawEvent {
                provider: PROVIDER.into(),
                event_type: Some(frame.event.clone()),
                data: serde_json::from_str(&frame.data)
                    .map_err(|_| self.broken("invalid Gemini event"))?,
            }));
        }
        if let Some(usage) = chunk.usage_metadata {
            events.push(ProviderEvent::Usage(usage.into()));
        }
        if let Some(reason) = finish {
            self.stop(&reason, &mut events)?;
        }
        Ok(events)
    }

    fn is_finished(&self) -> bool {
        self.done
    }

    fn finish(&mut self) -> Result<(), ProviderError> {
        if self.done {
            Ok(())
        } else {
            Err(self.broken("Gemini stream ended before finishReason"))
        }
    }

    fn sequence_error(&self, _: EventSequenceError) -> ProviderError {
        self.broken("invalid Gemini event sequence")
    }
}
