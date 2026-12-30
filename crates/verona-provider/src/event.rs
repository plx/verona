//! Canonical streaming events, and an accumulator that rebuilds a response
//! from them.
//!
//! Owned by #51: Define canonical content blocks and the provider interface.
//!
//! Every adapter decodes its provider's stream into [`ProviderEvent`]s:
//!
//! 1. [`ResponseStart`](ProviderEvent::ResponseStart) once, first. It is the
//!    first evidence that the provider accepted the request; a lowered request
//!    on its own is only prepared.
//! 2. For each content block, a [`BlockStart`](ProviderEvent::BlockStart)
//!    carrying the block's initial state, any number of
//!    [`BlockDelta`](ProviderEvent::BlockDelta)s that extend it, and a
//!    [`BlockStop`](ProviderEvent::BlockStop). Block indices count from zero
//!    in the order blocks start. Blocks may interleave.
//! 3. [`Usage`](ProviderEvent::Usage) whenever the provider reports it, and
//!    [`Stop`](ProviderEvent::Stop) once, after every block has stopped.
//!    Nothing follows `Stop`.
//!
//! [`Passthrough`](ProviderEvent::Passthrough) carries provider events the
//! adapter does not understand, so nothing is dropped silently.
//!
//! [`ResponseAccumulator`] applies events in order and yields a
//! [`DecodedResponse`]: the finished blocks, usage and stop reason, or as much
//! of them as arrived before a stream was interrupted.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_content::block::{Citation, ContentBlock, NativePayload};
use verona_types::{BilledTokens, BindingNamespace, BlockIndex, ModelId, SummaryPartIndex};

use crate::error::EventSequenceError;

/// One decoded event from a provider's response stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ProviderEvent {
    /// The provider accepted the request and began its response.
    ResponseStart {
        /// The provider's id for the response.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_id: Option<String>,
        /// The model that is answering, as the provider names it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<ModelId>,
    },
    /// A content block began.
    BlockStart {
        /// The block's index: zero for the first block to start, and so on.
        index: BlockIndex,
        /// The block's initial state. Text starts empty and a tool call starts
        /// with its id and name; a block that arrives whole, such as a
        /// server-tool result, starts complete.
        block: ContentBlock,
    },
    /// More of a block arrived.
    BlockDelta {
        /// The block's index.
        index: BlockIndex,
        /// What arrived.
        delta: Delta,
    },
    /// A block is complete.
    BlockStop {
        /// The block's index.
        index: BlockIndex,
    },
    /// A finalized provider snapshot for stateless replay. It may enrich a
    /// completed reasoning block before the response stops. It never reopens
    /// the block or changes the canonical text, ciphertext or completion state.
    ReasoningMetadata {
        /// Index of the reasoning block.
        index: BlockIndex,
        /// Complete provider-tagged native item.
        payload: NativePayload,
    },
    /// The provider's fields for a text block, when they arrive after the
    /// block started. A block that starts with them needs no such event. It may
    /// come after the block stopped, but before the response stops. It never
    /// reopens the block or changes its text.
    TextMetadata {
        /// Index of the text block.
        index: BlockIndex,
        /// The complete new value of the block's
        /// [`native`](verona_content::block::TextBlock::native) field.
        payload: NativePayload,
    },
    /// Token counts so far.
    Usage(Usage),
    /// The response is complete.
    Stop {
        /// Why the model stopped.
        reason: StopReason,
    },
    /// A provider event the adapter does not model, kept verbatim.
    Passthrough(RawEvent),
}

impl ProviderEvent {
    /// The `event` tag this event serializes with, such as `"block_delta"`.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::ResponseStart { .. } => "response_start",
            Self::BlockStart { .. } => "block_start",
            Self::BlockDelta { .. } => "block_delta",
            Self::BlockStop { .. } => "block_stop",
            Self::ReasoningMetadata { .. } => "reasoning_metadata",
            Self::TextMetadata { .. } => "text_metadata",
            Self::Usage(_) => "usage",
            Self::Stop { .. } => "stop",
            Self::Passthrough(_) => "passthrough",
        }
    }
}

/// An increment to a content block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Delta {
    /// Text to append to a text block.
    Text {
        /// The text.
        text: String,
    },
    /// A citation to add to a text block.
    Citation {
        /// The citation.
        citation: Citation,
    },
    /// Reasoning text to append to a reasoning block.
    Reasoning {
        /// The text.
        text: String,
    },
    /// Text to append to one summary part of a reasoning block. Parts are
    /// numbered from zero and start in order.
    ReasoningSummary {
        /// The part.
        part: SummaryPartIndex,
        /// The text.
        text: String,
    },
    /// Signature text to append to a reasoning block.
    Signature {
        /// The signature text.
        signature: String,
    },
    /// Encrypted reasoning to append to a reasoning block.
    Encrypted {
        /// The encrypted text.
        data: String,
    },
    /// A fragment of a tool call's JSON arguments, or of a server-tool call's
    /// input. Fragments join into the complete JSON text.
    ToolArguments {
        /// The fragment.
        json: String,
    },
}

