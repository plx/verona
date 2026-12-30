//! Decode one OpenAI Responses SSE stream into canonical events (#156).
//!
//! Output items and message content parts have separate wire indices. Verona
//! assigns a block index when each block first appears. Final item and part
//! snapshots fill in missing suffixes without repeating streamed deltas.
//! The completed reasoning item supplies the encrypted replay payload.
//! Each text block keeps the `phase` of its message for the next request.
//!
//! [OpenAI streaming guide](https://developers.openai.com/api/docs/guides/streaming-responses)
//! · [SDK wire types](https://docs.rs/async-openai/0.43.0/async_openai/types/responses/index.html)
//!
//! Feed a body from the HTTP transport to [`StreamDecoder::into_stream`]. The
//! stream ends after the first error. An error following canonical events
//! carries those events' accumulated response, including any usable output
//! the failure frame supplied.
//!
//! ```
//! use futures::{executor::block_on, stream, StreamExt};
//! use tokio_util::sync::CancellationToken;
//! use verona_provider::event::{ProviderEvent, StopReason};
//! use verona_provider_openai::stream::StreamDecoder;
//!
//! let bytes = concat!(
//!     "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
//!     "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"output\":[]}}\n\n"
//! );
//! let body = stream::iter([Ok(bytes.as_bytes())]);
//! let events = block_on(StreamDecoder::new().into_stream(body, CancellationToken::new()).collect::<Vec<_>>());
//! assert_eq!(events.last(), Some(&Ok(ProviderEvent::Stop { reason: StopReason::EndTurn })));
//! ```

use crate::wire::phase_payload;
use async_openai::types::responses::{
    FunctionToolCall, InputTokenDetails, OutputTokenDetails, ToolCallCaller,
};
use futures::Stream;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use tokio_util::sync::CancellationToken;
use verona_content::block::{
    Citation, CitationTarget, ContentBlock, NativePayload, OpaqueBlock, ProviderBinding,
    ReasoningBlock, TextBlock, ToolCallBlock, ToolCaller,
};
use verona_provider::{
    adapter::ProviderStream,
    error::{ErrorDetail, EventSequenceError, ProviderError},
    event::{Delta, ProviderEvent, RawEvent, StopReason, Usage},
    sse::{SseDecoder, SseEvent, decoded_stream},
};
use verona_types::{
    AdapterId, BilledTokens, BindingNamespace, BlockIndex, BuiltinTool, ModelId, OPENAI_ADAPTER,
    ProviderRequestId, ServerToolCallId, SummaryPartIndex,
};

#[derive(Debug, Default, Clone, Copy, Eq, PartialEq)]
enum Phase {
    #[default]
    Waiting,
    Open,
    Ended,
    Failed,
}

/// Decode the SSE frames of a single Responses request in arrival order.
#[derive(Debug, Default)]
pub struct StreamDecoder {
    adapter: Option<AdapterId>,
    request_id: Option<ProviderRequestId>,
    response_id: Option<String>,
    terminal_failure: Option<ProviderError>,
    phase: Phase,
    items: BTreeMap<u32, Item>,
    blocks: BTreeMap<WireIndex, Block>,
    tool_call: bool,
    refusal: bool,
}

/// A block's wire index: its output item's `output_index` and, for a content
/// part of a message, the part's `content_index`. It is never a block index.
type WireIndex = (u32, Option<u32>);

#[derive(Debug)]
struct Item {
    id: Option<String>,
    kind: String,
    function: Option<ToolCallBlock>,
    /// The latest `phase` of a message, for the text blocks of its parts.
    message_phase: Option<NativePayload>,
    done: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Text,
    Refusal,
    Arguments,
    Reasoning,
    Opaque,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Field {
    Text,
    Arguments,
    Reasoning(u32),
    Summary(SummaryPartIndex),
    Encrypted,
}

#[derive(Debug)]
struct Block {
    provider: BindingNamespace,
    index: BlockIndex,
    kind: BlockKind,
    fields: BTreeMap<Field, String>,
    annotations: Vec<Value>,
    native_reasoning: Option<Value>,
    stopped: bool,
}

type WireResult<T> = Result<T, String>;

/// `n` in a narrower type, or `problem`.
#[expect(
    clippy::map_err_ignore,
    reason = "the conversion error says only that the number does not fit, which `problem` says with what it counts"
)]
fn narrow<N: TryInto<T>, T>(n: N, problem: &str) -> WireResult<T> {
    n.try_into().map_err(|_| problem.to_owned())
}

