//! Decode the Anthropic Messages stream into canonical events.
//!
//! Owned by #76: Anthropic: decode the Messages stream into canonical events.
//!
//! A streamed Messages response is a series of Server-Sent Events: one
//! `message_start`, a `content_block_start`, `content_block_delta`s and a
//! `content_block_stop` for each content block, one or more `message_delta`s,
//! and a final `message_stop`, with `ping`s anywhere and an `error` event when
//! the API fails part way. [`StreamDecoder`] turns each event into
//! [`ProviderEvent`]s, and [`StreamDecoder::into_stream`] wraps a response
//! body's byte chunks into a [`ProviderStream`] that keeps the
//! [`ProviderAdapter::stream`](verona_provider::adapter::ProviderAdapter::stream)
//! contract.
//!
//! # Mapping
//!
//! | Anthropic | Canonical |
//! | --- | --- |
//! | `message_start` | [`ResponseStart`](ProviderEvent::ResponseStart), then [`Usage`](ProviderEvent::Usage) if it reports any |
//! | `text` block | [`TextBlock`] |
//! | `thinking` block | [`ReasoningBlock`], bound to `anthropic` |
//! | `redacted_thinking` block | [`OpaqueBlock`], bound to `anthropic` |
//! | `tool_use` block | [`ToolCallBlock`], with its `toolset_name` as the toolset |
//! | `server_tool_use` block | [`ServerToolCallBlock`] |
//! | any `*_tool_result` block with a `tool_use_id` | [`ServerToolResultBlock`] |
//! | a block's `caller` | `None` for `direct`, else a [`ToolCaller`] with the calling tool's type and call id |
//! | `container_upload` and `fallback` blocks | [`OpaqueBlock`] |
//! | `text_delta`, `citations_delta` | [`Delta::Text`], [`Delta::Citation`] |
//! | `thinking_delta`, `signature_delta` | [`Delta::Reasoning`], [`Delta::Signature`] |
//! | `input_json_delta` | [`Delta::ToolArguments`] |
//! | `content_block_stop` | [`BlockStop`](ProviderEvent::BlockStop) |
//! | `message_delta` | [`Usage`](ProviderEvent::Usage); the stop reason is kept for `message_stop` |
//! | `message_stop` | [`Stop`](ProviderEvent::Stop), with a refusal's `stop_details` |
//! | `ping` | nothing |
//! | `error` | a [`ProviderError`], as for an error response (see [Failures](#failures)) |
//! | any other event, block or delta type | [`Passthrough`](ProviderEvent::Passthrough) |
//!
//! Usage keeps the API's meanings: `input_tokens` counts input neither read
//! from nor written to the cache, `cache_read_input_tokens` and
//! `cache_creation_input_tokens` become the cache read and write counts, and
//! `output_tokens_details.thinking_tokens` becomes the reasoning count.
//! `cache_creation` splits the cache writes into the default (five-minute)
//! and extended (one-hour) lifetimes. Each `server_tool_use` count named
//! `<tool>_requests` becomes a server-tool request count for `<tool>`, and
//! `service_tier`, `speed` and `inference_geo` carry over as named. The API
//! reports running totals, which is what [`Usage`] expects.
//!
//! Every stop reason the API documents has a [`StopReason`]: `pause_turn` is
//! [`Pause`](StopReason::Pause), `refusal` is [`Refusal`](StopReason::Refusal),
//! and `model_context_window_exceeded` is
//! [`ContextWindowExceeded`](StopReason::ContextWindowExceeded). A reason the
//! API adds later arrives as [`StopReason::Other`]. A refusal's
//! `stop_details` fill in its category and explanation.
//!
//! # Nothing is lost
//!
//! An event, block or delta of a type the decoder does not know passes
//! through verbatim instead of failing. So does every event of an unknown
//! block, which therefore has no canonical block, and the canonical indices
//! skip it. An event the decoder maps but that carries more than the
//! canonical events can hold, such as the message's `container`, a usage
//! field the decoder does not know, or a `caller` of an unknown shape,
//! yields its canonical events followed by the whole event as a
//! [`Passthrough`](ProviderEvent::Passthrough), or for `message_stop`, the
//! passthrough and then [`Stop`](ProviderEvent::Stop), since nothing may
//! follow `Stop`. Fields that are `null` count as absent.
//!
//! # Failures
//!
//! An `error` event maps with the same table as an error response,
//! described in [`crate::error`]: by its `type`, and for an
//! `invalid_request_error`, by whether its message says the prompt is too
//! long. The event has no HTTP status, so a type the table does not know is
//! [`Server`](ProviderError::Server). Its [`ErrorDetail`] takes its code the
//! same way too, and its request id from the event's own `request_id`
//! ahead of the response headers. A stream that breaks the Messages
//! protocol, such as a delta for a block that never started, fails as a
//! [`malformed_stream`](ProviderError::malformed_stream). A stream that ends
//! before `message_stop` fails as [`Network`](ProviderError::Network).
//!
//! [`StreamDecoder::into_stream`] ends after the first failure. A failure
//! after it has yielded events becomes
//! [`StreamInterrupted`](ProviderError::StreamInterrupted), carrying
//! everything decoded so far.
//!
//! ```
//! use futures::{StreamExt, executor::block_on, stream};
//! use tokio_util::sync::CancellationToken;
//! use verona_content::block::ContentBlock;
//! use verona_provider::error::ProviderError;
//! use verona_provider::event::{ResponseAccumulator, StopReason};
//! use verona_provider_anthropic::stream::StreamDecoder;
//!
//! let body = concat!(
//!     "event: message_start\n",
//!     r#"data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-opus-5-5","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":25,"output_tokens":1}}}"#,
//!     "\n\nevent: content_block_start\n",
//!     r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
//!     "\n\nevent: content_block_delta\n",
//!     r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello!"}}"#,
//!     "\n\nevent: content_block_stop\n",
//!     r#"data: {"type":"content_block_stop","index":0}"#,
//!     "\n\nevent: message_delta\n",
//!     r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":15}}"#,
//!     "\n\nevent: message_stop\n",
//!     r#"data: {"type":"message_stop"}"#,
//!     "\n\n",
//! );
//! let chunks = stream::iter([Ok::<_, ProviderError>(body.as_bytes())]);
//! let events = StreamDecoder::new().into_stream(chunks, CancellationToken::new());
//!
//! let mut accumulator = ResponseAccumulator::new();
//! for event in block_on(events.collect::<Vec<_>>()) {
//!     accumulator.apply(&event?)?;
//! }
//! let response = accumulator.finish();
//! assert!(response.is_complete());
//! assert_eq!(response.blocks, [ContentBlock::text("Hello!")]);
//! assert_eq!(response.stop, Some(StopReason::EndTurn));
//! assert_eq!(response.usage.output_tokens, Some(verona_types::BilledTokens::new(15)));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use futures::stream::Stream;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;
use verona_content::block::{
    Citation, CitationRange, CitationTarget, ContentBlock, NativePayload, OpaqueBlock,
    ProviderBinding, RangeUnit, ReasoningBlock, ServerToolCallBlock, ServerToolResultBlock,
    TextBlock, ToolCallBlock, ToolCaller,
};
use verona_provider::adapter::ProviderStream;
use verona_provider::error::{ErrorDetail, EventSequenceError, ProviderError};
use verona_provider::event::{Delta, ProviderEvent, RawEvent, StopReason, Usage};
use verona_provider::sse::{SseDecoder, SseEvent, decoded_stream};
use verona_types::{
    ANTHROPIC_NAMESPACE, BilledTokens, BlockIndex, ModelId, ProviderRequestId, ServerToolCallId,
};

use crate::error::{AnthropicErrorType, Class, classify, error_code};

/// Decodes the events of one streamed Messages response.
///
/// Feed it each [`SseEvent`] in order with [`decode`](Self::decode), and call
/// [`finish`](Self::finish) when the body ends. Or hand it the body's chunks
/// with [`into_stream`](Self::into_stream), which does both.
///
/// The decoder checks the Messages protocol as it goes: one `message_start`
/// first, each block started once before its deltas and stopped once, and
/// `message_stop` last, after every block it mapped has stopped. A breach is
/// an error, and so is any event after `message_stop` or after an error.
#[derive(Debug, Clone, Default)]
pub struct StreamDecoder {
    /// The request id from the response headers, for errors.
    request_id: Option<ProviderRequestId>,
    phase: Phase,
    /// The blocks started so far, by the API's own index: the wire index,
    /// which counts unknown blocks too and is never a block index.
    blocks: HashMap<u64, Slot>,
    /// The block index of the next mapped block.
    next_index: BlockIndex,
    /// The latest stop reason the API reported.
    stop: Option<StopReason>,
}

/// Where a decoder is in the response.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    /// Before `message_start`.
    #[default]
    Waiting,
    /// After `message_start`.
    Open,
    /// After `message_stop`.
    Finished,
    /// After an error.
    Failed,
}

/// A block the API started.
#[derive(Debug, Clone, Copy)]
struct Slot {
    target: Target,
    stopped: bool,
}

/// What a block's events become.
#[derive(Debug, Clone, Copy)]
enum Target {
    /// A canonical block.
    Block {
        /// Its block index.
        index: BlockIndex,
        /// The deltas it takes.
        accepts: Accepts,
    },
    /// Passthrough events, for a block of an unknown type.
    Raw,
}