impl Delta {
    /// The `kind` tag this delta serializes with, such as `"text"`.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Text { .. } => "text",
            Self::Citation { .. } => "citation",
            Self::Reasoning { .. } => "reasoning",
            Self::ReasoningSummary { .. } => "reasoning_summary",
            Self::Signature { .. } => "signature",
            Self::Encrypted { .. } => "encrypted",
            Self::ToolArguments { .. } => "tool_arguments",
        }
    }
}

/// Token counts and billing details for one response.
///
/// Each report gives running totals for the response so far. A later report
/// replaces the fields it carries and leaves the others as they were; see
/// [`Usage::merge`]. Adapters normalize provider counts to these meanings.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Usage {
    /// Input tokens processed without the cache: neither read from it nor
    /// written to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<BilledTokens>,
    /// Generated tokens, reasoning included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<BilledTokens>,
    /// Input tokens read from the prompt cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<BilledTokens>,
    /// Input tokens written to the prompt cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<BilledTokens>,
    /// The part of `output_tokens` spent on reasoning, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<BilledTokens>,
    /// The part of `cache_write_tokens` written with the provider's default
    /// lifetime ([`CacheTtl::Default`](crate::request::CacheTtl::Default)),
    /// when the provider splits writes by lifetime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_default_ttl_tokens: Option<BilledTokens>,
    /// The part of `cache_write_tokens` written with the provider's longer
    /// lifetime ([`CacheTtl::Extended`](crate::request::CacheTtl::Extended)),
    /// when the provider splits writes by lifetime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_extended_ttl_tokens: Option<BilledTokens>,
    /// Requests made by provider-run tools, by tool name, such as
    /// `"web_search"`. A tool the provider does not report is absent.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub server_tool_requests: BTreeMap<String, u64>,
    /// The service tier that served the response, as the provider names it,
    /// such as `"standard"`, `"priority"` or `"batch"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    /// The inference speed mode used, as the provider names it, such as
    /// `"standard"` or `"fast"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<String>,
    /// Where inference ran, as the provider names it, such as `"global"` or
    /// `"us"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_geo: Option<String>,
}

impl Usage {
    /// Take every field `newer` reports, keeping the rest.
    pub fn merge(&mut self, newer: &Self) {
        let take = |field: &mut Option<BilledTokens>, newer: Option<BilledTokens>| {
            if newer.is_some() {
                *field = newer;
            }
        };
        take(&mut self.input_tokens, newer.input_tokens);
        take(&mut self.output_tokens, newer.output_tokens);
        take(&mut self.cache_read_tokens, newer.cache_read_tokens);
        take(&mut self.cache_write_tokens, newer.cache_write_tokens);
        take(&mut self.reasoning_tokens, newer.reasoning_tokens);
        take(
            &mut self.cache_write_default_ttl_tokens,
            newer.cache_write_default_ttl_tokens,
        );
        take(
            &mut self.cache_write_extended_ttl_tokens,
            newer.cache_write_extended_ttl_tokens,
        );
        for (tool, requests) in &newer.server_tool_requests {
            self.server_tool_requests.insert(tool.clone(), *requests);
        }
        let take_text = |field: &mut Option<String>, newer: &Option<String>| {
            if newer.is_some() {
                field.clone_from(newer);
            }
        };
        take_text(&mut self.service_tier, &newer.service_tier);
        take_text(&mut self.speed, &newer.speed);
        take_text(&mut self.inference_geo, &newer.inference_geo);
    }

    /// All input tokens: uncached, read from the cache, and written to it.
    #[must_use]
    pub fn total_input_tokens(&self) -> BilledTokens {
        [
            self.input_tokens,
            self.cache_read_tokens,
            self.cache_write_tokens,
        ]
        .into_iter()
        .flatten()
        .sum()
    }
}

/// Why the model stopped.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The model finished its turn.
    EndTurn,
    /// The model wants tool results before it continues.
    ToolUse,
    /// The output limit was reached.
    MaxOutputTokens,
    /// The model generated a stop sequence.
    StopSequence {
        /// The sequence, when the provider reports it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sequence: Option<String>,
    },
    /// The provider paused a long turn. Sending the response back continues
    /// it.
    Pause,
    /// The model declined to continue.
    Refusal {
        /// The policy category that triggered the refusal, as the provider
        /// names it, such as `"cyber"`, when it reports one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        category: Option<String>,
        /// The provider's human-readable explanation, when it gives one. The
        /// text is not guaranteed to be stable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        explanation: Option<String>,
    },
    /// A content filter stopped the response.
    ContentFilter,
    /// The response filled the model's context window.
    ContextWindowExceeded,
    /// A reason Verona does not model, as the provider spelled it.
    Other(String),
}

impl StopReason {
    /// Whether the model finished its turn with a final answer: it ended the
    /// turn or generated a stop sequence.
    ///
    /// Every other reason leaves the turn open or cuts it short: a tool call
    /// or pause waits for more, and the output limit, a refusal, a filter, a
    /// full context window or an unmodeled reason stop it early.
    #[must_use]
    pub fn ends_turn(&self) -> bool {
        match self {
            Self::EndTurn | Self::StopSequence { .. } => true,
            Self::ToolUse
            | Self::MaxOutputTokens
            | Self::Pause
            | Self::Refusal { .. }
            | Self::ContentFilter
            | Self::ContextWindowExceeded
            | Self::Other(_) => false,
        }
    }
}