fn string<'a>(value: &'a Value, key: &str) -> WireResult<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string field {key}"))
}

fn number(value: &Value, key: &str) -> WireResult<u32> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| format!("invalid index {key}"))
}

impl StreamDecoder {
    /// Construct a decoder before the first Responses frame.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Bind opaque items, reasoning, citations and raw events to this
    /// endpoint's provider instead of the built-in OpenAI namespace (#221).
    #[must_use]
    pub fn with_provider(mut self, adapter: &AdapterId) -> Self {
        self.adapter = Some(adapter.clone());
        self
    }

    fn adapter(&self) -> &AdapterId {
        self.adapter.as_ref().unwrap_or(&OPENAI_ADAPTER)
    }

    fn provider(&self) -> BindingNamespace {
        BindingNamespace::for_adapter(self.adapter())
    }

    /// Attach the HTTP request identifier to transport and protocol errors.
    #[must_use]
    pub fn with_request_id(mut self, request_id: Option<ProviderRequestId>) -> Self {
        self.request_id = request_id;
        self
    }

    /// Whether the response reached a terminal frame. Call [`Self::finish`]
    /// for its outcome after processing the frame’s last events.
    #[must_use]
    #[expect(
        clippy::same_name_method,
        reason = "the SseDecoder impl forwards here, so callers that drive the decoder frame by frame need not import the trait"
    )]
    pub fn is_finished(&self) -> bool {
        self.phase == Phase::Ended || self.terminal_failure.is_some()
    }

    /// Map a single dispatched SSE frame. Unknown events retain their native data.
    ///
    /// # Errors
    ///
    /// Returns a provider failure or a protocol error if a known frame cannot
    /// be applied. A failed decoder cannot be reused for a later response.
    #[expect(
        clippy::same_name_method,
        reason = "the SseDecoder impl forwards here, so callers that drive the decoder frame by frame need not import the trait"
    )]
    pub fn decode(&mut self, frame: &SseEvent) -> Result<Vec<ProviderEvent>, ProviderError> {
        let result = self.frame(frame);
        if result.is_err() {
            self.phase = Phase::Failed;
        }
        result
    }

    /// Validate the end of the HTTP body.
    ///
    /// # Errors
    ///
    /// Returns a network error if a terminal Responses frame never arrived.
    #[expect(
        clippy::same_name_method,
        reason = "the SseDecoder impl forwards here, so callers that drive the decoder frame by frame need not import the trait"
    )]
    pub fn finish(&mut self) -> Result<(), ProviderError> {
        if let Some(cause) = self.terminal_failure.as_ref() {
            return Err(cause.clone());
        }
        if self.is_finished() {
            return Ok(());
        }
        self.phase = Phase::Failed;
        Err(ProviderError::Network {
            detail: self.detail("Responses stream ended before its terminal event", None),
            should_retry: None,
        })
    }

    // jscpd:ignore-start each decoder's entry point wraps the shared decoded_stream, #831
    /// Decode a cancellable byte stream, preserving all previously yielded
    /// data in a [`ProviderError::StreamInterrupted`] after a failure.
    pub fn into_stream<S, B>(self, chunks: S, cancel: CancellationToken) -> ProviderStream
    where
        S: Stream<Item = Result<B, ProviderError>> + Send + 'static,
        B: AsRef<[u8]> + Send + 'static,
    {
        decoded_stream(self, chunks, cancel)
    }
    // jscpd:ignore-end

    fn detail(&self, message: impl Into<String>, code: Option<&str>) -> ErrorDetail {
        ErrorDetail {
            message: message.into(),
            code: code.map(str::to_owned),
            request_id: self.request_id.clone(),
            ..Default::default()
        }
    }
    fn malformed(&self, message: impl Into<String>) -> ProviderError {
        ProviderError::malformed_stream(message, self.request_id.clone())
    }

    fn frame(&mut self, frame: &SseEvent) -> Result<Vec<ProviderEvent>, ProviderError> {
        if matches!(self.phase, Phase::Ended | Phase::Failed) {
            return Err(self.malformed("event after the stream ended"));
        }
        let data = serde_json::from_str::<Value>(&frame.data)
            .unwrap_or_else(|_| Value::String(frame.data.clone()));
        let kind = data
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(&frame.event);
        let mut events = Vec::new();
        if kind == "error" || kind == "response.failed" {
            let error = if kind == "error" {
                data.get("error").filter(|v| v.is_object()).unwrap_or(&data)
            } else {
                &data["response"]["error"]
            };
            let cause = self.provider_failure(error);
            if kind == "response.failed" && self.phase == Phase::Open {
                let response = &data["response"];
                self.check_response_id(response)
                    .map_err(|e| self.malformed(e))?;
                if let Some(output) = response["output"].as_array() {
                    self.final_items(output, &mut events)
                        .map_err(|e| self.malformed(e))?;
                }
                if !response["usage"].is_null() {
                    events.push(ProviderEvent::Usage(
                        usage(response).map_err(|e| self.malformed(e))?,
                    ));
                }
                if !events.is_empty() {
                    self.phase = Phase::Failed;
                    self.terminal_failure = Some(cause);
                    return Ok(events);
                }
            }
            return Err(cause);
        }
        if kind == "response.created" {
            if self.phase != Phase::Waiting {
                return Err(self.malformed("duplicate response.created"));
            }
            let response = &data["response"];
            let id = string(response, "id").map_err(|err| self.malformed(err))?;
            self.phase = Phase::Open;
            self.response_id = Some(id.to_owned());
            events.push(ProviderEvent::ResponseStart {
                response_id: Some(id.into()),
                model: response["model"].as_str().map(ModelId::from),
            });
        } else if let Some(result) = self.apply(kind, &data, &mut events) {
            result.map_err(|err| self.malformed(format!("{kind}: {err}")))?;
            // Forward the first snapshot of native items too, so a later
            // disconnect before item.done does not erase what arrived.
            let unmapped_start = match kind {
                "response.output_item.added" => !matches!(
                    data["item"]["type"].as_str(),
                    Some("function_call" | "reasoning" | "message")
                ),
                "response.content_part.added" => !matches!(
                    data["part"]["type"].as_str(),
                    Some("output_text" | "refusal" | "reasoning_text")
                ),
                _ => false,
            };
            // Text blocks keep the phase of their message. Also pass on a
            // phased terminal frame, for hosts that replay the original
            // messages verbatim.
            let phased = self.adapter() != &*OPENAI_ADAPTER
                && matches!(kind, "response.completed" | "response.incomplete")
                && data["response"]["output"].as_array().is_some_and(|items| {
                    items
                        .iter()
                        .any(|item| item["type"] == "message" && item["phase"].is_string())
                });
            if phased || unmapped_start {
                let before_stop = events
                    .iter()
                    .position(|e| matches!(e, ProviderEvent::Stop { .. }))
                    .unwrap_or(events.len());
                events.insert(
                    before_stop,
                    ProviderEvent::Passthrough(RawEvent {
                        provider: self.provider(),
                        event_type: Some(kind.to_owned()),
                        data,
                    }),
                );
            }
        } else {
            events.push(ProviderEvent::Passthrough(RawEvent {
                provider: self.provider(),
                event_type: Some(kind.to_owned()),
                data,
            }));
        }
        Ok(events)
    }

    fn provider_failure(&self, error: &Value) -> ProviderError {
        let code = error["code"].as_str().or_else(|| error["type"].as_str());
        let detail = self.detail(
            error["message"]
                .as_str()
                .unwrap_or("Responses request failed"),
            code,
        );
        crate::error::classify(detail, None)
    }

    fn apply(
        &mut self,
        kind: &str,
        data: &Value,
        out: &mut Vec<ProviderEvent>,
    ) -> Option<WireResult<()>> {
        let result = match kind {
            "response.queued" | "response.in_progress" => return Some(Ok(())),
            "response.completed" | "response.incomplete" => {
                self.terminal(kind, &data["response"], out)
            }
            "response.output_item.added" | "response.output_item.done" => {
                number(data, "output_index").and_then(|i| {
                    self.item_snapshot(
                        i,
                        &data["item"],
                        kind.rsplit('.').next() == Some("done"),
                        out,
                    )
                })
            }
            "response.content_part.added"
            | "response.content_part.done"
            | "response.output_text.delta"
            | "response.output_text.done"
            | "response.output_text.annotation.added"
            | "response.refusal.delta"
            | "response.refusal.done"
            | "response.function_call_arguments.delta"
            | "response.function_call_arguments.done"
            | "response.reasoning_summary_part.added"
            | "response.reasoning_summary_part.done"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_text.delta"
            | "response.reasoning_text.done" => self.item_event(kind, data, out),
            _ => return None,
        };
        if self.phase == Phase::Waiting {
            Some(Err("event before response.created".into()))
        } else {
            Some(result)
        }
    }

    fn item_event(
        &mut self,
        kind: &str,
        data: &Value,
        out: &mut Vec<ProviderEvent>,
    ) -> WireResult<()> {
        let i = number(data, "output_index")?;
        let item = self
            .items
            .get(&i)
            .ok_or_else(|| format!("unknown output index {i}"))?;
        if item.done || item.id.as_deref() != Some(string(data, "item_id")?) {
            return Err(format!("event for inactive or mismatched item {i}"));
        }
        let snapshot = kind.rsplit('.').next() == Some("done");
        if kind.starts_with("response.content_part.") {
            let part = number(data, "content_index")?;
            return self.part_snapshot(i, part, &data["part"], snapshot, out);
        }
        if kind == "response.output_text.annotation.added" {
            let part = number(data, "content_index")?;
            return self.block((i, Some(part)))?.annotation(
                number(data, "annotation_index")?,
                &data["annotation"],
                out,
            );
        }
        let (wire_index, field, text) = if kind.starts_with("response.function_call_arguments.") {
            (
                (i, None),
                Field::Arguments,
                string(data, if snapshot { "arguments" } else { "delta" })?,
            )
        } else if kind.starts_with("response.reasoning_summary_") {
            let text = if kind.contains("_part.") {
                string(&data["part"], "text")?
            } else {
                string(data, if snapshot { "text" } else { "delta" })?
            };
            return self.block((i, None))?.update(
                Field::Summary(SummaryPartIndex::new(number(data, "summary_index")?)),
                text,
                snapshot || kind.contains("_part."),
                out,
            );
        } else if kind.starts_with("response.reasoning_text.") {
            (
                (i, None),
                Field::Reasoning(number(data, "content_index")?),
                string(data, if snapshot { "text" } else { "delta" })?,
            )
        } else {
            let p = number(data, "content_index")?;
            let expected = if kind.starts_with("response.refusal.") {
                BlockKind::Refusal
            } else {
                BlockKind::Text
            };
            if self.block((i, Some(p)))?.kind != expected {
                return Err("text event for a different content type".into());
            }
            let key = if !snapshot {
                "delta"
            } else if expected == BlockKind::Refusal {
                "refusal"
            } else {
                "text"
            };
            ((i, Some(p)), Field::Text, string(data, key)?)
        };
        self.block(wire_index)?.update(field, text, snapshot, out)
    }

    fn start(
        &mut self,
        wire_index: WireIndex,
        kind: BlockKind,
        block: ContentBlock,
        out: &mut Vec<ProviderEvent>,
    ) -> WireResult<()> {
        if let Some(prior) = self.blocks.get(&wire_index) {
            if prior.kind != kind {
                return Err("content type changed during response".into());
            }
        } else {
            let index: BlockIndex = narrow(self.blocks.len(), "too many content blocks")?;
            self.blocks.insert(
                wire_index,
                Block {
                    provider: self.provider(),
                    index,
                    kind,
                    fields: BTreeMap::new(),
                    annotations: Vec::new(),
                    native_reasoning: None,
                    stopped: false,
                },
            );
            out.push(ProviderEvent::BlockStart { index, block });
        }
        Ok(())
    }

    fn block(&mut self, wire_index: WireIndex) -> WireResult<&mut Block> {
        self.blocks
            .get_mut(&wire_index)
            .ok_or_else(|| format!("unknown content block {wire_index:?}"))
    }

    fn item_snapshot(
        &mut self,
        i: u32,
        value: &Value,
        done: bool,
        out: &mut Vec<ProviderEvent>,
    ) -> WireResult<()> {
        let kind = string(value, "type")?;
        let id = value["id"].as_str();
        let client_search = self.adapter() == &*OPENAI_ADAPTER
            && kind == "tool_search_call"
            && value["execution"] == "client";
        let function = if client_search {
            Some(ToolCallBlock::new(
                string(value, "call_id")?,
                BuiltinTool::ToolSearch.name(),
                serde_json::json!({}),
            ))
        } else if kind == "function_call" {
            Some(function_block(value)?)
        } else {
            None
        };
        if let Some(item) = self.items.get(&i) {
            if item.kind != kind || item.id.as_deref() != id || item.function != function {
                return Err(format!("output item {i} changed identity"));
            }
            if !done {
                return Err("duplicate item start".into());
            }
        } else {
            self.items.insert(
                i,
                Item {
                    id: id.map(str::to_owned),
                    kind: kind.into(),
                    function: function.clone(),
                    message_phase: None,
                    done: false,
                },
            );
        }
        let wire_index = (i, None);
        match (kind, function) {
            ("message", _) => {
                self.keep_phase(i, value, out);
                if let Some(parts) = value["content"].as_array() {
                    for (p, part) in parts.iter().enumerate() {
                        self.part_snapshot(
                            i,
                            narrow(p, "too many content parts")?,
                            part,
                            done,
                            out,
                        )?;
                    }
                }
            }
            (_, Some(function)) => {
                self.start(wire_index, BlockKind::Arguments, function.into(), out)?;
                // A client search supplies a complete arguments object at
                // completion, unlike a function's streamed JSON fragments.
                if !client_search || done {
                    let search_args;
                    let arguments = if client_search {
                        if !value["arguments"].is_object() {
                            return Err("client tool search needs an arguments object".into());
                        }
                        search_args = value["arguments"].to_string();
                        &search_args
                    } else {
                        string(value, "arguments")?
                    };
                    self.block(wire_index)?
                        .update(Field::Arguments, arguments, true, out)?;
                    self.tool_call = true;
                }
            }
            ("reasoning", _) => {
                self.start(
                    wire_index,
                    BlockKind::Reasoning,
                    ReasoningBlock {
                        item_id: id.map(Into::into),
                        binding: Some(ProviderBinding::provider(self.provider())),
                        ..Default::default()
                    }
                    .into(),
                    out,
                )?;
                self.block(wire_index)?.reasoning(value, done, out)?;
            }
            _ if done => {
                let block = opaque(value, self.provider());
                self.start(wire_index, BlockKind::Opaque, block, out)?;
            }
            _ => {}
        }
        if done {
            for (_, block) in self.blocks.range_mut((i, None)..=(i, Some(u32::MAX))) {
                block.stop(out);
            }
            self.items
                .get_mut(&i)
                .ok_or_else(|| format!("unknown output item {i}"))?
                .done = true;
        }
        Ok(())
    }

    /// Keep the phase of a message. The text blocks that already started get
    /// it now, and later ones start with it. A snapshot without a phase
    /// leaves the known one.
    fn keep_phase(&mut self, i: u32, message: &Value, out: &mut Vec<ProviderEvent>) {
        let Some(phase) = message["phase"].as_str() else {
            return;
        };
        let payload = phase_payload(self.provider(), phase);
        let Some(item) = self.items.get_mut(&i) else {
            return;
        };
        if item.message_phase.as_ref() == Some(&payload) {
            return;
        }
        for (_, block) in self.blocks.range((i, None)..=(i, Some(u32::MAX))) {
            if matches!(block.kind, BlockKind::Text | BlockKind::Refusal) {
                out.push(ProviderEvent::TextMetadata {
                    index: block.index,
                    payload: payload.clone(),
                });
            }
        }
        item.message_phase = Some(payload);
    }

    fn part_snapshot(
        &mut self,
        i: u32,
        p: u32,
        value: &Value,
        done: bool,
        out: &mut Vec<ProviderEvent>,
    ) -> WireResult<()> {
        let kind = string(value, "type")?;
        if self
            .items
            .get(&i)
            .is_some_and(|item| item.kind == "reasoning")
            && kind == "reasoning_text"
        {
            return self.block((i, None))?.update(
                Field::Reasoning(p),
                string(value, "text")?,
                true,
                out,
            );
        }
        let Some(message) = self.items.get(&i).filter(|item| item.kind == "message") else {
            return Err("content part belongs to a non-message item".into());
        };
        let text = TextBlock {
            native: message.message_phase.clone(),
            ..TextBlock::default()
        };
        let wire_index = (i, Some(p));
        match kind {
            "output_text" | "refusal" => {
                let refusal = kind == "refusal";
                self.refusal |= refusal;
                self.start(
                    wire_index,
                    if refusal {
                        BlockKind::Refusal
                    } else {
                        BlockKind::Text
                    },
                    text.into(),
                    out,
                )?;
                let block = self.block(wire_index)?;
                block.update(
                    Field::Text,
                    string(value, if refusal { "refusal" } else { "text" })?,
                    true,
                    out,
                )?;
                if let Some(list) = value["annotations"].as_array() {
                    for (n, ann) in list.iter().enumerate() {
                        block.annotation(narrow(n, "too many annotations")?, ann, out)?;
                    }
                }
            }
            _ if done => {
                let block = opaque(value, self.provider());
                self.start(wire_index, BlockKind::Opaque, block, out)?;
            }
            _ => return Ok(()),
        }
        if done {
            self.block(wire_index)?.stop(out);
        }
        Ok(())
    }

    fn check_response_id(&self, response: &Value) -> WireResult<()> {
        if response["id"]
            .as_str()
            .is_some_and(|id| Some(id) != self.response_id.as_deref())
        {
            return Err("terminal frame belongs to a different response".into());
        }
        Ok(())
    }

    fn final_items(&mut self, output: &[Value], out: &mut Vec<ProviderEvent>) -> WireResult<()> {
        for (i, item) in output.iter().enumerate() {
            self.item_snapshot(narrow(i, "too many output items")?, item, true, out)?;
        }
        Ok(())
    }

    fn terminal(
        &mut self,
        kind: &str,
        response: &Value,
        out: &mut Vec<ProviderEvent>,
    ) -> WireResult<()> {
        if self.phase != Phase::Open {
            return Err("terminal event before response.created".into());
        }
        let output = response["output"]
            .as_array()
            .ok_or("terminal response has no output array")?;
        self.check_response_id(response)?;
        self.final_items(output, out)?;
        if self.items.values().any(|item| !item.done) {
            return Err("terminal event omitted an unfinished output item".into());
        }
        if !response["usage"].is_null() {
            out.push(ProviderEvent::Usage(usage(response)?));
        }
        let reason = if kind == "response.incomplete" {
            match string(&response["incomplete_details"], "reason")? {
                "max_output_tokens" => StopReason::MaxOutputTokens,
                "content_filter" => StopReason::ContentFilter,
                reason => StopReason::Other(reason.into()),
            }
        } else if self.tool_call {
            StopReason::ToolUse
        } else if self.refusal {
            StopReason::Refusal {
                category: None,
                explanation: None,
            }
        } else {
            StopReason::EndTurn
        };
        out.push(ProviderEvent::Stop { reason });
        self.phase = Phase::Ended;
        Ok(())
    }
}

