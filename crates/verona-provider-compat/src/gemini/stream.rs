//! Decode native streaming `GenerateContent` responses, one candidate at a time (#158).

use super::{GENERATED_ID, error, valid_function};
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
use verona_types::{BilledTokens, BlockIndex, GOOGLE_NAMESPACE, ModelId, ProviderRequestId};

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
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Part {
    text: Option<String>,
    #[serde(default)]
    thought: bool,
    thought_signature: Option<String>,
    function_call: Option<Call>,
    #[serde(rename = "partMetadata")]
    metadata: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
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

#[derive(Default, Deserialize)]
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

impl Tokens {
    // Counts are cumulative. Some frames include only updated counters,
    // so combine the raw values before deriving Verona's disjoint totals.
    fn update(&mut self, newer: &Self) -> Usage {
        self.cached = newer.cached.or(self.cached);
        self.prompt = newer.prompt.or(self.prompt);
        self.thoughts = newer.thoughts.or(self.thoughts);
        self.candidates = newer.candidates.or(self.candidates);
        Usage {
            input_tokens: self
                .prompt
                .map(|n| BilledTokens::new(n.saturating_sub(self.cached.unwrap_or_default()))),
            cache_read_tokens: self.cached.map(BilledTokens::new),
            // A hard token cap can end generation while thinking, before
            // Google reports any candidate tokens. These are still billed.
            output_tokens: self
                .candidates
                .map(|n| n.saturating_add(self.thoughts.unwrap_or_default()))
                .or(self.thoughts)
                .map(BilledTokens::new),
            reasoning_tokens: self.thoughts.map(BilledTokens::new),
            ..Usage::default()
        }
    }
}

pub(super) struct Decoder {
    request_id: Option<ProviderRequestId>,
    model: ModelId,
    request_hash: blake3::Hash,
    calls: BTreeSet<String>,
    tokens: Tokens,
    next: BlockIndex,
    text: Option<BlockIndex>,
    visible: bool,
    started: bool,
    done: bool,
}

impl Decoder {
    pub(super) fn new(request: &LoweredRequest, request_id: Option<ProviderRequestId>) -> Self {
        Self {
            request_id,
            model: request.model.clone(),
            request_hash: blake3::hash(&request.body),
            calls: BTreeSet::new(),
            tokens: Tokens::default(),
            next: BlockIndex::FIRST,
            text: None,
            visible: false,
            started: false,
            done: false,
        }
    }

    fn broken(&self, reason: &'static str) -> ProviderError {
        ProviderError::malformed_stream(reason, self.request_id.clone())
    }

    fn start(
        &mut self,
        block: ContentBlock,
        events: &mut Vec<ProviderEvent>,
    ) -> Result<BlockIndex, ProviderError> {
        let index = self.next;
        self.next = index
            .checked_next()
            .ok_or_else(|| self.broken("too many Gemini blocks"))?;
        events.push(ProviderEvent::BlockStart { index, block });
        Ok(index)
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
    ) -> Result<(), ProviderError> {
        let block = ReasoningBlock {
            text,
            signature,
            native: Some(NativePayload {
                provider: GOOGLE_NAMESPACE.clone(),
                value: metadata,
            }),
            binding: Some(ProviderBinding::model(
                GOOGLE_NAMESPACE.clone(),
                self.model.clone(),
            )),
            ..ReasoningBlock::default()
        };
        let index = self.start(block.into(), events)?;
        events.push(ProviderEvent::BlockStop { index });
        Ok(())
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
        let id = call
            .id
            .unwrap_or_else(|| format!("{GENERATED_ID}{}:{}", self.request_hash, self.next));
        if !self.calls.insert(id.clone()) {
            return Err(self.broken("duplicate Gemini function call ID"));
        }
        let call = ToolCallBlock::new(id, call.name, call.args);
        let metadata = signature
            .as_ref()
            .map(|_| super::signed_part(super::function_call(&call)));
        let index = self.start(call.into(), events)?;
        events.push(ProviderEvent::BlockStop { index });
        if let Some(metadata) = metadata {
            self.thought(String::new(), signature, metadata, events)?;
        }
        Ok(())
    }

    fn part(&mut self, part: Part, events: &mut Vec<ProviderEvent>) -> Result<(), ProviderError> {
        if let Some(data) = part.metadata {
            events.push(ProviderEvent::Passthrough(RawEvent {
                provider: GOOGLE_NAMESPACE.clone(),
                event_type: Some("partMetadata".into()),
                data,
            }));
        }
        let signature = part.thought_signature;
        if signature.as_ref().is_some_and(String::is_empty) {
            return Err(self.broken("empty Gemini thought signature"));
        }
        match (part.text, part.function_call, part.thought) {
            (None, Some(call), false) => self.call(call, signature, events),
            (Some(text), None, true) => {
                self.close_text(events);
                let metadata = if signature.is_some() {
                    super::signed_part(json!({"thought":true,"text":text}))
                } else {
                    json!({"kind":"thought"})
                };
                self.thought(text, signature, metadata, events)
            }
            (Some(text), None, false) => {
                // Unsigned SSE fragments form one visible block. A signed
                // part must survive in its own original position on replay.
                if signature.is_some() {
                    self.close_text(events);
                }
                let empty = text.is_empty();
                let metadata = signature.as_ref().map(|_| {
                    if empty {
                        json!({"kind":"empty"})
                    } else {
                        super::signed_part(json!({"text":text}))
                    }
                });
                if !empty {
                    self.visible = true;
                    let index = match self.text {
                        Some(index) => index,
                        None => self.start(ContentBlock::text(""), events)?,
                    };
                    self.text = Some(index);
                    events.push(ProviderEvent::BlockDelta {
                        index,
                        delta: Delta::Text { text },
                    });
                }
                if let Some(metadata) = metadata {
                    self.close_text(events);
                    self.thought(String::new(), signature, metadata, events)?;
                }
                Ok(())
            }
            _ => Err(self.broken("unexpected Gemini response part")),
        }
    }

    fn stop(&mut self, reason: &str, events: &mut Vec<ProviderEvent>) -> Result<(), ProviderError> {
        if let Some(error) = error::terminal(reason, self.request_id.as_ref()) {
            return Err(error);
        }
        self.close_text(events);
        let reason = match reason {
            "STOP" if !self.calls.is_empty() => StopReason::ToolUse,
            "STOP" if self.visible => StopReason::EndTurn,
            "STOP" => return Err(self.broken("Gemini candidate has no visible answer")),
            _ if !self.calls.is_empty() => return Err(self.broken("incomplete Gemini tool round")),
            // A native continuation token cannot be resumed merely by
            // replaying history, so stop at the limit without another call.
            "MAX_TOKENS" | "CONTINUATION" => StopReason::MaxOutputTokens,
            "SAFETY"
            | "RECITATION"
            | "BLOCKLIST"
            | "PROHIBITED_CONTENT"
            | "SPII"
            | "LANGUAGE"
            | "IMAGE_SAFETY"
            | "IMAGE_PROHIBITED_CONTENT"
            | "IMAGE_RECITATION"
            | "ESCALATION" => StopReason::ContentFilter,
            other => StopReason::Other(other.to_owned()),
        };
        self.done = true;
        events.push(ProviderEvent::Stop { reason });
        Ok(())
    }
}

impl SseDecoder for Decoder {
    fn decode(&mut self, frame: &SseEvent) -> Result<Vec<ProviderEvent>, ProviderError> {
        #[expect(
            clippy::map_err_ignore,
            reason = "serde's error can quote the model's answer"
        )]
        let chunk: Chunk = serde_json::from_str(&frame.data)
            .map_err(|_| self.broken("malformed Gemini stream frame"))?;
        if let Some(payload) = chunk.error {
            return Err(error::response(&payload, None, self.request_id.clone()));
        }
        if chunk.candidates.len() > 1 {
            return Err(self.broken("multiple Gemini candidates"));
        }
        let mut events = Vec::new();
        if !self.started {
            self.started = true;
            events.push(ProviderEvent::ResponseStart {
                response_id: chunk.response_id,
                model: chunk.model_version.map(ModelId::from),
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
            finish = candidate
                .finish_reason
                .filter(|reason| !matches!(reason.as_str(), "" | "FINISH_REASON_UNSPECIFIED"));
        } else if chunk
            .prompt_feedback
            .as_ref()
            .and_then(|feedback| feedback["blockReason"].as_str())
            .is_some_and(|reason| !matches!(reason, "" | "BLOCK_REASON_UNSPECIFIED"))
        {
            finish = Some("SAFETY".into());
        } else if chunk.usage_metadata.is_none() {
            events.push(ProviderEvent::Passthrough(RawEvent {
                provider: GOOGLE_NAMESPACE.clone(),
                event_type: Some(frame.event.clone()),
                #[expect(
                    clippy::map_err_ignore,
                    reason = "serde's error can quote the model's answer"
                )]
                data: serde_json::from_str(&frame.data)
                    .map_err(|_| self.broken("invalid Gemini event"))?,
            }));
        }
        if let Some(usage) = chunk.usage_metadata {
            events.push(ProviderEvent::Usage(self.tokens.update(&usage)));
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
            Err(ProviderError::Network {
                detail: ErrorDetail {
                    request_id: self.request_id.clone(),
                    ..ErrorDetail::new("Gemini stream ended before finishReason")
                },
                should_retry: None,
            })
        }
    }

    fn sequence_error(&self, _: EventSequenceError) -> ProviderError {
        self.broken("invalid Gemini event sequence")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verona_provider::adapter::{AdapterInfo, SourceMap};

    fn thought(text: &str) -> SseEvent {
        let part = json!({"text": text, "thought": true});
        SseEvent {
            event: "message".into(),
            data: json!({"candidates": [{"content": {"role": "model", "parts": [part]}}]})
                .to_string(),
            id: String::new(),
        }
    }

    fn decoder(request_id: Option<ProviderRequestId>) -> Decoder {
        let frozen = LoweredRequest::new(
            AdapterInfo::new(verona_types::GOOGLE_ADAPTER.clone(), "test"),
            ModelId::new("gemini-4-carbon"),
            b"{}".as_slice(),
            SourceMap::new(),
        );
        Decoder::new(&frozen, request_id)
    }

    #[test]
    fn a_broken_stream_is_malformed_and_a_cut_short_one_is_a_network_error() {
        let id = || Some(ProviderRequestId::new("request"));
        for (data, message) in [
            ("{", "malformed Gemini stream frame"),
            (
                r#"{"candidates":[{"index":1}]}"#,
                "unexpected Gemini candidate index",
            ),
            (
                r#"{"candidates":[{"finishReason":"STOP"}]}"#,
                "Gemini candidate has no visible answer",
            ),
        ] {
            let frame = SseEvent {
                data: data.into(),
                ..thought("")
            };
            assert_eq!(
                decoder(id()).decode(&frame),
                Err(ProviderError::malformed_stream(message, id()))
            );
        }
        assert_eq!(
            decoder(id()).finish(),
            Err(ProviderError::Network {
                detail: ErrorDetail {
                    request_id: id(),
                    ..ErrorDetail::new("Gemini stream ended before finishReason")
                },
                should_retry: None
            })
        );
    }

    #[test]
    fn a_block_past_the_last_block_index_fails_the_stream() {
        let mut decoder = decoder(None);
        decoder.next = BlockIndex::new(u32::MAX - 1);
        let events = decoder.decode(&thought("a")).expect("a valid chunk");
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::BlockStart { index, .. } if *index == BlockIndex::new(u32::MAX - 1)
        )));
        let error = decoder
            .decode(&thought("b"))
            .expect_err("no block index is left");
        assert_eq!(
            error.detail().map(|detail| detail.message.as_str()),
            Some("too many Gemini blocks")
        );
    }
}