/// The deltas a block takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Accepts {
    /// Text and citations.
    Text,
    /// Thinking text and signatures.
    Reasoning,
    /// Input JSON fragments.
    Arguments,
    /// None: the block arrives whole.
    Nothing,
}

impl Accepts {
    const fn block(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Reasoning => "thinking",
            Self::Arguments => "tool use",
            Self::Nothing => "whole",
        }
    }
}

/// The kinds of stream event the decoder knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventKind {
    MessageStart,
    BlockStart,
    BlockDelta,
    BlockStop,
    MessageDelta,
    MessageStop,
    Ping,
    Error,
}

impl EventKind {
    fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "message_start" => Self::MessageStart,
            "content_block_start" => Self::BlockStart,
            "content_block_delta" => Self::BlockDelta,
            "content_block_stop" => Self::BlockStop,
            "message_delta" => Self::MessageDelta,
            "message_stop" => Self::MessageStop,
            "ping" => Self::Ping,
            "error" => Self::Error,
            _ => return None,
        })
    }
}

impl StreamDecoder {
    /// A decoder at the start of a response.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the request id from the response headers, so that errors carry
    /// it. An `error` event's own `request_id` takes precedence when it is
    /// not empty.
    #[must_use]
    pub fn with_request_id(mut self, request_id: Option<ProviderRequestId>) -> Self {
        self.request_id = request_id;
        self
    }

    /// Whether `message_stop` has been decoded, so the response is complete.
    #[must_use]
    #[expect(
        clippy::same_name_method,
        reason = "the SseDecoder impl forwards here, so callers that drive the decoder frame by frame need not import the trait"
    )]
    pub fn is_finished(&self) -> bool {
        self.phase == Phase::Finished
    }

    /// Decode the next event of the stream.
    ///
    /// The type comes from the data's `type` field, or from the SSE event
    /// name when the data has none.
    ///
    /// # Errors
    ///
    /// For an `error` event, the [`ProviderError`] it reports, mapped as
    /// [Failures](self#failures) describes. For an event that breaks the
    /// Messages protocol, or any event after `message_stop` or an earlier
    /// error, a [`ProviderError::malformed_stream`].
    #[expect(
        clippy::same_name_method,
        reason = "the SseDecoder impl forwards here, so callers that drive the decoder frame by frame need not import the trait"
    )]
    pub fn decode(&mut self, event: &SseEvent) -> Result<Vec<ProviderEvent>, ProviderError> {
        let decoded = self.decode_event(event);
        if decoded.is_err() {
            self.phase = Phase::Failed;
        }
        decoded
    }

    /// The stream's body ended.
    ///
    /// # Errors
    ///
    /// [`ProviderError::Network`] unless `message_stop` was decoded, because
    /// the response was cut short.
    #[expect(
        clippy::same_name_method,
        reason = "the SseDecoder impl forwards here, so callers that drive the decoder frame by frame need not import the trait"
    )]
    pub fn finish(&mut self) -> Result<(), ProviderError> {
        let message = match self.phase {
            Phase::Finished => return Ok(()),
            Phase::Waiting => "the stream ended before the message started",
            Phase::Open | Phase::Failed => "the stream ended before the message stopped",
        };
        self.phase = Phase::Failed;
        Err(ProviderError::Network {
            detail: ErrorDetail {
                request_id: self.request_id.clone(),
                ..ErrorDetail::new(message)
            },
            should_retry: None,
        })
    }

    /// Decode a response body into a stream that keeps the
    /// [`ProviderAdapter::stream`](verona_provider::adapter::ProviderAdapter::stream)
    /// contract.
    ///
    /// `chunks` is the body, with transport failures already mapped to
    /// [`ProviderError`]s. The stream yields the decoded events and ends
    /// after the `Stop` event, without reading further, or after its first
    /// error. A failure before any event, whether from `chunks`, from
    /// decoding or from `cancel`, is yielded alone. A failure after events
    /// is yielded as [`ProviderError::StreamInterrupted`] carrying everything
    /// decoded so far, and a body that ends before `message_stop` counts as
    /// such a failure.
    pub fn into_stream<S, B>(self, chunks: S, cancel: CancellationToken) -> ProviderStream
    where
        S: Stream<Item = Result<B, ProviderError>> + Send + 'static,
        B: AsRef<[u8]> + Send + 'static,
    {
        decoded_stream(self, chunks, cancel)
    }

    fn decode_event(&mut self, event: &SseEvent) -> Result<Vec<ProviderEvent>, ProviderError> {
        if matches!(self.phase, Phase::Finished | Phase::Failed) {
            return Err(self.malformed(format_args!(
                "a {} event arrived after the stream ended",
                event.event
            )));
        }
        let parsed = serde_json::from_str::<Value>(&event.data);
        let name = parsed
            .as_ref()
            .ok()
            .and_then(|data| data.get("type"))
            .and_then(Value::as_str)
            .unwrap_or(&event.event);
        let Some(kind) = EventKind::from_name(name) else {
            let data = parsed.unwrap_or_else(|_| Value::String(event.data.clone()));
            return Ok(vec![raw(event, data)]);
        };
        let data = parsed.map_err(|error| {
            self.malformed(format_args!("{} data is not JSON: {error}", event.event))
        })?;
        let mut events = Vec::new();
        let lossless = match kind {
            EventKind::Ping => true,
            EventKind::Error => return Err(self.api_error(&data)),
            EventKind::MessageStart => self.message_start(&data, &mut events)?,
            EventKind::BlockStart => self.block_start(&data, &mut events)?,
            EventKind::BlockDelta => self.block_delta(&data, &mut events)?,
            EventKind::BlockStop => self.block_stop(&data, &mut events)?,
            EventKind::MessageDelta => self.message_delta(&data, &mut events)?,
            EventKind::MessageStop => self.message_stop(&data, &mut events)?,
        };
        if !lossless {
            // Nothing may follow `Stop`, so the event goes before it.
            let at = match events.last() {
                Some(ProviderEvent::Stop { .. }) => events.len() - 1,
                _ => events.len(),
            };
            events.insert(at, raw(event, data));
        }
        Ok(events)
    }

    // Each handler below pushes the canonical events for one stream event and
    // returns whether they hold everything the event carried. When they do
    // not, the caller passes the whole event through as well.

    fn message_start(
        &mut self,
        data: &Value,
        events: &mut Vec<ProviderEvent>,
    ) -> Result<bool, ProviderError> {
        if self.phase != Phase::Waiting {
            return Err(self.malformed("a second message_start arrived"));
        }
        let start: WireMessageStart = self.parse(data, "message_start")?;
        self.phase = Phase::Open;
        let message = start.message;
        events.push(ProviderEvent::ResponseStart {
            response_id: message.id,
            model: message.model.map(ModelId::from),
        });
        let mut lossless = only_known(&start.extra, &["type"])
            && only_known(&message.extra, &["type", "role"])
            && message.content.is_empty();
        if let Some(usage) = message.usage {
            lossless &= push_usage(usage, events);
        }
        lossless &= self.take_stop(
            message.stop_reason,
            message.stop_sequence,
            message.stop_details,
        );
        Ok(lossless)
    }

    fn block_start(
        &mut self,
        data: &Value,
        events: &mut Vec<ProviderEvent>,
    ) -> Result<bool, ProviderError> {
        self.require_open("content_block_start")?;
        let start: WireBlockStart = self.parse(data, "content_block_start")?;
        if self.blocks.contains_key(&start.wire_index) {
            return Err(self.malformed(format_args!("block {} started twice", start.wire_index)));
        }
        let decoded = decode_block(&start.content_block).map_err(|error| {
            self.malformed(format_args!(
                "block {} is not valid: {error}",
                start.wire_index
            ))
        })?;
        let mut lossless = only_known(&start.extra, &["type"]);
        let target = if let Some(decoded) = decoded {
            lossless &= decoded.lossless;
            let index = self.next_index;
            let Some(next) = index.checked_next() else {
                return Err(self.malformed(format_args!(
                    "too many blocks: no block index is left for block {}",
                    start.wire_index
                )));
            };
            self.next_index = next;
            events.push(ProviderEvent::BlockStart {
                index,
                block: decoded.block,
            });
            Target::Block {
                index,
                accepts: decoded.accepts,
            }
        } else {
            // A block of an unknown type passes through, event by event.
            lossless = false;
            Target::Raw
        };
        self.blocks.insert(
            start.wire_index,
            Slot {
                target,
                stopped: false,
            },
        );
        Ok(lossless)
    }

    fn block_delta(
        &mut self,
        data: &Value,
        events: &mut Vec<ProviderEvent>,
    ) -> Result<bool, ProviderError> {
        self.require_open("content_block_delta")?;
        let event: WireBlockDelta = self.parse(data, "content_block_delta")?;
        let Target::Block { index, accepts } =
            self.open_block(event.wire_index, "content_block_delta", false)?
        else {
            return Ok(false);
        };
        let kind = event.delta.get("type").and_then(Value::as_str);
        let wants = match kind {
            Some("text_delta" | "citations_delta") => Accepts::Text,
            Some("thinking_delta" | "signature_delta") => Accepts::Reasoning,
            Some("input_json_delta") => Accepts::Arguments,
            // A delta type the decoder does not know passes through.
            _ => return Ok(false),
        };
        let kind = kind.unwrap_or_default();
        if wants != accepts {
            return Err(self.malformed(format_args!(
                "a {kind} arrived for {} block {}",
                accepts.block(),
                event.wire_index
            )));
        }
        let mut wire: WireDelta = self.parse(&event.delta, kind)?;
        let delta = match kind {
            "text_delta" => wire.text.take().map(|text| Delta::Text { text }),
            "citations_delta" => wire.citation.take().map(|native| Delta::Citation {
                citation: citation(native),
            }),
            "thinking_delta" => wire.thinking.take().map(|text| Delta::Reasoning { text }),
            "signature_delta" => wire
                .signature
                .take()
                .map(|signature| Delta::Signature { signature }),
            _ => wire
                .partial_json
                .take()
                .map(|json| Delta::ToolArguments { json }),
        };
        let Some(delta) = delta else {
            return Err(self.malformed(format_args!(
                "a {kind} for block {} has no content",
                event.wire_index
            )));
        };
        events.push(ProviderEvent::BlockDelta { index, delta });
        Ok(only_known(&event.extra, &["type"]) && wire.is_spent())
    }

    fn block_stop(
        &mut self,
        data: &Value,
        events: &mut Vec<ProviderEvent>,
    ) -> Result<bool, ProviderError> {
        self.require_open("content_block_stop")?;
        let stop: WireBlockStop = self.parse(data, "content_block_stop")?;
        let Target::Block { index, .. } =
            self.open_block(stop.wire_index, "content_block_stop", true)?
        else {
            return Ok(false);
        };
        events.push(ProviderEvent::BlockStop { index });
        Ok(only_known(&stop.extra, &["type"]))
    }

    fn message_delta(
        &mut self,
        data: &Value,
        events: &mut Vec<ProviderEvent>,
    ) -> Result<bool, ProviderError> {
        self.require_open("message_delta")?;
        let event: WireMessageDelta = self.parse(data, "message_delta")?;
        let mut lossless = only_known(&event.extra, &["type"]);
        if let Some(delta) = event.delta {
            lossless &= only_known(&delta.extra, &[]);
            lossless &= self.take_stop(delta.stop_reason, delta.stop_sequence, delta.stop_details);
        }
        if let Some(usage) = event.usage {
            lossless &= push_usage(usage, events);
        }
        Ok(lossless)
    }

    fn message_stop(
        &mut self,
        data: &Value,
        events: &mut Vec<ProviderEvent>,
    ) -> Result<bool, ProviderError> {
        self.require_open("message_stop")?;
        let mut open: Vec<u64> = self
            .blocks
            .iter()
            .filter(|(_, slot)| matches!(slot.target, Target::Block { .. }) && !slot.stopped)
            .map(|(wire_index, _)| *wire_index)
            .collect();
        if !open.is_empty() {
            open.sort_unstable();
            return Err(self.malformed(format_args!(
                "message_stop arrived while blocks {open:?} were open"
            )));
        }
        let Some(reason) = self.stop.clone() else {
            return Err(self.malformed("message_stop arrived without a stop reason"));
        };
        events.push(ProviderEvent::Stop { reason });
        self.phase = Phase::Finished;
        Ok(data
            .as_object()
            .is_some_and(|data| only_known(data, &["type"])))
    }

    /// Record a stop reason, if there is one. Returns whether the reason,
    /// sequence and details fit a [`StopReason`] without loss.
    fn take_stop(
        &mut self,
        reason: Option<String>,
        sequence: Option<String>,
        details: Option<Value>,
    ) -> bool {
        let Some(reason) = reason else {
            return sequence.is_none() && details.is_none();
        };
        let (stop, lossless) = stop(&reason, sequence, details);
        self.stop = Some(stop);
        lossless
    }

    /// Check that `message_start` has arrived.
    fn require_open(&self, event: &str) -> Result<(), ProviderError> {
        if self.phase == Phase::Waiting {
            return Err(self.malformed(format_args!("{event} arrived before message_start")));
        }
        Ok(())
    }

    /// The target of a started block that has not stopped, stopping it if
    /// `stop` is set.
    fn open_block(
        &mut self,
        wire_index: u64,
        event: &str,
        stop: bool,
    ) -> Result<Target, ProviderError> {
        let problem = match self.blocks.get_mut(&wire_index) {
            Some(slot) if !slot.stopped => {
                slot.stopped |= stop;
                return Ok(slot.target);
            }
            Some(_) => "already stopped",
            None => "never started",
        };
        Err(self.malformed(format_args!(
            "{event} arrived for block {wire_index}, which {problem}"
        )))
    }

    fn parse<T: DeserializeOwned>(&self, data: &Value, what: &str) -> Result<T, ProviderError> {
        T::deserialize(data)
            .map_err(|error| self.malformed(format_args!("{what} is not valid: {error}")))
    }

    fn malformed(&self, message: impl fmt::Display) -> ProviderError {
        ProviderError::malformed_stream(
            format!("malformed Anthropic stream: {message}"),
            self.request_id.clone(),
        )
    }

    /// The error an `error` event reports, mapped and detailed as
    /// [`map_status_error`](crate::error::map_status_error) does for an error
    /// response, without a status. A missing message gets a placeholder.
    fn api_error(&self, data: &Value) -> ProviderError {
        let field = |name: &str| data.get("error").and_then(|object| object.get(name));
        let kind = field("type").and_then(Value::as_str);
        let message = field("message")
            .and_then(Value::as_str)
            .unwrap_or("the stream reported an error without a message");
        let class = classify(kind.map(AnthropicErrorType::parse), None, message);
        let request_id = data
            .get("request_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(ProviderRequestId::from)
            .or_else(|| self.request_id.clone());
        let detail = ErrorDetail {
            message: message.to_owned(),
            status: None,
            code: error_code(kind, field("details"), message).map(str::to_owned),
            request_id,
        };
        class.unwrap_or(Class::Server).error(detail, None, None)
    }
}