// Totals remain useful when a compatible endpoint omits the detailed counters.
// The SDK owns the field types inside each breakdown.
#[derive(Deserialize)]
struct WireUsage {
    input_tokens: u64,
    output_tokens: u64,
    input_tokens_details: Option<InputTokenDetails>,
    output_tokens_details: Option<OutputTokenDetails>,
}

fn usage(response: &Value) -> WireResult<Usage> {
    let counts = WireUsage::deserialize(&response["usage"])
        .map_err(|e| format!("invalid Responses usage: {e}"))?;
    let read = counts
        .input_tokens_details
        .as_ref()
        .map(|d| u64::from(d.cached_tokens));
    let write = counts
        .input_tokens_details
        .and_then(|d| d.cache_write_tokens)
        .map(|n| narrow::<_, u64>(n, "negative cache write count"))
        .transpose()?;
    let input = counts
        .input_tokens
        .checked_sub(read.unwrap_or_default())
        .and_then(|input| input.checked_sub(write.unwrap_or_default()))
        .ok_or("cached tokens exceed input tokens")?;
    Ok(Usage {
        input_tokens: Some(BilledTokens::new(input)),
        output_tokens: Some(BilledTokens::new(counts.output_tokens)),
        cache_read_tokens: read.map(BilledTokens::new),
        cache_write_tokens: write.map(BilledTokens::new),
        reasoning_tokens: counts
            .output_tokens_details
            .map(|d| BilledTokens::new(d.reasoning_tokens.into())),
        service_tier: response["service_tier"].as_str().map(str::to_owned),
        ..Usage::default()
    })
}