/// A provider event kept verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawEvent {
    /// The binding namespace of the decoder that kept it: `anthropic` for
    /// the Messages decoder, under Bedrock and Vertex too, and the adapter id
    /// for the Responses decoder. Not a registration key.
    pub provider: BindingNamespace,
    /// The provider's name for the event, such as an SSE `event:` field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_type: Option<String>,
    /// The event's data. Data that is not JSON is kept as a JSON string.
    pub data: Value,
}

/// Everything decoded from a response stream.
///
/// The same shape describes a finished response and one cut short:
/// [`is_complete`](Self::is_complete) tells them apart.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DecodedResponse {
    /// Whether the provider started a response, accepting the request.
    pub started: bool,
    /// The provider's id for the response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    /// The model that answered, as the provider names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
    /// The content blocks, by index.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<ContentBlock>,
    /// Indices of blocks that never stopped. Their content is what arrived.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub incomplete: Vec<BlockIndex>,
    /// The latest token counts.
    #[serde(default)]
    pub usage: Usage,
    /// Why the model stopped, if the stream got that far.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<StopReason>,
    /// Provider events the adapter passed through, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passthrough: Vec<RawEvent>,
}

impl DecodedResponse {
    /// Whether the response started, and reached its stop with every block
    /// finished.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.started && self.stop.is_some() && self.incomplete.is_empty()
    }
}

/// Rebuilds a [`DecodedResponse`] from [`ProviderEvent`]s.
///
/// Tool-call arguments arrive as JSON text fragments. When a call's block
/// stops, the joined text is parsed; text that is not valid JSON is kept as a
/// JSON string so nothing is lost.
///
/// ```
/// use verona_content::block::ContentBlock;
/// use verona_provider::event::{Delta, ProviderEvent, ResponseAccumulator, StopReason};
/// use verona_types::BlockIndex;
///
/// let first = BlockIndex::FIRST;
/// let mut accumulator = ResponseAccumulator::new();
/// for event in [
///     ProviderEvent::ResponseStart { response_id: None, model: None },
///     ProviderEvent::BlockStart { index: first, block: ContentBlock::text("") },
///     ProviderEvent::BlockDelta { index: first, delta: Delta::Text { text: "Hi".into() } },
///     ProviderEvent::BlockStop { index: first },
///     ProviderEvent::Stop { reason: StopReason::EndTurn },
/// ] {
///     accumulator.apply(&event)?;
/// }
/// let response = accumulator.finish();
/// assert!(response.is_complete());
/// assert_eq!(response.blocks, [ContentBlock::text("Hi")]);
/// # Ok::<(), verona_provider::error::EventSequenceError>(())
/// ```
#[derive(Debug, Clone, Default)]
pub struct ResponseAccumulator {
    response: DecodedResponse,
    slots: Vec<Slot>,
}

/// Per-block state the accumulator keeps beside the block itself.
#[derive(Debug, Clone, Default)]
struct Slot {
    /// The block's index, which is also its position in the response.
    index: BlockIndex,
    stopped: bool,
    /// Joined argument fragments, for tool and server-tool calls.
    arguments: Option<String>,
}

impl ResponseAccumulator {
    /// An accumulator that has seen no events.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply the next event.
    ///
    /// # Errors
    ///
    /// When the event breaks the event contract: any event arrives after
    /// [`Stop`](ProviderEvent::Stop), `Stop` arrives before
    /// [`ResponseStart`](ProviderEvent::ResponseStart) or while a block is
    /// open, a block starts out of order, an event names a block that never
    /// started or already stopped, or a delta does not fit its block. The
    /// accumulator is unchanged.
    pub fn apply(&mut self, event: &ProviderEvent) -> Result<(), EventSequenceError> {
        if self.response.stop.is_some() {
            return Err(EventSequenceError::AfterStop {
                event: event.kind(),
            });
        }
        match event {
            ProviderEvent::ResponseStart { response_id, model } => {
                self.response.started = true;
                if response_id.is_some() {
                    self.response.response_id.clone_from(response_id);
                }
                if model.is_some() {
                    self.response.model.clone_from(model);
                }
            }
            ProviderEvent::BlockStart { index, block } => {
                let expected = self.response.blocks.len();
                if index.position() != expected {
                    return Err(EventSequenceError::UnexpectedIndex {
                        expected,
                        found: *index,
                    });
                }
                self.response.blocks.push(block.clone());
                self.slots.push(Slot {
                    index: *index,
                    ..Slot::default()
                });
            }
            ProviderEvent::BlockDelta { index, delta } => {
                let (block, slot) = self.open_block(*index)?;
                apply_delta(*index, block, slot, delta)?;
            }
            ProviderEvent::BlockStop { index } => {
                let (block, slot) = self.open_block(*index)?;
                finish_block(block, slot);
                slot.stopped = true;
            }
            ProviderEvent::ReasoningMetadata { index, payload }
            | ProviderEvent::TextMetadata { index, payload } => {
                let block = self
                    .response
                    .blocks
                    .get_mut(index.position())
                    .ok_or(EventSequenceError::UnknownBlock { index: *index })?;
                let native = match (event, &mut *block) {
                    (
                        ProviderEvent::ReasoningMetadata { .. },
                        ContentBlock::Reasoning(reasoning),
                    ) => &mut reasoning.native,
                    (ProviderEvent::TextMetadata { .. }, ContentBlock::Text(text)) => {
                        &mut text.native
                    }
                    _ => {
                        return Err(EventSequenceError::DeltaMismatch {
                            index: *index,
                            delta: event.kind(),
                            block: block.kind(),
                        });
                    }
                };
                *native = Some(payload.clone());
            }
            ProviderEvent::Usage(usage) => self.response.usage.merge(usage),
            ProviderEvent::Stop { reason } => {
                if !self.response.started {
                    return Err(EventSequenceError::StopBeforeStart);
                }
                let open: Vec<BlockIndex> = self
                    .slots
                    .iter()
                    .filter(|slot| !slot.stopped)
                    .map(|slot| slot.index)
                    .collect();
                if !open.is_empty() {
                    return Err(EventSequenceError::StopWithOpenBlocks { open });
                }
                self.response.stop = Some(reason.clone());
            }
            ProviderEvent::Passthrough(raw) => self.response.passthrough.push(raw.clone()),
        }
        Ok(())
    }