// jscpd:ignore-start each adapter's decoder forwards SseDecoder to its own methods, #724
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
        self.malformed(error)
    }
}
// jscpd:ignore-end

/// A stream event kept verbatim.
fn raw(event: &SseEvent, data: Value) -> ProviderEvent {
    ProviderEvent::Passthrough(RawEvent {
        provider: ANTHROPIC_NAMESPACE.clone(),
        event_type: Some(event.event.clone()),
        data,
    })
}

/// Whether every non-null field in `extra` is one of `known`.
fn only_known(extra: &Map<String, Value>, known: &[&str]) -> bool {
    extra
        .iter()
        .all(|(key, value)| value.is_null() || known.contains(&key.as_str()))
}

/// Push a [`Usage`] event if `wire` reports any count. Returns whether the
/// counts hold everything `wire` carried.
fn push_usage(wire: WireUsage, events: &mut Vec<ProviderEvent>) -> bool {
    let (usage, lossless) = usage(wire);
    if usage != Usage::default() {
        events.push(ProviderEvent::Usage(usage));
    }
    lossless
}

/// The canonical usage for an API usage object, and whether it holds
/// everything the object carried.
fn usage(wire: WireUsage) -> (Usage, bool) {
    let mut lossless = only_known(&wire.extra, &[]);
    let reasoning_tokens = wire.output_tokens_details.and_then(|details| {
        lossless &= only_known(&details.extra, &[]);
        details.thinking_tokens
    });
    let (default_ttl, extended_ttl) = wire.cache_creation.map_or((None, None), |split| {
        lossless &= only_known(&split.extra, &[]);
        (
            split.ephemeral_5m_input_tokens,
            split.ephemeral_1h_input_tokens,
        )
    });
    let mut server_tool_requests = BTreeMap::new();
    for (key, value) in wire.server_tool_use.unwrap_or_default() {
        if value.is_null() {
            continue;
        }
        // Each count is named `<tool>_requests`, such as
        // `web_search_requests`.
        match (key.strip_suffix("_requests"), value.as_u64()) {
            (Some(tool), Some(requests)) if !tool.is_empty() => {
                server_tool_requests.insert(tool.to_owned(), requests);
            }
            _ => lossless = false,
        }
    }
    let usage = Usage {
        input_tokens: wire.input_tokens.map(BilledTokens::new),
        output_tokens: wire.output_tokens.map(BilledTokens::new),
        cache_read_tokens: wire.cache_read_input_tokens.map(BilledTokens::new),
        cache_write_tokens: wire.cache_creation_input_tokens.map(BilledTokens::new),
        reasoning_tokens: reasoning_tokens.map(BilledTokens::new),
        cache_write_default_ttl_tokens: default_ttl.map(BilledTokens::new),
        cache_write_extended_ttl_tokens: extended_ttl.map(BilledTokens::new),
        server_tool_requests,
        service_tier: wire.service_tier,
        speed: wire.speed,
        inference_geo: wire.inference_geo,
    };
    (usage, lossless)
}

/// The canonical stop reason for an API stop reason.
fn stop_reason(reason: &str, sequence: Option<String>) -> StopReason {
    match reason {
        "end_turn" => StopReason::EndTurn,
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxOutputTokens,
        "stop_sequence" => StopReason::StopSequence { sequence },
        "pause_turn" => StopReason::Pause,
        "refusal" => StopReason::Refusal {
            category: None,
            explanation: None,
        },
        "model_context_window_exceeded" => StopReason::ContextWindowExceeded,
        other => StopReason::Other(other.to_owned()),
    }
}