impl Block {
    fn reasoning(
        &mut self,
        value: &Value,
        done: bool,
        out: &mut Vec<ProviderEvent>,
    ) -> WireResult<()> {
        for (name, is_summary) in [("summary", true), ("content", false)] {
            if let Some(parts) = value[name].as_array() {
                for (n, part) in parts.iter().enumerate() {
                    let n: u32 = narrow(n, "too many reasoning parts")?;
                    self.update(
                        if is_summary {
                            Field::Summary(SummaryPartIndex::new(n))
                        } else {
                            Field::Reasoning(n)
                        },
                        string(part, "text")?,
                        true,
                        out,
                    )?;
                }
            }
        }
        // The SDK explicitly marks reasoning ciphertext on item.added
        // as provisional. Only the completed payload is replayable.
        if done && let Some(text) = value["encrypted_content"].as_str() {
            self.update(Field::Encrypted, text, true, out)?;
            if self.native_reasoning.as_ref() != Some(value) {
                self.native_reasoning = Some(value.clone());
                out.push(ProviderEvent::ReasoningMetadata {
                    index: self.index,
                    payload: NativePayload {
                        provider: self.provider.clone(),
                        value: value.clone(),
                    },
                });
            }
        }
        Ok(())
    }

    fn update(
        &mut self,
        field: Field,
        value: &str,
        snapshot: bool,
        out: &mut Vec<ProviderEvent>,
    ) -> WireResult<()> {
        let matches = matches!(
            (self.kind, field),
            (BlockKind::Text | BlockKind::Refusal, Field::Text)
                | (BlockKind::Arguments, Field::Arguments)
                | (
                    BlockKind::Reasoning,
                    Field::Reasoning(_) | Field::Summary(_) | Field::Encrypted
                )
        );
        if !matches {
            return Err("delta does not match the open block type".into());
        }
        let first = !self.fields.contains_key(&field);
        let known = self.fields.entry(field).or_default();
        let suffix = if snapshot {
            value
                .strip_prefix(known.as_str())
                .ok_or("completion differs from previously emitted content")?
        } else {
            value
        };
        if suffix.is_empty() && !(first && matches!(field, Field::Summary(_) | Field::Encrypted)) {
            return Ok(());
        }
        if self.stopped {
            return Err("delta after content block ended".into());
        }
        known.push_str(suffix);
        let delta = match field {
            Field::Text => Delta::Text {
                text: suffix.into(),
            },
            Field::Arguments => Delta::ToolArguments {
                json: suffix.into(),
            },
            Field::Reasoning(_) => Delta::Reasoning {
                text: suffix.into(),
            },
            Field::Summary(part) => Delta::ReasoningSummary {
                part,
                text: suffix.into(),
            },
            Field::Encrypted => Delta::Encrypted {
                data: suffix.into(),
            },
        };
        out.push(ProviderEvent::BlockDelta {
            index: self.index,
            delta,
        });
        Ok(())
    }

