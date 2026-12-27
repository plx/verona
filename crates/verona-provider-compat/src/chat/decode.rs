//! Map one streamed Chat Completions choice to Verona's block events (#157).

use super::local::LocalServer;
use serde::Deserialize;
use serde_json::{Value, error::Category, json};
use verona_content::block::{ContentBlock, ToolCallBlock};
use verona_provider::{
    error::{ErrorDetail, EventSequenceError, ProviderError},
    event::{Delta, ProviderEvent as Event, StopReason, Usage},
    sse::{SseDecoder, SseEvent},
};
use verona_types::{BilledTokens, BlockIndex, ModelId, ProviderRequestId};

#[derive(Deserialize)]
struct Chunk {
    id: Option<String>,
    model: Option<String>,
    choices: Vec<Choice>,
    usage: Option<Counts>,
}

#[derive(Deserialize)]
struct Choice {
    index: usize,
    delta: Update,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Update {
    role: Option<String>,
    content: Option<String>,
    refusal: Option<String>,
    tool_calls: Option<Vec<Call>>,
    function_call: Option<Value>,
}

#[derive(Deserialize)]
struct Call {
    /// The call's slot on the wire, a wire index: never a block index.
    #[serde(rename = "index")]
    wire_index: Option<usize>,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: Function,
}

#[derive(Deserialize)]
struct Function {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct Counts {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    prompt_tokens_details: Option<Details>,
    completion_tokens_details: Option<Details>,
}

#[derive(Deserialize)]
struct Details {
    cached_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
}

impl Counts {
    fn usage(self) -> Usage {
        let cached = self.prompt_tokens_details.and_then(|v| v.cached_tokens);
        Usage {
            input_tokens: self
                .prompt_tokens
                .and_then(|n| n.checked_sub(cached.unwrap_or(0)))
                .map(BilledTokens::new),
            output_tokens: self.completion_tokens.map(BilledTokens::new),
            cache_read_tokens: cached.map(BilledTokens::new),
            reasoning_tokens: self
                .completion_tokens_details
                .and_then(|v| v.reasoning_tokens)
                .map(BilledTokens::new),
            ..Usage::default()
        }
    }
}

struct Slot {
    id: String,
    name: String,
    block: BlockIndex,
    // Only dialects accepting a plain stop need to verify completeness.
    implicit_stop: Option<String>,
}

#[derive(Default)]
pub(super) struct Decoder {
    local: Option<LocalServer>,
    request_id: Option<ProviderRequestId>,
    response_id: Option<String>,
    started: bool,
    next: BlockIndex,
    text: Option<BlockIndex>,
    /// The tool calls, by wire index.
    calls: Vec<Slot>,
    unindexed: bool,
    refusal: Option<String>,
    finish: Option<StopReason>,
    done: bool,
}

impl Decoder {
    pub(super) fn new(request_id: Option<ProviderRequestId>, local: Option<LocalServer>) -> Self {
        Self {
            local,
            request_id,
            ..Self::default()
        }
    }

    fn invalid(&self, reason: &'static str) -> ProviderError {
        ProviderError::malformed_stream(reason, self.request_id.clone())
    }

    // A data error's text can quote values from the chunk, which can echo
    // private input. Keep only the error's category and position.
    fn unparsed(&self, error: &serde_json::Error) -> ProviderError {
        let category = match error.classify() {
            Category::Io => "I/O",
            Category::Syntax => "syntax",
            Category::Data => "data",
            Category::Eof => "EOF",
        };
        let message = format!(
            "invalid Chat Completions chunk: {category} error at line {} column {}",
            error.line(),
            error.column()
        );
        ProviderError::malformed_stream(message, self.request_id.clone())
    }

    fn block(
        &mut self,
        events: &mut Vec<Event>,
        block: ContentBlock,
    ) -> Result<BlockIndex, ProviderError> {
        let index = self.next;
        self.next = index
            .checked_next()
            .ok_or_else(|| self.invalid("too many Chat Completions blocks"))?;
        events.push(Event::BlockStart { index, block });
        Ok(index)
    }