    /// The running counts, including all usage reports applied so far.
    #[must_use]
    pub const fn usage(&self) -> &Usage {
        &self.response.usage
    }

    /// What has been decoded so far. Blocks that have not stopped are
    /// finished as far as possible and listed as incomplete.
    #[must_use]
    pub fn snapshot(&self) -> DecodedResponse {
        self.clone().finish()
    }

    /// Everything decoded. Blocks that never stopped are finished as far as
    /// possible and listed as incomplete.
    #[must_use]
    pub fn finish(mut self) -> DecodedResponse {
        for (block, slot) in self.response.blocks.iter_mut().zip(&mut self.slots) {
            if !slot.stopped {
                finish_block(block, slot);
                self.response.incomplete.push(slot.index);
            }
        }
        self.response
    }

    fn open_block(
        &mut self,
        index: BlockIndex,
    ) -> Result<(&mut ContentBlock, &mut Slot), EventSequenceError> {
        let (Some(block), Some(slot)) = (
            self.response.blocks.get_mut(index.position()),
            self.slots.get_mut(index.position()),
        ) else {
            return Err(EventSequenceError::UnknownBlock { index });
        };
        if slot.stopped {
            return Err(EventSequenceError::BlockStopped { index });
        }
        Ok((block, slot))
    }
}

fn apply_delta(
    index: BlockIndex,
    block: &mut ContentBlock,
    slot: &mut Slot,
    delta: &Delta,
) -> Result<(), EventSequenceError> {
    match (&mut *block, delta) {
        (ContentBlock::Text(text), Delta::Text { text: more }) => text.text.push_str(more),
        (ContentBlock::Text(text), Delta::Citation { citation }) => {
            text.citations.push(citation.clone());
        }
        (ContentBlock::Reasoning(reasoning), Delta::Reasoning { text }) => {
            reasoning.text.push_str(text);
        }
        (ContentBlock::Reasoning(reasoning), Delta::ReasoningSummary { part, text }) => {
            let parts = reasoning.summary.len();
            let position = part.position();
            if position == parts {
                reasoning.summary.push(String::new());
            } else if position > parts {
                return Err(EventSequenceError::SummaryPartOutOfOrder {
                    index,
                    expected: parts,
                    found: *part,
                });
            }
            reasoning.summary[position].push_str(text);
        }
        (ContentBlock::Reasoning(reasoning), Delta::Signature { signature }) => {
            reasoning
                .signature
                .get_or_insert_with(String::new)
                .push_str(signature);
        }
        (ContentBlock::Reasoning(reasoning), Delta::Encrypted { data }) => {
            reasoning
                .encrypted
                .get_or_insert_with(String::new)
                .push_str(data);
        }
        (
            ContentBlock::ToolCall(_) | ContentBlock::ServerToolCall(_),
            Delta::ToolArguments { json },
        ) => slot
            .arguments
            .get_or_insert_with(String::new)
            .push_str(json),
        _ => {
            return Err(EventSequenceError::DeltaMismatch {
                index,
                delta: delta.kind(),
                block: block.kind(),
            });
        }
    }
    Ok(())
}