    fn stop(&mut self, out: &mut Vec<ProviderEvent>) {
        if !self.stopped {
            out.push(ProviderEvent::BlockStop { index: self.index });
            self.stopped = true;
        }
    }

    fn annotation(
        &mut self,
        n: u32,
        value: &Value,
        out: &mut Vec<ProviderEvent>,
    ) -> WireResult<()> {
        if let Some(prior) = self.annotations.get(n as usize) {
            return if prior == value {
                Ok(())
            } else {
                Err("citation changed during streaming".into())
            };
        }
        if self.kind != BlockKind::Text || self.stopped || n as usize != self.annotations.len() {
            return Err("out of order or unexpected text annotation".into());
        }
        let target = match value["type"].as_str() {
            Some("url_citation") => CitationTarget::Url {
                url: string(value, "url")?.into(),
            },
            Some("file_citation" | "container_file_citation" | "file_path") => {
                CitationTarget::File {
                    file_id: string(value, "file_id")?.into(),
                }
            }
            _ => CitationTarget::Other,
        };
        let citation = Citation {
            target,
            cited_text: None,
            title: value["title"].as_str().map(str::to_owned),
            native: Some(NativePayload {
                provider: self.provider.clone(),
                value: value.clone(),
            }),
        };
        self.annotations.push(value.clone());
        out.push(ProviderEvent::BlockDelta {
            index: self.index,
            delta: Delta::Citation { citation },
        });
        Ok(())
    }
}