    fn call(
        &mut self,
        call: Call,
        single: bool,
        events: &mut Vec<Event>,
    ) -> Result<(), ProviderError> {
        let invalid = || self.invalid("invalid Chat Completions function call");
        // Accept only an isolated Ollama call without a slot. Never join
        // two unindexed calls, even if their function names are identical.
        let wire_index = match call.wire_index {
            Some(wire_index) if !self.unindexed => wire_index,
            None if self.local == Some(LocalServer::Ollama) && single && self.calls.is_empty() => {
                if !call
                    .function
                    .arguments
                    .as_deref()
                    .is_some_and(|s| serde_json::from_str::<Value>(s).is_ok_and(|v| v.is_object()))
                {
                    return Err(invalid());
                }
                0
            }
            _ => return Err(invalid()),
        };
        let continuation = wire_index < self.calls.len();
        if call.kind.is_some_and(|kind| {
            kind != "function"
                && !(kind.is_empty() && continuation && self.local == Some(LocalServer::Vllm))
        }) {
            return Err(invalid());
        }
        let id = call.id.filter(|id| self.local.is_none() || !id.is_empty());
        let Function { name, arguments } = call.function;
        let index = if let Some(slot) = self.calls.get(wire_index) {
            if id.is_some_and(|id| id != slot.id) || name.is_some_and(|n| n != slot.name) {
                return Err(invalid());
            }
            slot.block
        } else {
            // Allocate only in the order of first appearance. A sparse index
            // cannot cause a proportional allocation or silently reorder tools.
            let id = id
                .or_else(|| self.fallback_id(wire_index))
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(invalid)?;
            let name = name.filter(|n| !n.trim().is_empty()).ok_or_else(invalid)?;
            if wire_index != self.calls.len() || self.calls.iter().any(|s| s.id == id) {
                return Err(invalid());
            }
            let block = self.block(
                events,
                ToolCallBlock::new(id.as_str(), name.as_str(), json!({})).into(),
            )?;
            let implicit_stop =
                matches!(self.local, Some(LocalServer::LmStudio | LocalServer::Vllm))
                    .then(String::new);
            self.unindexed = call.wire_index.is_none();
            self.calls.push(Slot {
                id,
                name,
                block,
                implicit_stop,
            });
            block
        };
        // ResponseAccumulator joins these fragments, preserving malformed JSON
        // as text for the scheduler's ordinary invalid-arguments response.
        if let Some(json) = arguments {
            let pending = &mut self.calls[wire_index].implicit_stop;
            if let Some(args) = pending {
                if args.len().saturating_add(json.len()) <= 256 * 1024 {
                    args.push_str(&json);
                } else {
                    *pending = None;
                }
            }
            events.push(Event::BlockDelta {
                index,
                delta: Delta::ToolArguments { json },
            });
        }
        Ok(())
    }

    // Older local servers may omit a call ID. Bind it to this response
    // and the explicit slot. Never silently remap a subsequent conflicting ID.
    fn fallback_id(&self, wire_index: usize) -> Option<String> {
        self.local?;
        let source = self.response_id.as_ref()?;
        if source.is_empty()
            || source.len() > 128
            || !source
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return None;
        }
        Some(format!("local-{source}-{wire_index}"))
    }

    fn complete_local_calls(&self) -> bool {
        !self.calls.is_empty()
            && self.calls.iter().all(|slot| {
                slot.implicit_stop.as_ref().is_some_and(|args| {
                    serde_json::from_str::<Value>(args).is_ok_and(|value| value.is_object())
                })
            })
    }