/// The canonical stop for an API stop reason, sequence and `stop_details`,
/// and whether it holds everything they carried.
fn stop(reason: &str, sequence: Option<String>, details: Option<Value>) -> (StopReason, bool) {
    let mut lossless = sequence.is_none() || reason == "stop_sequence";
    let mut stop = stop_reason(reason, sequence);
    if let Some(details) = details {
        let refusal = WireRefusal::deserialize(&details).ok();
        match (&mut stop, refusal) {
            (
                StopReason::Refusal {
                    category,
                    explanation,
                },
                Some(refusal),
            ) if refusal.kind == "refusal" => {
                lossless &= only_known(&refusal.extra, &[]);
                *category = refusal.category;
                *explanation = refusal.explanation;
            }
            // Details of a kind the decoder does not know, or on a stop
            // that is not a refusal.
            _ => lossless = false,
        }
    }
    (stop, lossless)
}

/// The canonical caller for an API `caller`, and whether it holds
/// everything the API's caller carried. A direct call has no canonical
/// caller.
fn caller(wire: Option<Value>) -> (Option<ToolCaller>, bool) {
    let Some(wire) = wire else {
        return (None, true);
    };
    let Ok(wire) = WireCaller::deserialize(&wire) else {
        return (None, false);
    };
    let lossless = only_known(&wire.extra, &[]);
    match (wire.kind.as_str(), wire.tool_id) {
        ("direct", tool_id) => (None, lossless && tool_id.is_none()),
        (_, Some(call_id)) => (
            Some(ToolCaller {
                tool_type: wire.kind,
                call_id: ServerToolCallId::new(call_id),
            }),
            lossless,
        ),
        // A server-tool caller without the call it came from.
        (_, None) => (None, false),
    }
}

/// A content block the decoder maps.
#[derive(Debug)]
struct DecodedBlock {
    block: ContentBlock,
    accepts: Accepts,
    /// Whether `block` holds everything the API's block carried.
    lossless: bool,
}

/// Map a content block as the API sends it, in `content_block_start` or in
/// a whole message. Returns `None` for a block type the decoder does not
/// know.
fn decode_block(raw: &Value) -> Result<Option<DecodedBlock>, serde_json::Error> {
    let kind = raw.get("type").and_then(Value::as_str).unwrap_or_default();
    let decoded = match kind {
        "text" => {
            let text = WireText::deserialize(raw)?;
            DecodedBlock {
                block: TextBlock {
                    text: text.text,
                    citations: text
                        .citations
                        .unwrap_or_default()
                        .into_iter()
                        .map(citation)
                        .collect(),
                    native: None,
                }
                .into(),
                accepts: Accepts::Text,
                lossless: only_known(&text.extra, &["type"]),
            }
        }
        "thinking" => {
            let thinking = WireThinking::deserialize(raw)?;
            DecodedBlock {
                block: ReasoningBlock {
                    text: thinking.thinking,
                    signature: thinking.signature.filter(|signature| !signature.is_empty()),
                    binding: Some(ProviderBinding::provider(ANTHROPIC_NAMESPACE.clone())),
                    ..ReasoningBlock::default()
                }
                .into(),
                accepts: Accepts::Reasoning,
                lossless: only_known(&thinking.extra, &["type"]),
            }
        }
        "redacted_thinking" => DecodedBlock {
            block: OpaqueBlock {
                provider: ANTHROPIC_NAMESPACE.clone(),
                raw: raw.clone(),
                binding: Some(ProviderBinding::provider(ANTHROPIC_NAMESPACE.clone())),
            }
            .into(),
            accepts: Accepts::Nothing,
            lossless: true,
        },
        "container_upload" | "fallback" => DecodedBlock {
            block: OpaqueBlock::new(ANTHROPIC_NAMESPACE.clone(), raw.clone()).into(),
            accepts: Accepts::Nothing,
            lossless: true,
        },
        "tool_use" => {
            let call = WireToolUse::deserialize(raw)?;
            let (caller, known) = caller(call.caller);
            DecodedBlock {
                lossless: known && only_known(&call.extra, &["type"]),
                block: ToolCallBlock {
                    toolset: call.toolset_name,
                    caller,
                    ..ToolCallBlock::new(call.id, call.name, call.input)
                }
                .into(),
                accepts: Accepts::Arguments,
            }
        }
        "server_tool_use" => {
            let call = WireToolUse::deserialize(raw)?;
            let (caller, known) = caller(call.caller);
            DecodedBlock {
                // Server tools are not toolset members, so a toolset name
                // has nowhere to go.
                lossless: known
                    && call.toolset_name.is_none()
                    && only_known(&call.extra, &["type"]),
                block: ServerToolCallBlock {
                    provider: ANTHROPIC_NAMESPACE.clone(),
                    id: ServerToolCallId::new(call.id),
                    name: call.name.into(),
                    input: call.input,
                    caller,
                }
                .into(),
                accepts: Accepts::Arguments,
            }
        }
        _ if kind.ends_with("_tool_result") && raw.get("tool_use_id").is_some() => {
            let result = WireToolResult::deserialize(raw)?;
            let (caller, known) = caller(result.caller);
            DecodedBlock {
                lossless: known && only_known(&result.extra, &["type"]),
                block: ServerToolResultBlock {
                    provider: ANTHROPIC_NAMESPACE.clone(),
                    call_id: ServerToolCallId::new(result.tool_use_id),
                    result_type: kind.to_owned(),
                    content: result.content,
                    caller,
                }
                .into(),
                accepts: Accepts::Nothing,
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(decoded))
}

/// The canonical citation for an API citation. The API's citation is kept
/// whole as the native payload.
fn citation(native: Value) -> Citation {
    let text = |key: &str| native.get(key).and_then(Value::as_str).map(str::to_owned);
    let number = |key: &str| native.get(key).and_then(Value::as_u64);
    let document = |unit: RangeUnit, start: &str, end: &str| {
        let index = number("document_index").and_then(|index| u32::try_from(index).ok())?;
        let range = number(start)
            .zip(number(end))
            .map(|(start, end)| CitationRange { unit, start, end });
        Some(CitationTarget::Document { index, range })
    };
    let kind = native
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (target, title) = match kind {
        "char_location" => (
            document(RangeUnit::Chars, "start_char_index", "end_char_index"),
            text("document_title"),
        ),
        "page_location" => (
            document(RangeUnit::Pages, "start_page_number", "end_page_number"),
            text("document_title"),
        ),
        "content_block_location" => (
            document(RangeUnit::Blocks, "start_block_index", "end_block_index"),
            text("document_title"),
        ),
        "web_search_result_location" => (
            text("url").map(|url| CitationTarget::Url { url }),
            text("title"),
        ),
        _ => (None, text("title").or_else(|| text("document_title"))),
    };
    Citation {
        target: target.unwrap_or(CitationTarget::Other),
        cited_text: text("cited_text"),
        title,
        native: Some(NativePayload {
            provider: ANTHROPIC_NAMESPACE.clone(),
            value: native,
        }),
    }
}

// Wire shapes for the parts of the stream the decoder maps. Each keeps the
// fields it does not name in `extra`, so the decoder can tell when an event
// carries more than it maps.

/// Fields a wire shape does not name.
type Extra = Map<String, Value>;

#[derive(Debug, Deserialize)]
struct WireMessageStart {
    message: WireMessage,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Debug, Deserialize)]
struct WireMessage {
    id: Option<String>,
    model: Option<String>,
    #[serde(default)]
    content: Vec<Value>,
    stop_reason: Option<String>,
    stop_sequence: Option<String>,
    stop_details: Option<Value>,
    usage: Option<WireUsage>,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Debug, Deserialize)]
struct WireUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_creation: Option<WireCacheCreation>,
    output_tokens_details: Option<WireOutputDetails>,
    server_tool_use: Option<Map<String, Value>>,
    service_tier: Option<String>,
    speed: Option<String>,
    inference_geo: Option<String>,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Debug, Deserialize)]
struct WireCacheCreation {
    ephemeral_5m_input_tokens: Option<u64>,
    ephemeral_1h_input_tokens: Option<u64>,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Debug, Deserialize)]
struct WireOutputDetails {
    thinking_tokens: Option<u64>,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Debug, Deserialize)]
struct WireBlockStart {
    /// The API's index of the block, a wire index.
    #[serde(rename = "index")]
    wire_index: u64,
    content_block: Value,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Debug, Deserialize)]
struct WireBlockDelta {
    /// The API's index of the block, a wire index.
    #[serde(rename = "index")]
    wire_index: u64,
    delta: Value,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Debug, Deserialize)]
struct WireBlockStop {
    /// The API's index of the block, a wire index.
    #[serde(rename = "index")]
    wire_index: u64,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Debug, Deserialize)]
struct WireMessageDelta {
    delta: Option<WireStop>,
    usage: Option<WireUsage>,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Debug, Deserialize)]
struct WireStop {
    stop_reason: Option<String>,
    stop_sequence: Option<String>,
    stop_details: Option<Value>,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Debug, Deserialize)]
struct WireRefusal {
    #[serde(rename = "type")]
    kind: String,
    category: Option<String>,
    explanation: Option<String>,
    #[serde(flatten)]
    extra: Extra,
}