/// Parse joined argument fragments into the call's arguments.
fn finish_block(block: &mut ContentBlock, slot: &Slot) {
    let Some(text) = slot.arguments.as_deref() else {
        return;
    };
    // Some providers send an empty fragment for a call with no arguments.
    // The block's initial arguments stand.
    if text.trim().is_empty() {
        return;
    }
    let parsed = serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()));
    match block {
        ContentBlock::ToolCall(call) => call.arguments = parsed,
        ContentBlock::ServerToolCall(call) => call.input = parsed,
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use verona_content::block::{
        CitationTarget, ReasoningBlock, ServerToolCallBlock, ServerToolResultBlock, TextBlock,
        ToolCallBlock,
    };

    fn at(index: u32) -> BlockIndex {
        BlockIndex::new(index)
    }

    fn part(part: u32) -> SummaryPartIndex {
        SummaryPartIndex::new(part)
    }

    fn start(index: u32, block: impl Into<ContentBlock>) -> ProviderEvent {
        ProviderEvent::BlockStart {
            index: at(index),
            block: block.into(),
        }
    }

    fn delta(index: u32, delta: Delta) -> ProviderEvent {
        ProviderEvent::BlockDelta {
            index: at(index),
            delta,
        }
    }

    fn stop(index: u32) -> ProviderEvent {
        ProviderEvent::BlockStop { index: at(index) }
    }

    fn args(json: &str) -> Delta {
        Delta::ToolArguments { json: json.into() }
    }

    fn accumulate(events: &[ProviderEvent]) -> DecodedResponse {
        let mut accumulator = ResponseAccumulator::new();
        for event in events {
            accumulator.apply(event).expect("valid event");
        }
        accumulator.finish()
    }

    fn citation() -> Citation {
        Citation {
            target: CitationTarget::Url {
                url: "https://example.com/".into(),
            },
            cited_text: None,
            title: None,
            native: None,
        }
    }

    /// A response with interleaved blocks of every streamed kind.
    fn full_stream() -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::ResponseStart {
                response_id: Some("msg_1".into()),
                model: Some("claude-opus-5-5".into()),
            },
            ProviderEvent::Usage(Usage {
                input_tokens: Some(BilledTokens::new(10)),
                output_tokens: Some(BilledTokens::new(1)),
                cache_read_tokens: Some(BilledTokens::new(100)),
                ..Usage::default()
            }),
            start(0, ReasoningBlock::default()),
            delta(
                0,
                Delta::Reasoning {
                    text: "Look ".into(),
                },
            ),
            delta(
                0,
                Delta::Reasoning {
                    text: "first.".into(),
                },
            ),
            delta(
                0,
                Delta::Signature {
                    signature: "sig".into(),
                },
            ),
            stop(0),
            start(1, ContentBlock::text("")),
            delta(
                1,
                Delta::Text {
                    text: "See ".into(),
                },
            ),
            delta(
                1,
                Delta::Citation {
                    citation: citation(),
                },
            ),
            start(2, ToolCallBlock::new("c1", "read", json!({}))),
            delta(
                1,
                Delta::Text {
                    text: "this.".into(),
                },
            ),
            delta(2, args(r#"{"pa"#)),
            delta(2, args(r#"th": "a.rs"}"#)),
            stop(1),
            stop(2),
            start(
                3,
                ServerToolCallBlock {
                    provider: "anthropic".into(),
                    id: "s1".into(),
                    name: "web_search".into(),
                    input: json!({}),
                    caller: None,
                },
            ),
            delta(3, args(r#"{"query": "x"}"#)),
            stop(3),
            start(
                4,
                ServerToolResultBlock {
                    provider: "anthropic".into(),
                    call_id: "s1".into(),
                    result_type: "web_search_tool_result".into(),
                    content: json!([]),
                    caller: None,
                },
            ),
            stop(4),
            ProviderEvent::Passthrough(RawEvent {
                provider: "anthropic".into(),
                event_type: Some("ping".into()),
                data: json!({"type": "ping"}),
            }),
            ProviderEvent::Usage(Usage {
                output_tokens: Some(BilledTokens::new(42)),
                ..Usage::default()
            }),
            ProviderEvent::Stop {
                reason: StopReason::ToolUse,
            },
        ]
    }

    #[test]
    fn a_full_stream_reassembles() {
        let response = accumulate(&full_stream());
        assert!(response.started);
        assert!(response.is_complete());
        assert_eq!(response.response_id.as_deref(), Some("msg_1"));
        assert_eq!(response.model, Some("claude-opus-5-5".into()));
        assert_eq!(
            response.blocks,
            [
                ReasoningBlock {
                    text: "Look first.".into(),
                    signature: Some("sig".into()),
                    ..ReasoningBlock::default()
                }
                .into(),
                TextBlock {
                    text: "See this.".into(),
                    citations: vec![citation()],
                    ..TextBlock::default()
                }
                .into(),
                ToolCallBlock::new("c1", "read", json!({"path": "a.rs"})).into(),
                ServerToolCallBlock {
                    provider: "anthropic".into(),
                    id: "s1".into(),
                    name: "web_search".into(),
                    input: json!({"query": "x"}),
                    caller: None,
                }
                .into(),
                ServerToolResultBlock {
                    provider: "anthropic".into(),
                    call_id: "s1".into(),
                    result_type: "web_search_tool_result".into(),
                    content: json!([]),
                    caller: None,
                }
                .into(),
            ]
        );
        assert_eq!(
            response.usage,
            Usage {
                input_tokens: Some(BilledTokens::new(10)),
                output_tokens: Some(BilledTokens::new(42)),
                cache_read_tokens: Some(BilledTokens::new(100)),
                ..Usage::default()
            }
        );
        assert_eq!(response.usage.total_input_tokens(), BilledTokens::new(110));
        assert_eq!(response.stop, Some(StopReason::ToolUse));
        assert_eq!(response.passthrough.len(), 1);
    }

    #[test]
    fn recorded_usage_keeps_every_count_as_a_json_number() {
        let json = concat!(
            r#"{"input_tokens":18446744073709551615,"output_tokens":30,"cache_read_tokens":1,"#,
            r#""cache_write_tokens":5,"reasoning_tokens":12,"cache_write_default_ttl_tokens":2,"#,
            r#""cache_write_extended_ttl_tokens":3,"server_tool_requests":{"web_search":2}}"#,
        );
        let usage: Usage = serde_json::from_str(json).unwrap();
        assert_eq!(usage.total_input_tokens(), BilledTokens::new(u64::MAX));
        assert_eq!(serde_json::to_string(&usage).unwrap(), json);
    }

    #[test]
    fn usage_merge_keeps_billing_details() {
        let mut usage = Usage {
            input_tokens: Some(BilledTokens::new(10)),
            cache_write_tokens: Some(BilledTokens::new(300)),
            cache_write_default_ttl_tokens: Some(BilledTokens::new(100)),
            cache_write_extended_ttl_tokens: Some(BilledTokens::new(200)),
            service_tier: Some("standard".into()),
            inference_geo: Some("global".into()),
            server_tool_requests: [("web_search".to_owned(), 1)].into(),
            ..Usage::default()
        };
        usage.merge(&Usage {
            output_tokens: Some(BilledTokens::new(50)),
            speed: Some("fast".into()),
            server_tool_requests: [("web_search".to_owned(), 2), ("web_fetch".to_owned(), 1)]
                .into(),
            ..Usage::default()
        });
        assert_eq!(
            usage,
            Usage {
                input_tokens: Some(BilledTokens::new(10)),
                output_tokens: Some(BilledTokens::new(50)),
                cache_write_tokens: Some(BilledTokens::new(300)),
                cache_write_default_ttl_tokens: Some(BilledTokens::new(100)),
                cache_write_extended_ttl_tokens: Some(BilledTokens::new(200)),
                service_tier: Some("standard".into()),
                speed: Some("fast".into()),
                inference_geo: Some("global".into()),
                server_tool_requests: [("web_fetch".to_owned(), 1), ("web_search".to_owned(), 2)]
                    .into(),
                ..Usage::default()
            }
        );
        let json = serde_json::to_value(&usage).expect("serialize");
        assert_eq!(
            json["server_tool_requests"],
            json!({"web_fetch": 1, "web_search": 2})
        );
        assert_eq!(
            serde_json::from_value::<Usage>(json).expect("deserialize"),
            usage
        );
        assert_eq!(
            serde_json::to_value(Usage::default()).expect("serialize"),
            json!({})
        );
    }

    #[test]
    fn a_refusal_keeps_its_details() {
        let reason = StopReason::Refusal {
            category: Some("cyber".into()),
            explanation: Some("Could enable malware.".into()),
        };
        let json = serde_json::to_value(&reason).expect("serialize");
        assert_eq!(
            json,
            json!({"refusal": {"category": "cyber", "explanation": "Could enable malware."}})
        );
        assert_eq!(
            serde_json::from_value::<StopReason>(json).expect("deserialize"),
            reason
        );
    }

    #[test]
    fn only_a_final_answer_ends_the_turn() {
        for (reason, ends) in [
            (StopReason::EndTurn, true),
            (StopReason::StopSequence { sequence: None }, true),
            (
                StopReason::StopSequence {
                    sequence: Some("</answer>".into()),
                },
                true,
            ),
            (StopReason::ToolUse, false),
            (StopReason::MaxOutputTokens, false),
            (StopReason::Pause, false),
            (
                StopReason::Refusal {
                    category: None,
                    explanation: None,
                },
                false,
            ),
            (StopReason::ContentFilter, false),
            (StopReason::ContextWindowExceeded, false),
            (StopReason::Other("end_turn".into()), false),
        ] {
            assert_eq!(reason.ends_turn(), ends, "{reason:?}");
        }
    }

    #[test]
    fn text_metadata_reaches_a_finished_block_and_no_other_kind() {
        let payload = NativePayload {
            provider: "openai".into(),
            value: json!({"phase": "commentary"}),
        };
        let metadata = |index| ProviderEvent::TextMetadata {
            index: at(index),
            payload: payload.clone(),
        };
        let mut accumulator = ResponseAccumulator::new();
        for event in [
            start(0, TextBlock::new("Looking.")),
            stop(0),
            metadata(0),
            start(1, ReasoningBlock::default()),
        ] {
            accumulator.apply(&event).expect("valid event");
        }
        assert_eq!(
            accumulator.apply(&metadata(1)),
            Err(EventSequenceError::DeltaMismatch {
                index: at(1),
                delta: "text_metadata",
                block: "reasoning",
            })
        );
        assert_eq!(
            accumulator.apply(&metadata(2)),
            Err(EventSequenceError::UnknownBlock { index: at(2) })
        );
        let response = accumulator.finish();
        assert_eq!(response.incomplete, [at(1)]);
        assert_eq!(
            response.blocks,
            [
                TextBlock {
                    native: Some(payload),
                    ..TextBlock::new("Looking.")
                }
                .into(),
                ReasoningBlock::default().into(),
            ]
        );
    }

    #[test]
    fn an_interrupted_stream_keeps_what_arrived() {
        let events = full_stream();
        // Cut the stream inside the tool call's arguments.
        let cut = events
            .iter()
            .position(|event| *event == delta(2, args(r#"th": "a.rs"}"#)))
            .expect("fixture has the fragment");
        let mut accumulator = ResponseAccumulator::new();
        for event in &events[..cut] {
            accumulator.apply(event).expect("valid event");
        }
        let decoded = accumulator.snapshot();
        assert!(!decoded.is_complete());
        assert_eq!(decoded.incomplete, [at(1), at(2)]);
        assert_eq!(
            decoded.blocks[1],
            TextBlock {
                text: "See this.".into(),
                citations: vec![citation()],
                ..TextBlock::default()
            }
            .into()
        );
        // The partial arguments are not valid JSON, so the text is kept.
        assert_eq!(
            decoded.blocks[2],
            ToolCallBlock::new("c1", "read", json!(r#"{"pa"#)).into()
        );
        assert_eq!(decoded.stop, None);
    }

    #[test]
    fn empty_argument_fragments_keep_the_initial_arguments() {
        let response = accumulate(&[
            start(0, ToolCallBlock::new("c1", "now", json!({}))),
            delta(0, args("")),
            stop(0),
        ]);
        assert_eq!(
            response.blocks,
            [ToolCallBlock::new("c1", "now", json!({})).into()]
        );
    }

    #[test]
    fn summary_parts_fill_in_order() {
        let response = accumulate(&[
            start(0, ReasoningBlock::default()),
            delta(
                0,
                Delta::ReasoningSummary {
                    part: part(0),
                    text: "One".into(),
                },
            ),
            delta(
                0,
                Delta::ReasoningSummary {
                    part: part(1),
                    text: "Two".into(),
                },
            ),
            delta(
                0,
                Delta::ReasoningSummary {
                    part: part(1),
                    text: "!".into(),
                },
            ),
            delta(
                0,
                Delta::Encrypted {
                    data: "gAAA".into(),
                },
            ),
            stop(0),
        ]);
        assert_eq!(
            response.blocks,
            [ReasoningBlock {
                summary: vec!["One".into(), "Two!".into()],
                encrypted: Some("gAAA".into()),
                ..ReasoningBlock::default()
            }
            .into()]
        );
    }

    #[test]
    fn contract_violations_are_reported() {
        let mut accumulator = ResponseAccumulator::new();
        assert_eq!(
            accumulator.apply(&start(1, ContentBlock::text(""))),
            Err(EventSequenceError::UnexpectedIndex {
                expected: 0,
                found: at(1)
            })
        );
        assert_eq!(
            accumulator.apply(&stop(0)),
            Err(EventSequenceError::UnknownBlock { index: at(0) })
        );
        accumulator
            .apply(&start(0, ContentBlock::text("")))
            .expect("valid start");
        assert_eq!(
            accumulator.apply(&delta(0, args("{}"))),
            Err(EventSequenceError::DeltaMismatch {
                index: at(0),
                delta: "tool_arguments",
                block: "text",
            })
        );
        accumulator.apply(&stop(0)).expect("valid stop");
        assert_eq!(
            accumulator.apply(&delta(0, Delta::Text { text: "x".into() })),
            Err(EventSequenceError::BlockStopped { index: at(0) })
        );
        accumulator
            .apply(&start(1, ReasoningBlock::default()))
            .expect("valid start");
        assert_eq!(
            accumulator.apply(&delta(
                1,
                Delta::ReasoningSummary {
                    part: part(3),
                    text: "x".into()
                }
            )),
            Err(EventSequenceError::SummaryPartOutOfOrder {
                index: at(1),
                expected: 0,
                found: part(3)
            })
        );
        // The failed events left nothing behind.
        let response = accumulator.finish();
        assert_eq!(response.blocks.len(), 2);
        assert_eq!(response.blocks[0], ContentBlock::text(""));
        assert_eq!(response.blocks[1], ReasoningBlock::default().into());
    }

    /// Applies `event`, expecting `error`, and checks the accumulator kept
    /// its state.
    fn rejects(
        accumulator: &mut ResponseAccumulator,
        event: &ProviderEvent,
        error: &EventSequenceError,
    ) {
        let before = accumulator.snapshot();
        assert_eq!(accumulator.apply(event).as_ref(), Err(error), "{event:?}");
        assert_eq!(accumulator.snapshot(), before, "{event:?}");
    }

    fn end_turn() -> ProviderEvent {
        ProviderEvent::Stop {
            reason: StopReason::EndTurn,
        }
    }

    #[test]
    fn stop_before_the_response_starts_is_rejected() {
        let mut accumulator = ResponseAccumulator::new();
        rejects(
            &mut accumulator,
            &end_turn(),
            &EventSequenceError::StopBeforeStart,
        );

        // Finished blocks do not stand in for the start.
        accumulator
            .apply(&start(0, ContentBlock::text("hi")))
            .expect("valid start");
        accumulator.apply(&stop(0)).expect("valid stop");
        rejects(
            &mut accumulator,
            &end_turn(),
            &EventSequenceError::StopBeforeStart,
        );
        assert!(!accumulator.finish().is_complete());
    }

    #[test]
    fn stop_with_open_blocks_is_rejected() {
        let mut accumulator = ResponseAccumulator::new();
        for event in [
            ProviderEvent::ResponseStart {
                response_id: None,
                model: None,
            },
            start(0, ContentBlock::text("")),
            start(1, ToolCallBlock::new("c1", "read", json!({}))),
            start(2, ContentBlock::text("")),
            stop(1),
        ] {
            accumulator.apply(&event).expect("valid event");
        }
        rejects(
            &mut accumulator,
            &end_turn(),
            &EventSequenceError::StopWithOpenBlocks {
                open: vec![at(0), at(2)],
            },
        );
        accumulator.apply(&stop(2)).expect("valid stop");
        rejects(
            &mut accumulator,
            &end_turn(),
            &EventSequenceError::StopWithOpenBlocks { open: vec![at(0)] },
        );
        accumulator.apply(&stop(0)).expect("valid stop");
        accumulator.apply(&end_turn()).expect("valid stop");
        assert!(accumulator.finish().is_complete());
    }

    #[test]
    fn every_event_after_stop_is_rejected() {
        let mut accumulator = ResponseAccumulator::new();
        for event in full_stream() {
            accumulator.apply(&event).expect("valid event");
        }
        let complete = accumulator.snapshot();
        assert!(complete.is_complete());
        let late = [
            ProviderEvent::ResponseStart {
                response_id: Some("msg_2".into()),
                model: None,
            },
            start(5, ContentBlock::text("")),
            delta(1, Delta::Text { text: "x".into() }),
            stop(0),
            ProviderEvent::Usage(Usage {
                output_tokens: Some(BilledTokens::new(99)),
                ..Usage::default()
            }),
            end_turn(),
            ProviderEvent::Passthrough(RawEvent {
                provider: "anthropic".into(),
                event_type: Some("ping".into()),
                data: json!({"type": "ping"}),
            }),
        ];
        for event in &late {
            rejects(
                &mut accumulator,
                event,
                &EventSequenceError::AfterStop {
                    event: event.kind(),
                },
            );
        }
        assert_eq!(accumulator.finish(), complete);
    }

    #[test]
    fn completeness_needs_a_start() {
        let unstarted = DecodedResponse {
            stop: Some(StopReason::EndTurn),
            ..DecodedResponse::default()
        };
        assert!(!unstarted.is_complete());
        let started = DecodedResponse {
            started: true,
            ..unstarted
        };
        assert!(started.is_complete());
    }

    #[test]
    fn event_kinds_match_the_wire_tag() {
        let mut events = full_stream();
        events.push(delta(0, Delta::Text { text: "x".into() }));
        for event in events {
            let value = serde_json::to_value(&event).expect("serialize");
            assert_eq!(value["event"], event.kind());
        }
    }

    #[test]
    fn recorded_raw_event_keeps_its_bytes() {
        let old = r#"{"provider":"azure.r.d","event_type":"extension","data":{"raw":1}}"#;
        let event: RawEvent = serde_json::from_str(old).unwrap();
        assert_eq!(serde_json::to_string(&event).unwrap(), old);
    }

    /// The reported model is typed. Responses journaled while it was a string
    /// still read, and are written back byte for byte.
    #[test]
    fn recorded_responses_keep_their_bytes() {
        for recorded in [
            r#"{"started":true,"response_id":"msg_1","model":"model-a","blocks":[{"type":"reasoning","text":"Look.","signature":"sig","binding":{"provider":"anthropic","model":"model-a"}},{"type":"text","text":"Hi"}],"usage":{"input_tokens":10,"output_tokens":2},"stop":"end_turn"}"#,
            r#"{"started":true,"model":"","usage":{}}"#,
            r#"{"started":true,"model":" Ω:\n\"/7 ","incomplete":[0],"usage":{}}"#,
            r#"{"started":false,"usage":{}}"#,
        ] {
            let response: DecodedResponse =
                serde_json::from_str(recorded).expect("a recorded response loads");
            assert_eq!(
                serde_json::to_string(&response).expect("serialize"),
                recorded
            );
        }
        let recorded = r#"{"event":"response_start","response_id":"msg_1","model":"model-a"}"#;
        let event: ProviderEvent = serde_json::from_str(recorded).expect("a recorded event loads");
        assert_eq!(serde_json::to_string(&event).expect("serialize"), recorded);
    }

    #[test]
    fn events_round_trip() {
        let mut events = full_stream();
        events.push(ProviderEvent::Stop {
            reason: StopReason::StopSequence {
                sequence: Some("END".into()),
            },
        });
        events.push(ProviderEvent::Stop {
            reason: StopReason::Other("model_context_window_exceeded_v2".into()),
        });
        let json = serde_json::to_string(&events).expect("serialize");
        let back: Vec<ProviderEvent> = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, events);

        let decoded = accumulate(&full_stream());
        let json = serde_json::to_string(&decoded).expect("serialize");
        assert_eq!(
            serde_json::from_str::<DecodedResponse>(&json).expect("deserialize"),
            decoded
        );
    }

    #[test]
    fn event_wire_shape_is_stable() {
        assert_eq!(
            serde_json::to_value(delta(0, Delta::Text { text: "a".into() })).expect("serialize"),
            json!({"event": "block_delta", "index": 0, "delta": {"kind": "text", "text": "a"}})
        );
        assert_eq!(
            serde_json::to_value(ProviderEvent::Stop {
                reason: StopReason::EndTurn
            })
            .expect("serialize"),
            json!({"event": "stop", "reason": "end_turn"})
        );
        assert_eq!(
            serde_json::to_value(ProviderEvent::Usage(Usage {
                output_tokens: Some(BilledTokens::new(3)),
                ..Usage::default()
            }))
            .expect("serialize"),
            json!({"event": "usage", "output_tokens": 3})
        );
    }
}