fn function_block(value: &Value) -> WireResult<ToolCallBlock> {
    let wire =
        FunctionToolCall::deserialize(value).map_err(|e| format!("invalid function call: {e}"))?;
    let mut block = ToolCallBlock::new(wire.call_id, wire.name, serde_json::json!({}));
    block.toolset = wire.namespace;
    if let Some(ToolCallCaller::Program(program)) = wire.caller {
        block.caller = Some(ToolCaller {
            tool_type: "program".into(),
            call_id: ServerToolCallId::new(program.caller_id),
        });
    }
    Ok(block)
}

fn opaque(value: &Value, provider: BindingNamespace) -> ContentBlock {
    OpaqueBlock {
        provider: provider.clone(),
        raw: value.clone(),
        binding: Some(ProviderBinding::provider(provider)),
    }
    .into()
}

impl SseDecoder for StreamDecoder {
    fn decode(&mut self, frame: &SseEvent) -> Result<Vec<ProviderEvent>, ProviderError> {
        self.decode(frame)
    }
    fn finish(&mut self) -> Result<(), ProviderError> {
        self.finish()
    }
    fn is_finished(&self) -> bool {
        self.is_finished()
    }
    fn sequence_error(&self, error: EventSequenceError) -> ProviderError {
        self.malformed(error.to_string())
    }
}