/// Every delta the decoder maps, in one shape. A delta's own field is taken
/// as it is mapped, so anything left over was not.
#[derive(Debug, Deserialize)]
struct WireDelta {
    text: Option<String>,
    citation: Option<Value>,
    thinking: Option<String>,
    signature: Option<String>,
    partial_json: Option<String>,
    #[serde(flatten)]
    extra: Extra,
}

impl WireDelta {
    /// Whether nothing is left but the type.
    fn is_spent(&self) -> bool {
        self.text.is_none()
            && self.citation.is_none()
            && self.thinking.is_none()
            && self.signature.is_none()
            && self.partial_json.is_none()
            && only_known(&self.extra, &["type"])
    }
}

#[derive(Debug, Deserialize)]
struct WireText {
    #[serde(default)]
    text: String,
    citations: Option<Vec<Value>>,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Debug, Deserialize)]
struct WireThinking {
    #[serde(default)]
    thinking: String,
    signature: Option<String>,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Debug, Deserialize)]
struct WireToolUse {
    id: String,
    name: String,
    #[serde(default = "empty_object")]
    input: Value,
    caller: Option<Value>,
    toolset_name: Option<String>,
    #[serde(flatten)]
    extra: Extra,
}

/// A block's `caller`: `{"type": "direct"}`, or a server tool's type and
/// call id.
#[derive(Debug, Deserialize)]
struct WireCaller {
    #[serde(rename = "type")]
    kind: String,
    tool_id: Option<String>,
    #[serde(flatten)]
    extra: Extra,
}

#[derive(Debug, Deserialize)]
struct WireToolResult {
    tool_use_id: String,
    #[serde(default)]
    content: Value,
    caller: Option<Value>,
    #[serde(flatten)]
    extra: Extra,
}

fn empty_object() -> Value {
    Value::Object(Map::new())
}

#[cfg(test)]
mod tests {
    //! The fixtures in `tests/fixtures/stream` are response bodies built from
    //! the event shapes in the live streaming reference. For each
    //! `<name>.sse`:
    //!
    //! - `<name>.json` is the golden decoding: the events, and the error the
    //!   stream ended with, if any. Run the tests with
    //!   `VERONA_UPDATE_STREAM_GOLDENS=1` set to rewrite the goldens, and
    //!   review the diff.
    //! - `<name>.message.json`, when present, is the equivalent non-streaming
    //!   response.
    //!
    //! The `.sse` files end in a single newline, as the repository's hygiene
    //! checks require, so the tests add the blank line that dispatches the
    //! last event.

    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use futures::StreamExt;
    use futures::executor::block_on;
    use futures::stream;
    use serde::Serialize;
    use serde_json::json;
    use verona_provider::error::MALFORMED_STREAM;
    use verona_provider::event::{DecodedResponse, ResponseAccumulator};
    use verona_types::error::ErrorChain;

    use super::*;