    fn choice(&mut self, choice: Choice, events: &mut Vec<Event>) -> Result<(), ProviderError> {
        let delta = choice.delta;
        if choice.index != 0
            || self.finish.is_some()
            || delta.role.is_some_and(|r| r != "assistant")
            || delta.function_call.is_some()
        {
            return Err(self.invalid("unexpected Chat Completions choice or legacy function call"));
        }
        if let Some(refusal) = delta.refusal.as_deref().filter(|s| !s.is_empty()) {
            self.refusal
                .get_or_insert_with(String::new)
                .push_str(refusal);
        }
        // The durable response and a resumed conversation are built from
        // blocks. Stop metadata alone never enters the assistant message.
        for text in [delta.content, delta.refusal]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
        {
            let index = if let Some(index) = self.text {
                index
            } else {
                let index = self.block(events, ContentBlock::text(""))?;
                self.text = Some(index);
                index
            };
            events.push(Event::BlockDelta {
                index,
                delta: Delta::Text { text },
            });
        }
        let calls = delta.tool_calls.unwrap_or_default();
        let single = calls.len() == 1;
        for call in calls {
            self.call(call, single, events)?;
        }
        if let Some(end) = choice.finish_reason {
            let reason = match end.as_str() {
                "stop" if self.calls.is_empty() => {
                    self.refusal
                        .take()
                        .map_or(StopReason::EndTurn, |message| StopReason::Refusal {
                            category: None,
                            explanation: Some(message),
                        })
                }
                "tool_calls" if !self.calls.is_empty() && self.refusal.is_none() => {
                    StopReason::ToolUse
                }
                "stop" if self.refusal.is_none() && self.complete_local_calls() => {
                    StopReason::ToolUse
                }
                "length" if self.calls.is_empty() => StopReason::MaxOutputTokens,
                "content_filter" if self.calls.is_empty() => StopReason::ContentFilter,
                _ => {
                    return Err(
                        self.invalid("inconsistent or unsupported Chat Completions finish reason")
                    );
                }
            };
            self.finish = Some(reason);
            events.extend((0..self.next.get()).map(|index| Event::BlockStop {
                index: BlockIndex::new(index),
            }));
        }
        Ok(())
    }
}

impl SseDecoder for Decoder {
    fn decode(&mut self, frame: &SseEvent) -> Result<Vec<Event>, ProviderError> {
        if frame.data.trim() == "[DONE]" {
            // The final (empty choices) usage frame follows finish_reason.
            let reason = self
                .finish
                .take()
                .ok_or_else(|| self.invalid("missing Chat Completions finish reason"))?;
            self.done = true;
            return Ok(vec![Event::Stop { reason }]);
        }
        // An error frame need not have the shape of a chunk, so look for an
        // error before reading one. `"error": null` is not an error.
        let value = serde_json::from_str::<Value>(&frame.data);
        let error = value
            .as_ref()
            .ok()
            .and_then(|value| value.get("error"))
            .filter(|error| !error.is_null());
        if error.is_some() || frame.event == "error" {
            // Without an `error` member, an `error` event's whole payload is
            // the error. One that is not JSON has nothing to classify.
            let payload = error.or(value.as_ref().ok()).unwrap_or(&Value::Null);
            return Err(super::classify(payload, None, self.request_id.clone()));
        }
        let value = value.map_err(|error| self.unparsed(&error))?;
        let chunk: Chunk = serde_json::from_value(value).map_err(|error| {
            // A `Value` has no positions. Read the text again to locate the
            // failure.
            let located = serde_json::from_str::<Chunk>(&frame.data).err();
            self.unparsed(located.as_ref().unwrap_or(&error))
        })?;
        let mut events = vec![];
        if !self.started {
            self.started = true;
            self.response_id.clone_from(&chunk.id);
            events.push(Event::ResponseStart {
                response_id: chunk.id,
                model: chunk.model.map(ModelId::from),
            });
        } else if let Some(id) = chunk.id {
            let current = self.response_id.get_or_insert_with(|| id.clone());
            if *current != id {
                return Err(self.invalid("Chat Completions response ID changed"));
            }
        }
        let mut choices = chunk.choices.into_iter();
        match (choices.next(), choices.next()) {
            (Some(choice), None) => self.choice(choice, &mut events)?,
            (None, None) if chunk.usage.is_some() => {}
            _ => return Err(self.invalid("expected one Chat Completions choice")),
        }
        if let Some(counts) = chunk.usage {
            events.push(Event::Usage(counts.usage()));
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
                    ..ErrorDetail::new("Chat Completions stream ended before [DONE]")
                },
                should_retry: None,
            })
        }
    }

    fn sequence_error(&self, _: EventSequenceError) -> ProviderError {
        self.invalid("invalid Chat Completions event sequence")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(delta: &Value) -> SseEvent {
        SseEvent {
            event: "message".into(),
            data: json!({"choices": [{"index": 0, "delta": delta, "finish_reason": null}]})
                .to_string(),
            id: String::new(),
        }
    }

    #[test]
    fn a_broken_stream_is_malformed_and_a_cut_short_one_is_a_network_error() {
        let decoder = || Decoder::new(Some("req-1".into()), None);
        let malformed =
            |message: &str| ProviderError::malformed_stream(message, Some("req-1".into()));
        // The stream says it is done before the choice finished.
        let done = SseEvent {
            data: "[DONE]".into(),
            ..frame(&json!({}))
        };
        assert_eq!(
            decoder().decode(&done),
            Err(malformed("missing Chat Completions finish reason"))
        );
        // A chunk of the wrong shape.
        let wrong = SseEvent {
            data: "[]".into(),
            ..frame(&json!({}))
        };
        let error = decoder().decode(&wrong).expect_err("not a chunk");
        let message = error.detail().expect("a detail").message.clone();
        assert!(message.contains("data error at line 1"), "{message}");
        assert_eq!(error, malformed(&message));

        assert_eq!(
            decoder().finish(),
            Err(ProviderError::Network {
                detail: ErrorDetail {
                    request_id: Some("req-1".into()),
                    ..ErrorDetail::new("Chat Completions stream ended before [DONE]")
                },
                should_retry: None
            })
        );
    }

    #[test]
    fn a_block_past_the_last_block_index_fails_the_stream() {
        let mut decoder = Decoder::new(None, None);
        decoder.next = BlockIndex::new(u32::MAX - 1);
        let events = decoder
            .decode(&frame(&json!({"role": "assistant", "content": "Hi"})))
            .expect("a valid chunk");
        assert!(events.contains(&Event::BlockStart {
            index: BlockIndex::new(u32::MAX - 1),
            block: ContentBlock::text(""),
        }));
        let call = json!({"tool_calls": [{
            "index": 0,
            "id": "t0",
            "type": "function",
            "function": {"name": "probe", "arguments": "{}"},
        }]});
        let error = decoder
            .decode(&frame(&call))
            .expect_err("no block index is left");
        assert_eq!(
            error.detail().map(|detail| detail.message.as_str()),
            Some("too many Chat Completions blocks")
        );
    }
}