    fn fixture_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/stream")
    }

    /// The names of every `.sse` fixture, sorted.
    fn fixture_names() -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(fixture_dir())
            .expect("fixture directory")
            .map(|entry| entry.expect("directory entry").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "sse"))
            .map(|path| {
                path.file_stem()
                    .and_then(|stem| stem.to_str())
                    .expect("UTF-8 file name")
                    .to_owned()
            })
            .collect();
        names.sort();
        assert!(names.len() >= 10, "fixtures went missing: {names:?}");
        names
    }

    /// A fixture's body, ending in the blank line that dispatches its last
    /// event.
    fn body(name: &str) -> Vec<u8> {
        let mut text =
            fs::read_to_string(fixture_dir().join(format!("{name}.sse"))).expect("fixture");
        if !text.ends_with("\n\n") {
            text.push('\n');
        }
        text.into_bytes()
    }

    /// Everything a stream yields: its events, and the error it ended with.
    fn outcome(items: Vec<Result<ProviderEvent, ProviderError>>) -> Outcome {
        let mut events = Vec::new();
        let mut error = None;
        for item in items {
            assert!(error.is_none(), "the stream went on after an error");
            match item {
                Ok(event) => events.push(event),
                Err(failure) => error = Some(failure),
            }
        }
        (events, error)
    }

    type Outcome = (Vec<ProviderEvent>, Option<ProviderError>);

    /// Decode `body` delivered in chunks of `chunk` bytes.
    fn run(body: &[u8], chunk: usize) -> Outcome {
        let chunks: Vec<Result<Vec<u8>, ProviderError>> = body
            .chunks(chunk.max(1))
            .map(|chunk| Ok(chunk.to_vec()))
            .collect();
        let events =
            StreamDecoder::new().into_stream(stream::iter(chunks), CancellationToken::new());
        outcome(block_on(events.collect()))
    }

    fn run_text(body: &str) -> Outcome {
        run(body.as_bytes(), body.len())
    }

    fn accumulate(events: &[ProviderEvent]) -> DecodedResponse {
        let mut accumulator = ResponseAccumulator::new();
        for event in events {
            accumulator.apply(event).expect("a valid event");
        }
        accumulator.finish()
    }

    /// A golden decoding.
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Golden {
        events: Vec<ProviderEvent>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    }

    #[test]
    fn fixtures_decode_to_golden_events() {
        let update = verona_testkit::env::flag("VERONA_UPDATE_STREAM_GOLDENS");
        for name in fixture_names() {
            let body = body(&name);
            let (events, error) = run(&body, body.len());
            let actual = Golden {
                events,
                error: error.as_ref().map(|e| ErrorChain::new(e).to_string()),
            };
            let path = fixture_dir().join(format!("{name}.json"));
            if update {
                let mut json = serde_json::to_string_pretty(&actual).expect("serialize");
                json.push('\n');
                fs::write(&path, json).expect("write golden");
            }
            let golden = fs::read_to_string(&path).unwrap_or_else(|_| {
                panic!("{name} has no golden; run with VERONA_UPDATE_STREAM_GOLDENS=1")
            });
            let expected: Golden = serde_json::from_str(&golden).expect("golden JSON");
            assert_eq!(
                actual, expected,
                "{name}; run with VERONA_UPDATE_STREAM_GOLDENS=1 to rewrite the golden"
            );

            // An interruption carries exactly what was yielded.
            if let Some(ProviderError::StreamInterrupted { decoded, .. }) = &error {
                assert_eq!(**decoded, accumulate(&actual.events), "{name}");
            }

            // However the body is split, the decoding is the same.
            for chunk in [1, 7, 64] {
                let (events, error) = run(&body, chunk);
                assert_eq!(events, actual.events, "{name} in {chunk}-byte chunks");
                assert_eq!(
                    error.as_ref().map(|e| ErrorChain::new(e).to_string()),
                    actual.error,
                    "{name} in {chunk}-byte chunks"
                );
            }
        }
    }

    #[test]
    fn streamed_blocks_match_the_non_streaming_response() {
        let mut compared = 0;
        for name in fixture_names() {
            let path = fixture_dir().join(format!("{name}.message.json"));
            let Ok(message) = fs::read_to_string(&path) else {
                continue;
            };
            let message: Value = serde_json::from_str(&message).expect("message JSON");
            let blocks: Vec<ContentBlock> = message["content"]
                .as_array()
                .expect("content array")
                .iter()
                .filter_map(|block| decode_block(block).expect("a valid block"))
                .map(|decoded| decoded.block)
                .collect();

            let body = body(&name);
            let (events, error) = run(&body, body.len());
            assert!(error.is_none(), "{name}: {error:?}");
            let streamed = accumulate(&events);
            assert!(streamed.is_complete(), "{name}");
            assert_eq!(streamed.blocks, blocks, "{name}");
            assert_eq!(
                streamed.response_id.as_deref(),
                message["id"].as_str(),
                "{name}"
            );
            assert_eq!(
                streamed.model,
                message["model"].as_str().map(ModelId::from),
                "{name}"
            );
            let (stop, _) = stop(
                message["stop_reason"].as_str().expect("stop reason"),
                message["stop_sequence"].as_str().map(str::to_owned),
                Some(message["stop_details"].clone()).filter(|details| !details.is_null()),
            );
            assert_eq!(streamed.stop, Some(stop), "{name}");
            let usage = message.get("usage").map_or_else(Usage::default, |wire| {
                usage(WireUsage::deserialize(wire).expect("usage")).0
            });
            assert_eq!(streamed.usage, usage, "{name}");
            compared += 1;
        }
        assert!(compared >= 8, "only {compared} fixtures have a message");
    }

    #[test]
    fn every_cut_short_body_ends_in_a_typed_interruption() {
        for name in fixture_names() {
            let body = body(&name);
            let (all, _) = run(&body, body.len());
            for cut in 0..body.len() {
                let (events, error) = run(&body[..cut], cut);
                assert!(all.starts_with(&events), "{name} cut at {cut}");
                let error = error.unwrap_or_else(|| panic!("{name} cut at {cut} did not fail"));
                if events.is_empty() {
                    assert!(
                        matches!(error, ProviderError::Network { .. }),
                        "{name} cut at {cut}: {error}"
                    );
                    continue;
                }
                let ProviderError::StreamInterrupted { cause, decoded } = error else {
                    panic!("{name} cut at {cut}: {error}");
                };
                assert!(
                    matches!(*cause, ProviderError::Network { .. }),
                    "{name} cut at {cut}: {cause}"
                );
                assert_eq!(*decoded, accumulate(&events), "{name} cut at {cut}");
                assert!(!decoded.is_complete(), "{name} cut at {cut}");
            }
        }
    }

    #[test]
    fn unknown_events_blocks_and_deltas_pass_through() {
        let body = body("unknown_events");
        let (events, error) = run(&body, body.len());
        assert!(error.is_none(), "{error:?}");
        let passed: Vec<(&str, &Value)> = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::Passthrough(raw) => {
                    assert_eq!(raw.provider, *ANTHROPIC_NAMESPACE);
                    Some((raw.event_type.as_deref().expect("event type"), &raw.data))
                }
                _ => None,
            })
            .collect();
        let names: Vec<&str> = passed.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            names,
            [
                "future_event",
                "content_block_delta",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "telemetry",
            ]
        );
        assert_eq!(passed[1].1["delta"]["type"], "text_annotation_delta");
        assert_eq!(passed[2].1["content_block"]["type"], "mcp_tool_use");
        assert_eq!(*passed[5].1, json!("not JSON at all"));

        let response = accumulate(&events);
        assert!(response.is_complete());
        assert_eq!(response.passthrough.len(), 6);
        // The unknown block has no canonical index, so the text after it is
        // block 2.
        assert_eq!(
            response.blocks,
            [
                ContentBlock::text("Partly"),
                OpaqueBlock::new(
                    "anthropic",
                    json!({
                        "type": "fallback",
                        "from": {"model": "claude-opus-5-5"},
                        "to": {"model": "claude-opus-4-8"},
                        "trigger": {"type": "refusal", "category": "cyber"},
                    })
                )
                .into(),
                ContentBlock::text(" done."),
            ]
        );
    }

    /// The events of a body with one `message_start`, then `events`.
    fn after_start(events: &str) -> Vec<ProviderEvent> {
        let body = format!(
            "event: message_start\n\
             data: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_1\",\"content\":[]}}}}\n\n\
             {events}"
        );
        run_text(&body).0
    }

    fn passthroughs(events: &[ProviderEvent]) -> Vec<&RawEvent> {
        events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::Passthrough(raw) => Some(raw),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn callers_and_toolsets_are_typed() {
        let events = after_start(concat!(
            "event: content_block_start\n",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"screenshot","input":{},"caller":{"type":"code_execution_20260120","tool_id":"srvtoolu_1"},"toolset_name":"computer"}}"#,
            "\n\nevent: content_block_start\n",
            r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"server_tool_use","id":"srvtoolu_2","name":"web_search","input":{},"caller":{"type":"code_execution_20260120","tool_id":"srvtoolu_1"}}}"#,
            "\n\nevent: content_block_start\n",
            r#"data: {"type":"content_block_start","index":2,"content_block":{"type":"web_search_tool_result","tool_use_id":"srvtoolu_2","content":[],"caller":{"type":"code_execution_20260120","tool_id":"srvtoolu_1"}}}"#,
            "\n\n",
        ));
        let caller = ToolCaller {
            tool_type: "code_execution_20260120".into(),
            call_id: "srvtoolu_1".into(),
        };
        let blocks: Vec<&ContentBlock> = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::BlockStart { block, .. } => Some(block),
                _ => None,
            })
            .collect();
        assert_eq!(
            blocks,
            [
                &ToolCallBlock {
                    toolset: Some("computer".into()),
                    caller: Some(caller.clone()),
                    ..ToolCallBlock::new("toolu_1", "screenshot", json!({}))
                }
                .into(),
                &ServerToolCallBlock {
                    provider: ANTHROPIC_NAMESPACE.clone(),
                    id: "srvtoolu_2".into(),
                    name: "web_search".into(),
                    input: json!({}),
                    caller: Some(caller.clone()),
                }
                .into(),
                &ServerToolResultBlock {
                    provider: ANTHROPIC_NAMESPACE.clone(),
                    call_id: "srvtoolu_2".into(),
                    result_type: "web_search_tool_result".into(),
                    content: json!([]),
                    caller: Some(caller),
                }
                .into(),
            ]
        );
        assert!(passthroughs(&events).is_empty(), "{events:?}");
    }

    #[test]
    fn mapped_events_that_carry_more_also_pass_through() {
        // Callers and details of shapes the decoder does not know, a toolset
        // on a server tool, and a usage field it does not map.
        let events = after_start(concat!(
            "event: content_block_start\n",
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"read","input":{},"caller":{"type":"code_execution_20260120"}}}"#,
            "\n\nevent: content_block_start\n",
            r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_2","name":"read","input":{},"caller":{"type":"direct","via":"x"}}}"#,
            "\n\nevent: content_block_start\n",
            r#"data: {"type":"content_block_start","index":2,"content_block":{"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{},"toolset_name":"web"}}"#,
            "\n\nevent: message_delta\n",
            r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_details":{"type":"refusal","category":"cyber"}},"usage":{"output_tokens":1,"server_tool_use":{"web_search_requests":1,"budget":"low"}}}"#,
            "\n\n",
        ));
        let raws = passthroughs(&events);
        assert_eq!(raws.len(), 4, "{events:?}");
        assert_eq!(
            raws[0].data["content_block"]["caller"]["type"],
            "code_execution_20260120"
        );
        assert_eq!(raws[1].data["content_block"]["caller"]["via"], "x");
        assert_eq!(raws[2].data["content_block"]["toolset_name"], "web");
        assert_eq!(raws[3].data["delta"]["stop_details"]["category"], "cyber");
        // The canonical events still carry what they can.
        assert!(events.contains(&ProviderEvent::BlockStart {
            index: BlockIndex::FIRST,
            block: ToolCallBlock::new("toolu_1", "read", json!({})).into(),
        }));
        assert!(events.iter().any(|event| matches!(
            event,
            ProviderEvent::Usage(usage) if usage.server_tool_requests.get("web_search") == Some(&1)
        )));
    }

    #[test]
    fn a_refusal_keeps_its_details() {
        let events = body_events("refusal");
        assert!(passthroughs(&events).is_empty(), "{events:?}");
        assert_eq!(
            events.last(),
            Some(&ProviderEvent::Stop {
                reason: StopReason::Refusal {
                    category: Some("cyber".into()),
                    explanation: Some("The request could enable malware development.".into()),
                },
            })
        );
    }

    #[test]
    fn usage_keeps_billing_details() {
        let response = accumulate(&body_events("web_search"));
        assert_eq!(
            response.usage.server_tool_requests,
            [("web_search".to_owned(), 1)].into()
        );
        let response = accumulate(&body_events("pause_turn"));
        assert_eq!(
            response.usage.server_tool_requests,
            [("web_fetch".to_owned(), 1)].into()
        );
        for name in ["web_search", "pause_turn", "document_citations"] {
            assert!(
                passthroughs(&body_events(name)).is_empty(),
                "{name} passed something through"
            );
        }
    }

    #[test]
    fn a_message_stop_that_carries_more_passes_through_before_the_stop() {
        let body = concat!(
            "event: message_start\n",
            r#"data: {"type":"message_start","message":{"id":"msg_1","content":[]}}"#,
            "\n\nevent: message_delta\n",
            r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            "\n\nevent: message_stop\n",
            r#"data: {"type":"message_stop","trace":{"id":"t1"}}"#,
            "\n\n",
        );
        let (events, error) = run_text(body);
        assert!(error.is_none(), "{error:?}");
        let [
            ..,
            ProviderEvent::Passthrough(raw),
            ProviderEvent::Stop { reason },
        ] = &events[..]
        else {
            panic!("expected a passthrough, then the stop: {events:?}");
        };
        assert_eq!(raw.data["trace"]["id"], "t1");
        assert_eq!(*reason, StopReason::EndTurn);
        assert!(accumulate(&events).is_complete());
    }

    fn body_events(name: &str) -> Vec<ProviderEvent> {
        let body = body(name);
        let (events, error) = run(&body, body.len());
        assert!(error.is_none(), "{name}: {error:?}");
        events
    }

    #[test]
    fn usage_keeps_cache_and_reasoning_counts() {
        let response = accumulate(&body_events("document_citations"));
        assert_eq!(
            response.usage,
            Usage {
                input_tokens: Some(BilledTokens::new(18)),
                output_tokens: Some(BilledTokens::new(64)),
                cache_read_tokens: Some(BilledTokens::new(3400)),
                cache_write_tokens: Some(BilledTokens::new(1200)),
                cache_write_default_ttl_tokens: Some(BilledTokens::new(1200)),
                cache_write_extended_ttl_tokens: Some(BilledTokens::ZERO),
                service_tier: Some("standard".into()),
                ..Usage::default()
            }
        );
        assert_eq!(response.usage.total_input_tokens(), BilledTokens::new(4618));

        let response = accumulate(&body_events("redacted_thinking"));
        assert_eq!(
            response.usage.reasoning_tokens,
            Some(BilledTokens::new(120))
        );
        assert_eq!(response.usage.output_tokens, Some(BilledTokens::new(187)));
    }

    /// A body with no blocks that stops for `reason`.
    fn stopping(reason: &str, sequence: Option<&str>) -> String {
        let delta = json!({
            "type": "message_delta",
            "delta": {"stop_reason": reason, "stop_sequence": sequence},
            "usage": {"output_tokens": 1},
        });
        format!(
            "event: message_start\n\
             data: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_1\",\"content\":[]}}}}\n\n\
             event: message_delta\ndata: {delta}\n\n\
             event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
        )
    }

    #[test]
    fn every_stop_reason_is_captured() {
        let cases = [
            ("end_turn", None, StopReason::EndTurn),
            ("tool_use", None, StopReason::ToolUse),
            ("max_tokens", None, StopReason::MaxOutputTokens),
            (
                "stop_sequence",
                Some("END"),
                StopReason::StopSequence {
                    sequence: Some("END".into()),
                },
            ),
            ("pause_turn", None, StopReason::Pause),
            (
                "refusal",
                None,
                StopReason::Refusal {
                    category: None,
                    explanation: None,
                },
            ),
            (
                "model_context_window_exceeded",
                None,
                StopReason::ContextWindowExceeded,
            ),
            (
                "a_future_reason",
                None,
                StopReason::Other("a_future_reason".into()),
            ),
        ];
        for (reason, sequence, expected) in cases {
            let (events, error) = run_text(&stopping(reason, sequence));
            assert!(error.is_none(), "{reason}: {error:?}");
            assert_eq!(
                events.last(),
                Some(&ProviderEvent::Stop { reason: expected }),
                "{reason}"
            );
            // Nothing was lost, so nothing passed through.
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, ProviderEvent::Passthrough(_))),
                "{reason}"
            );
        }
    }

    const STARTED: &str = concat!(
        "event: message_start\n",
        r#"data: {"type":"message_start","message":{"id":"msg_1","content":[]}}"#,
        "\n\nevent: content_block_start\n",
        r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        "\n\nevent: content_block_delta\n",
        r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}"#,
        "\n\n",
    );

    /// Checks the variant of an error.
    type Expect = fn(&ProviderError) -> bool;

    #[test]
    fn an_error_event_maps_by_its_type() {
        let cases: [(&str, &str, Expect); 14] = [
            ("overloaded_error", "nope", |e| {
                matches!(e, ProviderError::Overloaded { .. })
            }),
            ("rate_limit_error", "nope", |e| {
                matches!(e, ProviderError::RateLimited { .. })
            }),
            ("authentication_error", "nope", |e| {
                matches!(e, ProviderError::Auth(_))
            }),
            ("permission_error", "nope", |e| {
                matches!(e, ProviderError::Auth(_))
            }),
            ("billing_error", "nope", |e| {
                matches!(e, ProviderError::Auth(_))
            }),
            ("invalid_request_error", "nope", |e| {
                matches!(e, ProviderError::InvalidRequest(_))
            }),
            (
                "invalid_request_error",
                "Prompt is too long: 1000001 tokens > 1000000 maximum",
                |e| matches!(e, ProviderError::ContextTooLong(_)),
            ),
            ("not_found_error", "nope", |e| {
                matches!(e, ProviderError::InvalidRequest(_))
            }),
            ("request_too_large", "nope", |e| {
                matches!(e, ProviderError::InvalidRequest(_))
            }),
            ("conflict_error", "nope", |e| {
                matches!(e, ProviderError::Server { .. })
            }),
            ("api_error", "nope", |e| {
                matches!(e, ProviderError::Server { .. })
            }),
            ("timeout_error", "nope", |e| {
                matches!(e, ProviderError::Server { .. })
            }),
            ("a_future_error", "nope", |e| {
                matches!(e, ProviderError::Server { .. })
            }),
            // Without a status, an unknown type is a server error even when
            // the message mentions the prompt's length.
            ("a_future_error", "prompt is too long", |e| {
                matches!(e, ProviderError::Server { .. })
            }),
        ];
        for (kind, message, expected) in cases {
            let event = format!(
                "event: error\ndata: {}\n\n",
                json!({"type": "error", "error": {"type": kind, "message": message}})
            );

            // Before any event, the error comes alone.
            let (events, error) = run_text(&event);
            assert!(events.is_empty(), "{kind}");
            let error = error.expect("an error");
            assert!(expected(&error), "{kind}: {error:?}");
            let detail = error.detail().expect("a detail");
            assert_eq!(detail.message, message);
            assert_eq!(detail.code.as_deref(), Some(kind));
            assert_eq!(detail.status, None);

            // After events, it interrupts them.
            let (events, error) = run_text(&format!("{STARTED}{event}"));
            assert_eq!(events.len(), 3, "{kind}");
            let Some(ProviderError::StreamInterrupted { cause, decoded }) = error else {
                panic!("{kind}: {error:?}");
            };
            assert!(expected(&cause), "{kind}: {cause:?}");
            assert_eq!(decoded.blocks, [ContentBlock::text("Hi")]);
            assert_eq!(decoded.incomplete, [BlockIndex::FIRST]);
        }
    }

    #[test]
    fn a_block_past_the_last_block_index_is_malformed() {
        let mut decoder = StreamDecoder::new();
        decoder.decode(&message_start()).expect("a valid start");
        decoder.next_index = BlockIndex::new(u32::MAX - 1);
        let text = json!({"type": "text", "text": ""});
        assert_eq!(
            decoder
                .decode(&block_start(0, &text))
                .expect("a valid block"),
            [ProviderEvent::BlockStart {
                index: BlockIndex::new(u32::MAX - 1),
                block: ContentBlock::text(""),
            }]
        );
        let error = decoder
            .decode(&block_start(1, &text))
            .expect_err("no block index is left");
        let detail = error.detail().expect("a detail");
        assert_eq!(detail.code.as_deref(), Some(MALFORMED_STREAM));
        assert!(detail.message.contains("too many blocks"), "{detail:?}");
    }

    #[test]
    fn an_error_event_without_a_message_or_type_still_fails() {
        let error = run_text("event: error\ndata: {\"type\":\"error\"}\n\n")
            .1
            .expect("an error");
        assert!(matches!(error, ProviderError::Server { .. }), "{error:?}");
        let detail = error.detail().expect("a detail");
        assert_eq!(
            detail.message,
            "the stream reported an error without a message"
        );
        assert_eq!(detail.code, None);
    }

    #[test]
    fn errors_carry_the_request_id() {
        let error_event = concat!(
            "event: error\n",
            r#"data: {"type":"error","error":{"type":"api_error","message":"boom"},"request_id":"req_event"}"#,
            "\n\n",
        );
        let decode = |body: &str| {
            let chunks = stream::iter([Ok::<_, ProviderError>(body.as_bytes().to_vec())]);
            let events = StreamDecoder::new()
                .with_request_id(Some("req_header".into()))
                .into_stream(chunks, CancellationToken::new());
            outcome(block_on(events.collect())).1.expect("an error")
        };
        // The event's own id wins over the header's.
        let error = decode(error_event);
        assert_eq!(
            error.detail().and_then(|d| d.request_id.as_ref()),
            Some(&"req_event".into())
        );
        // An empty id in the event falls back to the header's.
        let error = decode(concat!(
            "event: error\n",
            r#"data: {"type":"error","error":{"type":"api_error","message":"boom"},"request_id":""}"#,
            "\n\n",
        ));
        assert_eq!(
            error.detail().and_then(|d| d.request_id.as_ref()),
            Some(&"req_header".into())
        );
        // A cut-short body reports the header's id.
        let error = decode(STARTED);
        assert_eq!(
            error.detail().and_then(|d| d.request_id.as_ref()),
            Some(&"req_header".into())
        );
    }

    #[test]
    fn a_transport_failure_interrupts_and_ends_the_stream() {
        let failure = ProviderError::Network {
            detail: ErrorDetail::new("connection reset"),
            should_retry: None,
        };
        let chunks = stream::iter([
            Ok(STARTED.as_bytes().to_vec()),
            Err(failure.clone()),
            Ok(b"event: ping\ndata: {\"type\":\"ping\"}\n\n".to_vec()),
        ]);
        let events = StreamDecoder::new().into_stream(chunks, CancellationToken::new());
        let (events, error) = outcome(block_on(events.collect()));
        assert_eq!(events.len(), 3);
        let Some(ProviderError::StreamInterrupted { cause, decoded }) = error else {
            panic!("{error:?}");
        };
        assert_eq!(*cause, failure);
        assert_eq!(*decoded, accumulate(&events));
        assert!(decoded.started);

        // A failure before any event comes alone.
        let chunks = stream::iter([Err::<Vec<u8>, _>(failure.clone())]);
        let events = StreamDecoder::new().into_stream(chunks, CancellationToken::new());
        assert_eq!(outcome(block_on(events.collect())), (vec![], Some(failure)));
    }

    #[test]
    fn the_stream_stops_reading_after_message_stop() {
        let failure = ProviderError::Network {
            detail: ErrorDetail::new("read past the end"),
            should_retry: None,
        };
        let chunks = stream::iter([Ok(body("text")), Err(failure)]);
        let events = StreamDecoder::new().into_stream(chunks, CancellationToken::new());
        let (events, error) = outcome(block_on(events.collect()));
        assert!(error.is_none(), "{error:?}");
        assert!(matches!(events.last(), Some(ProviderEvent::Stop { .. })));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test joins the thread that cancels"
    )]
    fn cancelling_stops_the_stream() {
        // Cancelled before anything arrives: the error comes alone.
        let cancel = CancellationToken::new();
        cancel.cancel();
        let chunks = stream::iter([Ok(body("text"))]);
        let events = StreamDecoder::new().into_stream(chunks, cancel);
        assert_eq!(
            outcome(block_on(events.collect())),
            (vec![], Some(ProviderError::Cancelled))
        );

        // Cancelled while waiting for more: what arrived is kept.
        let cancel = CancellationToken::new();
        let chunks = stream::iter([Ok(STARTED.as_bytes().to_vec())]).chain(stream::pending());
        let events = StreamDecoder::new().into_stream(chunks, cancel.clone());
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            cancel.cancel();
        });
        let (events, error) = outcome(block_on(events.collect()));
        canceller.join().expect("canceller");
        assert_eq!(events.len(), 3);
        let Some(ProviderError::StreamInterrupted { cause, decoded }) = error else {
            panic!("{error:?}");
        };
        assert_eq!(*cause, ProviderError::Cancelled);
        assert_eq!(decoded.blocks, [ContentBlock::text("Hi")]);
        assert!(!decoded.is_complete());
    }

    fn sse(event: &str, data: &Value) -> SseEvent {
        SseEvent {
            event: event.to_owned(),
            data: data.to_string(),
            id: String::new(),
        }
    }

    fn message_start() -> SseEvent {
        sse(
            "message_start",
            &json!({"type": "message_start", "message": {"id": "msg_1", "content": []}}),
        )
    }

    fn block_start(wire_index: u64, block: &Value) -> SseEvent {
        sse(
            "content_block_start",
            &json!({"type": "content_block_start", "index": wire_index, "content_block": block}),
        )
    }

    fn block_delta(wire_index: u64, delta: &Value) -> SseEvent {
        sse(
            "content_block_delta",
            &json!({"type": "content_block_delta", "index": wire_index, "delta": delta}),
        )
    }

    fn block_stop(wire_index: u64) -> SseEvent {
        sse(
            "content_block_stop",
            &json!({"type": "content_block_stop", "index": wire_index}),
        )
    }

    fn message_delta(reason: &str) -> SseEvent {
        sse(
            "message_delta",
            &json!({"type": "message_delta", "delta": {"stop_reason": reason}}),
        )
    }

    fn message_stop() -> SseEvent {
        sse("message_stop", &json!({"type": "message_stop"}))
    }

    fn text_delta(text: &str) -> Value {
        json!({"type": "text_delta", "text": text})
    }

    fn assert_malformed(error: &ProviderError, needle: &str) {
        let ProviderError::Server { detail, .. } = error else {
            panic!("expected a malformed stream, got {error:?}");
        };
        assert_eq!(detail.code.as_deref(), Some(MALFORMED_STREAM), "{detail}");
        assert!(detail.message.contains(needle), "{detail}");
    }

    /// Streams that break the protocol: a name, the events, and a phrase the
    /// error message contains.
    fn breaches() -> Vec<(&'static str, Vec<SseEvent>, &'static str)> {
        let text = json!({"type": "text", "text": ""});
        let tool = json!({"type": "tool_use", "id": "t1", "name": "read", "input": {}});
        vec![
            (
                "delta before start",
                vec![block_delta(0, &text_delta("x"))],
                "before message_start",
            ),
            (
                "second start",
                vec![message_start(), message_start()],
                "second message_start",
            ),
            (
                "delta for a block that never started",
                vec![message_start(), block_delta(3, &text_delta("x"))],
                "which never started",
            ),
            (
                "block started twice",
                vec![
                    message_start(),
                    block_start(0, &text),
                    block_start(0, &text),
                ],
                "started twice",
            ),
            (
                "delta after the block stopped",
                vec![
                    message_start(),
                    block_start(0, &text),
                    block_stop(0),
                    block_delta(0, &text_delta("x")),
                ],
                "already stopped",
            ),
            (
                "text for a tool call",
                vec![
                    message_start(),
                    block_start(0, &tool),
                    block_delta(0, &text_delta("x")),
                ],
                "text_delta arrived for tool use block 0",
            ),
            (
                "delta without its field",
                vec![
                    message_start(),
                    block_start(0, &text),
                    block_delta(0, &json!({"type": "text_delta"})),
                ],
                "has no content",
            ),
            (
                "block of a known type without its fields",
                vec![
                    message_start(),
                    block_start(0, &json!({"type": "tool_use"})),
                ],
                "block 0 is not valid",
            ),
            (
                "stop with an open block",
                vec![
                    message_start(),
                    block_start(0, &text),
                    message_delta("end_turn"),
                    message_stop(),
                ],
                "were open",
            ),
            (
                "stop without a reason",
                vec![message_start(), message_stop()],
                "without a stop reason",
            ),
            (
                "event after the stop",
                vec![
                    message_start(),
                    message_delta("end_turn"),
                    message_stop(),
                    block_start(0, &text),
                ],
                "after the stream ended",
            ),
            (
                "known event that is not JSON",
                vec![SseEvent {
                    event: "message_start".into(),
                    data: "{not json".into(),
                    id: String::new(),
                }],
                "message_start data is not JSON",
            ),
        ]
    }

    #[test]
    fn protocol_breaches_are_malformed_streams() {
        for (name, events, needle) in breaches() {
            let mut decoder = StreamDecoder::new();
            let (last, before) = events.split_last().expect("events");
            for event in before {
                decoder
                    .decode(event)
                    .unwrap_or_else(|e| panic!("{name}: {e}"));
            }
            let error = decoder.decode(last).expect_err(name);
            assert_malformed(&error, needle);
            // A failed decoder accepts nothing more.
            let again = decoder.decode(&message_stop()).expect_err(name);
            assert_malformed(&again, "after the stream ended");
            assert!(decoder.finish().is_err(), "{name}");
        }
    }

    #[test]
    fn finish_reports_a_cut_short_body() {
        let mut decoder = StreamDecoder::new();
        let error = decoder.finish().expect_err("nothing arrived");
        assert_eq!(
            error,
            ProviderError::Network {
                detail: ErrorDetail::new("the stream ended before the message started"),
                should_retry: None
            }
        );

        let mut decoder = StreamDecoder::new();
        decoder.decode(&message_start()).expect("start");
        assert!(!decoder.is_finished());
        assert!(matches!(
            decoder.finish(),
            Err(ProviderError::Network { .. })
        ));

        let mut decoder = StreamDecoder::new();
        for event in [message_start(), message_delta("end_turn"), message_stop()] {
            decoder.decode(&event).expect("valid event");
        }
        assert!(decoder.is_finished());
        assert_eq!(decoder.finish(), Ok(()));
    }

    #[test]
    fn citations_map_to_canonical_targets() {
        let cases = [
            (
                json!({"type": "char_location", "cited_text": "a", "document_index": 0,
                       "document_title": "Doc", "start_char_index": 4, "end_char_index": 9}),
                CitationTarget::Document {
                    index: 0,
                    range: Some(CitationRange {
                        unit: RangeUnit::Chars,
                        start: 4,
                        end: 9,
                    }),
                },
                Some("Doc"),
            ),
            (
                json!({"type": "page_location", "cited_text": "a", "document_index": 2,
                       "start_page_number": 1, "end_page_number": 3}),
                CitationTarget::Document {
                    index: 2,
                    range: Some(CitationRange {
                        unit: RangeUnit::Pages,
                        start: 1,
                        end: 3,
                    }),
                },
                None,
            ),
            (
                json!({"type": "content_block_location", "cited_text": "a", "document_index": 1,
                       "start_block_index": 0, "end_block_index": 2}),
                CitationTarget::Document {
                    index: 1,
                    range: Some(CitationRange {
                        unit: RangeUnit::Blocks,
                        start: 0,
                        end: 2,
                    }),
                },
                None,
            ),
            (
                json!({"type": "web_search_result_location", "cited_text": "a",
                       "url": "https://example.com/", "title": "Example", "encrypted_index": "Eo8B"}),
                CitationTarget::Url {
                    url: "https://example.com/".into(),
                },
                Some("Example"),
            ),
            (
                json!({"type": "search_result_location", "cited_text": "a", "source": "kb://1",
                       "title": "KB", "search_result_index": 0, "start_block_index": 0,
                       "end_block_index": 1}),
                CitationTarget::Other,
                Some("KB"),
            ),
            (
                json!({"type": "char_location", "cited_text": "a"}),
                CitationTarget::Other,
                None,
            ),
            (
                json!({"type": "hologram_location", "cited_text": "a"}),
                CitationTarget::Other,
                None,
            ),
        ];
        for (native, target, title) in cases {
            let mapped = citation(native.clone());
            assert_eq!(mapped.target, target, "{native}");
            assert_eq!(mapped.title.as_deref(), title, "{native}");
            assert_eq!(mapped.cited_text.as_deref(), Some("a"), "{native}");
            assert_eq!(
                mapped.native,
                Some(NativePayload {
                    provider: "anthropic".into(),
                    value: native,
                })
            );
        }
    }

    #[test]
    fn thinking_is_bound_to_anthropic() {
        let response = accumulate(&body_events("redacted_thinking"));
        assert_eq!(
            response.blocks[0],
            ReasoningBlock {
                signature: Some("EuYBCkQYAiJAgCs1le6".into()),
                binding: Some(ProviderBinding::provider("anthropic")),
                ..ReasoningBlock::default()
            }
            .into()
        );
        assert!(response.blocks[1].is_provider_bound());
        assert!(!response.blocks[2].is_provider_bound());
    }
}
