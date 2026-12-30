//! A scripted model provider: a deterministic fake for tests.
//!
//! Owned by #90: Scripted model provider.
//!
//! [`ScriptedProvider`] is a [`ProviderAdapter`] that answers each request
//! with the next [`Turn`] of a [`Script`] instead of calling a model. A turn
//! lists what the model "says": text, reasoning, tool calls, whole blocks,
//! usage reports, delays, a stop reason, or a failure before or during the
//! stream. The provider turns that into [`ProviderEvent`]s that follow the
//! event contract, splitting text and tool arguments into deltas by a fixed
//! [`Chunking`], so the same script always yields the same events.
//!
//! A turn can also carry [`Matcher`]s: expectations about the request it
//! answers, such as that the request holds the result of a given tool call.
//! A request that fails one gets a non-retryable error, and the failure is
//! kept for [`ScriptedProvider::assert_finished`].
//!
//! Every lowered request the provider is asked to stream is recorded, for
//! assertions.
//!
//! Lowering is real but trivial: the body is the [`CanonicalRequest`] as
//! JSON, and the source map points at each system block, tool and item in
//! it. So [`ScriptedProvider::canonical_requests`] gives back exactly what the
//! caller asked for.
//!
//! # Example
//!
//! A two-step tool exchange: the model calls a tool, then answers once it has
//! the result.
//!
//! ```
//! use serde_json::json;
//! use tokio_util::sync::CancellationToken;
//! use verona_content::block::{ContentBlock, ToolCallBlock, ToolResultBlock};
//! use verona_content::item::{Item, Role};
//! use verona_provider::adapter::{Credentials, ProviderAdapter};
//! use verona_provider::event::StopReason;
//! use verona_provider::request::{CanonicalRequest, RequestItem, ToolDefinition};
//! use verona_testkit::scripted::{Matcher, Script, ScriptedProvider, Turn, collect};
//!
//! let provider = ScriptedProvider::new(
//!     Script::new()
//!         .turn(
//!             Turn::new()
//!                 .text("Let me look.")
//!                 .tool_call("call_1", "read", json!({"path": "a.txt"})),
//!         )
//!         .turn(
//!             Turn::new()
//!                 .expect(Matcher::tool_result("call_1"))
//!                 .text("It says hello."),
//!         ),
//! );
//!
//! let mut request = CanonicalRequest::new("scripted-model");
//! request.preamble.tools.push(ToolDefinition::function(
//!     "tool-read",
//!     "read",
//!     "Read a file.",
//!     json!({"type": "object"}),
//! ));
//! request.items.push(RequestItem::new("e1", Item::text(Role::User, "What is in a.txt?")));
//!
//! # futures::executor::block_on(async {
//! // Step one: the model asks for the file.
//! let lowered = provider.lower(&request)?;
//! let first = collect(provider.stream(lowered, Credentials::None, CancellationToken::new())).await?;
//! assert_eq!(first.stop, Some(StopReason::ToolUse));
//! assert_eq!(
//!     first.blocks[1],
//!     ContentBlock::from(ToolCallBlock::new("call_1", "read", json!({"path": "a.txt"})))
//! );
//!
//! // Step two: send the call and its result back.
//! request.items.push(RequestItem::new("e2", Item::assistant(first.blocks)));
//! request.items.push(RequestItem::new(
//!     "e3",
//!     Item::user(vec![ToolResultBlock::new("call_1", vec![ContentBlock::text("hello")]).into()]),
//! ));
//! let lowered = provider.lower(&request)?;
//! let second = collect(provider.stream(lowered, Credentials::None, CancellationToken::new())).await?;
//! assert_eq!(second.blocks, [ContentBlock::text("It says hello.")]);
//! assert_eq!(second.stop, Some(StopReason::EndTurn));
//!
//! // Both requests were recorded, and the script was used up as written.
//! assert_eq!(provider.canonical_requests(), [
//!     { let mut first = request.clone(); first.items.truncate(1); first },
//!     request,
//! ]);
//! provider.assert_finished();
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! # })?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::collections::VecDeque;
use std::fmt;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures::StreamExt;
use futures::stream;
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;
use verona_content::block::{ContentBlock, ReasoningBlock, TextBlock, ToolCallBlock};
use verona_content::item::Role;
use verona_provider::adapter::{
    AdapterInfo, Capabilities, Credentials, LoweredRequest, ProviderAdapter, ProviderStream,
    SourceMap, WireDialect,
};
use verona_provider::error::{ErrorDetail, LowerError, ProviderError};
use verona_provider::event::{
    DecodedResponse, Delta, ProviderEvent, ResponseAccumulator, StopReason, Usage,
};
use verona_provider::request::CanonicalRequest;
use verona_types::{BilledTokens, BlockIndex, ModelId, SummaryPartIndex, ToolCallId};

/// The adapter id a [`ScriptedProvider`] reports by default.
pub const ADAPTER_ID: &str = "scripted";

/// The error code on errors the provider returns when a request breaks the
/// script: no turn was left, or a [`Matcher`] failed.
pub const SCRIPT_ERROR_CODE: &str = "script_mismatch";

/// How text, reasoning and tool arguments are split into deltas.
///
/// Chunking counts Unicode scalar values, so it never splits a character.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Chunking {
    /// One delta per string.
    Whole,
    /// Deltas of at most this many characters each.
    Chars(NonZeroUsize),
}

impl Chunking {
    /// Deltas of at most `size` characters, or whole strings when `size` is
    /// zero.
    #[must_use]
    pub const fn chars(size: usize) -> Self {
        match NonZeroUsize::new(size) {
            Some(size) => Self::Chars(size),
            None => Self::Whole,
        }
    }

    /// Split `text` into deltas. Empty text yields none.
    #[must_use]
    pub fn split(self, text: &str) -> Vec<String> {
        if text.is_empty() {
            return Vec::new();
        }
        let Self::Chars(size) = self else {
            return vec![text.to_owned()];
        };
        let mut chunks = Vec::new();
        let mut current = String::new();
        let mut count = 0;
        for character in text.chars() {
            current.push(character);
            count += 1;
            if count == size.get() {
                chunks.push(std::mem::take(&mut current));
                count = 0;
            }
        }
        if !current.is_empty() {
            chunks.push(current);
        }
        chunks
    }
}

impl Default for Chunking {
    /// Eight characters per delta: small enough that most scripted strings
    /// arrive in several pieces.
    fn default() -> Self {
        Self::chars(8)
    }
}

/// An expectation about the request a [`Turn`] answers.
///
/// Matchers see the request as a [`CanonicalRequest`], decoded from the
/// lowered body.
///
/// ```
/// use verona_content::item::{Item, Role};
/// use verona_provider::request::{CanonicalRequest, RequestItem};
/// use verona_testkit::scripted::Matcher;
///
/// let mut request = CanonicalRequest::new("m");
/// request.items.push(RequestItem::new("e1", Item::text(Role::User, "Fix the bug.")));
/// assert!(Matcher::contains_text("the bug").matches(&request));
/// assert!(Matcher::last_role(Role::User).matches(&request));
/// assert!(!Matcher::tool_result("call_1").matches(&request));
/// assert_eq!(Matcher::item_count(1).description(), "the request has 1 items");
/// ```
#[derive(Clone)]
pub struct Matcher {
    description: String,
    check: Arc<dyn Fn(&CanonicalRequest) -> bool + Send + Sync>,
}

impl Matcher {
    /// A matcher that runs `check`. `description` says what it expects, for
    /// failure messages.
    #[must_use]
    pub fn new(
        description: impl Into<String>,
        check: impl Fn(&CanonicalRequest) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            description: description.into(),
            check: Arc::new(check),
        }
    }

    /// Some item holds a result for the tool call `call_id`.
    #[must_use]
    pub fn tool_result(call_id: impl Into<ToolCallId>) -> Self {
        let call_id = call_id.into();
        Self::new(
            format!(
                "the request holds a result for tool call {:?}",
                call_id.as_str()
            ),
            move |request| {
                request
                    .items
                    .iter()
                    .flat_map(|item| item.item.tool_results())
                    .any(|result| result.call_id == call_id)
            },
        )
    }

    /// Some text block in an item, or in a tool result's content, contains
    /// `needle`.
    #[must_use]
    pub fn contains_text(needle: impl Into<String>) -> Self {
        let needle = needle.into();
        Self::new(
            format!("the request contains the text {needle:?}"),
            move |request| {
                request
                    .items
                    .iter()
                    .flat_map(|item| &item.item.content)
                    .any(|block| block_contains(block, &needle))
            },
        )
    }

    /// The last item has the given role.
    #[must_use]
    pub fn last_role(role: Role) -> Self {
        Self::new(format!("the last item is a {role} item"), move |request| {
            request
                .items
                .last()
                .is_some_and(|item| item.item.role == role)
        })
    }

    /// The request has exactly `count` items.
    #[must_use]
    pub fn item_count(count: usize) -> Self {
        Self::new(format!("the request has {count} items"), move |request| {
            request.items.len() == count
        })
    }

    /// The request declares a tool named `name`.
    #[must_use]
    pub fn declares_tool(name: impl Into<String>) -> Self {
        let name = name.into();
        Self::new(
            format!("the request declares the tool {name:?}"),
            move |request| {
                request
                    .preamble
                    .tools
                    .iter()
                    .any(|tool| tool.spec.name() == name)
            },
        )
    }

    /// The request is for the model `model`.
    #[must_use]
    pub fn model(model: impl Into<ModelId>) -> Self {
        let model = model.into();
        Self::new(
            format!("the request is for model {:?}", model.as_str()),
            move |request| request.model == model,
        )
    }

    /// What this matcher expects.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// Whether `request` meets the expectation.
    #[must_use]
    pub fn matches(&self, request: &CanonicalRequest) -> bool {
        (self.check)(request)
    }
}

impl fmt::Debug for Matcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Matcher").field(&self.description).finish()
    }
}

fn block_contains(block: &ContentBlock, needle: &str) -> bool {
    match block {
        ContentBlock::Text(text) => text.text.contains(needle),
        ContentBlock::ToolResult(result) => result
            .content
            .iter()
            .any(|block| block_contains(block, needle)),
        _ => false,
    }
}

/// One step of a [`Turn`], in the order it plays.
#[derive(Debug, Clone)]
enum Step {
    /// A content block, streamed as a start, deltas and a stop.
    Block(ContentBlock),
    /// A tool call whose argument fragments are sent verbatim.
    RawToolCall {
        id: ToolCallId,
        name: String,
        arguments: String,
    },
    /// A usage report.
    Usage(Usage),
    /// A pause before the next event.
    Delay(Duration),
    /// An event sent exactly as given.
    Event(ProviderEvent),
    /// The stream fails here.
    Fail(ProviderError),
}

/// How a turn ends when it does not fail.
#[derive(Debug, Clone)]
enum Ending {
    /// [`StopReason::ToolUse`] if the turn made a tool call, else
    /// [`StopReason::EndTurn`].
    Inferred,
    /// The given reason.
    Stop(StopReason),
    /// No stop event: the stream just ends.
    Silent,
}

/// One scripted response, built step by step.
///
/// A turn that does not start with [`Turn::error`] streams:
///
/// 1. any leading [`delay`](Self::delay)s,
/// 2. [`ProviderEvent::ResponseStart`],
/// 3. its steps in the order they were added, each block taking the next
///    index,
/// 4. a [`ProviderEvent::Stop`]: the reason given to [`stop`](Self::stop), or
///    else `ToolUse` if the turn made a tool call and `EndTurn` if not.
///
/// A [`fail`](Self::fail) step ends the stream with an error where it stands,
/// and later steps never play. Once events have been sent, the error arrives
/// as [`ProviderError::StreamInterrupted`] carrying what was decoded, as the
/// adapter contract requires.
///
/// ```
/// use std::time::Duration;
/// use serde_json::json;
/// use verona_provider::error::{ErrorDetail, ProviderError};
/// use verona_provider::event::StopReason;
/// use verona_testkit::scripted::Turn;
///
/// let thinking = Turn::new()
///     .delay(Duration::from_millis(5))
///     .reasoning("The user wants a list.")
///     .text("Here it is.")
///     .tokens(120, 30)
///     .stop(StopReason::MaxOutputTokens);
/// let calling = Turn::new().tool_call("call_1", "list", json!({"path": "."}));
/// let cut_short = Turn::new()
///     .text("Half an ans")
///     .fail(ProviderError::Network { detail: ErrorDetail::new("reset"), should_retry: None });
/// let rejected = Turn::error(ProviderError::Overloaded {
///     detail: ErrorDetail::new("busy"),
///     retry_after: None,
///     should_retry: None,
/// });
/// # let _ = (thinking, calling, cut_short, rejected);
/// ```
#[derive(Debug, Clone)]
pub struct Turn {
    matchers: Vec<Matcher>,
    rejection: Option<ProviderError>,
    steps: Vec<Step>,
    ending: Ending,
    interrupt: Option<(usize, ProviderError)>,
    chunking: Option<Chunking>,
    response_id: Option<String>,
    model: Option<ModelId>,
}

impl Default for Turn {
    fn default() -> Self {
        Self::new()
    }
}

impl Turn {
    /// A turn with no steps. On its own it streams a start and an
    /// `EndTurn` stop.
    #[must_use]
    pub fn new() -> Self {
        Self {
            matchers: Vec::new(),
            rejection: None,
            steps: Vec::new(),
            ending: Ending::Inferred,
            interrupt: None,
            chunking: None,
            response_id: None,
            model: None,
        }
    }

    /// A turn that fails before any event, as when the provider rejects the
    /// request. The stream yields `error` alone.
    #[must_use]
    pub fn error(error: ProviderError) -> Self {
        Self {
            rejection: Some(error),
            ..Self::new()
        }
    }

    /// Expect the request this turn answers to meet `matcher`.
    #[must_use]
    pub fn expect(mut self, matcher: Matcher) -> Self {
        self.matchers.push(matcher);
        self
    }

    /// A text block.
    #[must_use]
    pub fn text(self, text: impl Into<String>) -> Self {
        self.block(ContentBlock::text(text))
    }

    /// A reasoning block holding readable `text`.
    #[must_use]
    pub fn reasoning(self, text: impl Into<String>) -> Self {
        self.block(ReasoningBlock {
            text: text.into(),
            ..ReasoningBlock::default()
        })
    }

    /// A tool call. Its arguments are sent as JSON text, in chunks.
    #[must_use]
    pub fn tool_call(
        self,
        id: impl Into<ToolCallId>,
        name: impl Into<String>,
        arguments: Value,
    ) -> Self {
        self.block(ToolCallBlock::new(id, name.into(), arguments))
    }

    /// A tool call whose argument text is sent exactly as given, in chunks,
    /// even if it is not valid JSON. Use it to test malformed arguments.
    #[must_use]
    pub fn tool_call_text(
        mut self,
        id: impl Into<ToolCallId>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        self.steps.push(Step::RawToolCall {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        });
        self
    }

    /// Any content block.
    ///
    /// Text, reasoning and tool calls stream as an empty start followed by
    /// deltas (text, citations, reasoning text, summary parts, signature,
    /// encrypted state, argument fragments). Every other kind arrives whole
    /// in its start event.
    #[must_use]
    pub fn block(mut self, block: impl Into<ContentBlock>) -> Self {
        self.steps.push(Step::Block(block.into()));
        self
    }

    /// A usage report.
    #[must_use]
    pub fn usage(mut self, usage: Usage) -> Self {
        self.steps.push(Step::Usage(usage));
        self
    }

    /// A usage report with only input and output token counts.
    #[must_use]
    pub fn tokens(self, input: u64, output: u64) -> Self {
        self.usage(Usage {
            input_tokens: Some(BilledTokens::new(input)),
            output_tokens: Some(BilledTokens::new(output)),
            ..Usage::default()
        })
    }

    /// Wait before the next event. Delays before every other step also
    /// delay the response start. Cancelling the request ends the wait.
    ///
    /// A non-zero delay needs a Tokio runtime with its timer enabled.
    #[must_use]
    pub fn delay(mut self, delay: Duration) -> Self {
        self.steps.push(Step::Delay(delay));
        self
    }

    /// An event sent exactly as given, for cases the other steps cannot
    /// express, including ones that break the event contract.
    ///
    /// A raw [`ProviderEvent::BlockStart`] moves the next block index past
    /// its own. A raw event that breaks the contract is not reflected in what
    /// a later failure reports as decoded.
    #[must_use]
    pub fn event(mut self, event: ProviderEvent) -> Self {
        self.steps.push(Step::Event(event));
        self
    }

    /// End the stream here with `error`. Later steps and the stop never play.
    #[must_use]
    pub fn fail(mut self, error: ProviderError) -> Self {
        self.steps.push(Step::Fail(error));
        self
    }

    /// Fail with `error` after the first `events` events of this turn,
    /// wherever that falls, such as inside a block.
    #[must_use]
    pub fn interrupt_after(mut self, events: usize, error: ProviderError) -> Self {
        self.interrupt = Some((events, error));
        self
    }

    /// Stop for `reason` instead of the inferred one.
    #[must_use]
    pub fn stop(mut self, reason: StopReason) -> Self {
        self.ending = Ending::Stop(reason);
        self
    }

    /// End the stream without a stop event, as a provider that hangs up
    /// cleanly mid-response would.
    #[must_use]
    pub fn without_stop(mut self) -> Self {
        self.ending = Ending::Silent;
        self
    }

    /// Chunk this turn's deltas differently from the script's default.
    #[must_use]
    pub fn chunking(mut self, chunking: Chunking) -> Self {
        self.chunking = Some(chunking);
        self
    }

    /// The response id to report. By default `scripted-<n>`, where `n`
    /// counts streamed requests from one.
    #[must_use]
    pub fn response_id(mut self, id: impl Into<String>) -> Self {
        self.response_id = Some(id.into());
        self
    }

    /// The model to report as answering. By default the request's model.
    #[must_use]
    pub fn model(mut self, model: impl Into<ModelId>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// The steps this turn plays for a request to `model`, as the
    /// `number`th response.
    fn plan(self, number: usize, model: &ModelId, chunking: Chunking) -> VecDeque<Planned> {
        let mut plan = VecDeque::new();
        if let Some(error) = self.rejection {
            plan.push_back(Planned::Fail(error));
            return plan;
        }
        let chunking = self.chunking.unwrap_or(chunking);
        let mut steps = self.steps.into_iter().peekable();
        while let Some(Step::Delay(delay)) = steps.peek() {
            plan.push_back(Planned::Delay(*delay));
            steps.next();
        }
        plan.push_back(Planned::Event(ProviderEvent::ResponseStart {
            response_id: Some(
                self.response_id
                    .unwrap_or_else(|| format!("scripted-{number}")),
            ),
            model: Some(self.model.unwrap_or_else(|| model.clone())),
        }));

        let mut next_index = BlockIndex::FIRST;
        let mut called_tool = false;
        let mut failed = false;
        for step in steps {
            match step {
                Step::Block(block) => {
                    called_tool |= matches!(block, ContentBlock::ToolCall(_));
                    let events = block_events(next_index, block, chunking);
                    plan.extend(events.into_iter().map(Planned::Event));
                    next_index = after(next_index);
                }
                Step::RawToolCall {
                    id,
                    name,
                    arguments,
                } => {
                    called_tool = true;
                    let start = ToolCallBlock::new(id, name, Value::Object(Map::new()));
                    let events = streamed(
                        next_index,
                        start.into(),
                        argument_deltas(&arguments, chunking),
                    );
                    plan.extend(events.into_iter().map(Planned::Event));
                    next_index = after(next_index);
                }
                Step::Usage(usage) => plan.push_back(Planned::Event(ProviderEvent::Usage(usage))),
                Step::Delay(delay) => plan.push_back(Planned::Delay(delay)),
                Step::Event(event) => {
                    if let ProviderEvent::BlockStart { index, .. } = &event {
                        next_index = after(*index);
                    }
                    plan.push_back(Planned::Event(event));
                }
                Step::Fail(error) => {
                    plan.push_back(Planned::Fail(error));
                    failed = true;
                    break;
                }
            }
        }

        if !failed {
            let reason = match self.ending {
                Ending::Stop(reason) => Some(reason),
                Ending::Inferred if called_tool => Some(StopReason::ToolUse),
                Ending::Inferred => Some(StopReason::EndTurn),
                Ending::Silent => None,
            };
            if let Some(reason) = reason {
                plan.push_back(Planned::Event(ProviderEvent::Stop { reason }));
            }
        }

        if let Some((events, error)) = self.interrupt {
            cut_after(&mut plan, events, error);
        }
        plan
    }
}

/// Truncate `plan` after its first `events` events and fail there. A plan
/// with fewer events fails at its end.
fn cut_after(plan: &mut VecDeque<Planned>, events: usize, error: ProviderError) {
    let mut seen = 0;
    let mut cut = None;
    for (position, planned) in plan.iter().enumerate() {
        if seen == events {
            cut = Some(position);
            break;
        }
        if matches!(planned, Planned::Event(_)) {
            seen += 1;
        }
    }
    match cut {
        Some(position) => plan.truncate(position),
        // The plan already ends in its own failure.
        None if matches!(plan.back(), Some(Planned::Fail(_))) => return,
        None => {}
    }
    plan.push_back(Planned::Fail(error));
}

/// The block index after `index`. Scripts are written by hand and never come
/// near the last block index.
#[expect(
    clippy::expect_used,
    reason = "a script is test data written by hand, so one that runs past the last block index fails the test"
)]
fn after(index: BlockIndex) -> BlockIndex {
    index
        .checked_next()
        .expect("a script stays below the last block index")
}

/// The events that stream `block` as block `index`.
fn block_events(index: BlockIndex, block: ContentBlock, chunking: Chunking) -> Vec<ProviderEvent> {
    match block {
        ContentBlock::Text(text) => {
            let mut deltas: Vec<Delta> = chunking
                .split(&text.text)
                .into_iter()
                .map(|text| Delta::Text { text })
                .collect();
            deltas.extend(
                text.citations
                    .into_iter()
                    .map(|citation| Delta::Citation { citation }),
            );
            let start = TextBlock {
                native: text.native,
                ..TextBlock::default()
            };
            streamed(index, start.into(), deltas)
        }
        ContentBlock::Reasoning(reasoning) => {
            // A signature or encrypted state that is present but empty has no
            // delta to carry it, so it arrives in the start.
            let start = ReasoningBlock {
                signature: reasoning.signature.clone().filter(String::is_empty),
                encrypted: reasoning.encrypted.clone().filter(String::is_empty),
                item_id: reasoning.item_id,
                binding: reasoning.binding,
                ..ReasoningBlock::default()
            };
            let mut deltas: Vec<Delta> = chunking
                .split(&reasoning.text)
                .into_iter()
                .map(|text| Delta::Reasoning { text })
                .collect();
            for (part, summary) in SummaryPartIndex::all().zip(&reasoning.summary) {
                let mut pieces = chunking.split(summary);
                if pieces.is_empty() {
                    // An empty part still has to exist.
                    pieces.push(String::new());
                }
                deltas.extend(
                    pieces
                        .into_iter()
                        .map(|text| Delta::ReasoningSummary { part, text }),
                );
            }
            let signature = reasoning.signature.as_deref().unwrap_or_default();
            deltas.extend(
                chunking
                    .split(signature)
                    .into_iter()
                    .map(|signature| Delta::Signature { signature }),
            );
            let encrypted = reasoning.encrypted.as_deref().unwrap_or_default();
            deltas.extend(
                chunking
                    .split(encrypted)
                    .into_iter()
                    .map(|data| Delta::Encrypted { data }),
            );
            let mut events = streamed(index, start.into(), deltas);
            if let Some(payload) = reasoning.native {
                events.push(ProviderEvent::ReasoningMetadata { index, payload });
            }
            events
        }
        ContentBlock::ToolCall(call) => {
            let text = call.arguments.to_string();
            let start = ToolCallBlock::new(call.id, call.name, Value::Object(Map::new()));
            streamed(index, start.into(), argument_deltas(&text, chunking))
        }
        whole => streamed(index, whole, Vec::new()),
    }
}

fn argument_deltas(text: &str, chunking: Chunking) -> Vec<Delta> {
    chunking
        .split(text)
        .into_iter()
        .map(|json| Delta::ToolArguments { json })
        .collect()
}

fn streamed(index: BlockIndex, start: ContentBlock, deltas: Vec<Delta>) -> Vec<ProviderEvent> {
    let mut events = Vec::with_capacity(deltas.len() + 2);
    events.push(ProviderEvent::BlockStart {
        index,
        block: start,
    });
    events.extend(
        deltas
            .into_iter()
            .map(|delta| ProviderEvent::BlockDelta { index, delta }),
    );
    events.push(ProviderEvent::BlockStop { index });
    events
}

/// A builder for the turns a [`ScriptedProvider`] plays, and how it plays
/// them.
///
/// ```
/// use verona_testkit::scripted::{Chunking, Script, ScriptedProvider, Turn};
///
/// let provider = ScriptedProvider::new(
///     Script::new()
///         .chunking(Chunking::Whole)
///         .turn(Turn::new().text("one"))
///         .turns([Turn::new().text("two"), Turn::new().text("three")]),
/// );
/// assert_eq!(provider.remaining(), 3);
/// ```
#[derive(Debug, Clone)]
pub struct Script {
    turns: Vec<Turn>,
    chunking: Chunking,
    info: AdapterInfo,
    capabilities: Capabilities,
    dialect: WireDialect,
}

impl Default for Script {
    fn default() -> Self {
        Self::new()
    }
}

impl Script {
    /// An empty script with [`Chunking::default`], adapter id
    /// [`ADAPTER_ID`], every capability on, and the
    /// [`WireDialect::Messages`] dialect.
    #[must_use]
    pub fn new() -> Self {
        Self {
            turns: Vec::new(),
            chunking: Chunking::default(),
            info: AdapterInfo::new(ADAPTER_ID, env!("CARGO_PKG_VERSION")),
            capabilities: Capabilities {
                media_limits: None,
                prompt_caching: true,
                max_cache_breakpoints: None,
                reasoning: true,
                images: true,
                documents: true,
                parallel_tool_calls: true,
            },
            dialect: WireDialect::Messages,
        }
    }

    /// Add the next turn.
    #[must_use]
    pub fn turn(mut self, turn: Turn) -> Self {
        self.turns.push(turn);
        self
    }

    /// Add several turns, in order.
    #[must_use]
    pub fn turns(mut self, turns: impl IntoIterator<Item = Turn>) -> Self {
        self.turns.extend(turns);
        self
    }

    /// How to chunk deltas in turns that do not say.
    #[must_use]
    pub fn chunking(mut self, chunking: Chunking) -> Self {
        self.chunking = chunking;
        self
    }

    /// The adapter identity to report.
    #[must_use]
    pub fn adapter_info(mut self, info: AdapterInfo) -> Self {
        self.info = info;
        self
    }

    /// The capabilities to report, for every model.
    #[must_use]
    pub fn capabilities(mut self, capabilities: Capabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// The wire dialect to report, for every model. It selects the request
    /// extras key and the conversation rules the engine applies, not how
    /// the scripted provider encodes requests.
    #[must_use]
    pub fn dialect(mut self, dialect: WireDialect) -> Self {
        self.dialect = dialect;
        self
    }
}

/// A way a request broke the script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptViolation {
    /// A request arrived after every turn had been played.
    Exhausted {
        /// Which request it was, counting from one.
        request: usize,
    },
    /// A request did not meet a turn's expectation.
    Unmet {
        /// Which request it was, counting from one. It was answered by the
        /// turn at the same position.
        request: usize,
        /// The expectation, as the matcher describes it.
        expectation: String,
    },
}

impl fmt::Display for ScriptViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exhausted { request } => {
                write!(f, "request {request} arrived after the script ran out")
            }
            Self::Unmet {
                request,
                expectation,
            } => write!(
                f,
                "request {request} broke the script: expected {expectation}"
            ),
        }
    }
}

/// What the provider shares between its clones.
#[derive(Debug, Default)]
struct Shared {
    turns: VecDeque<Turn>,
    requests: Vec<LoweredRequest>,
    violations: Vec<ScriptViolation>,
}

/// A [`ProviderAdapter`] that plays a [`Script`].
///
/// Clones share the script and the record, so a test can keep one clone for
/// assertions while the code under test owns another. See the
/// [module documentation](self) for an example.
#[derive(Debug, Clone)]
pub struct ScriptedProvider {
    deployment: String,
    shared: Arc<Mutex<Shared>>,
    chunking: Chunking,
    info: AdapterInfo,
    capabilities: Capabilities,
    dialect: WireDialect,
}

impl ScriptedProvider {
    /// A provider that plays `script`.
    #[must_use]
    pub fn new(script: Script) -> Self {
        use verona_model::id::{IdGen, SessionId, SystemIdGen};
        Self {
            deployment: SystemIdGen.next_id::<SessionId>().to_string(),
            shared: Arc::new(Mutex::new(Shared {
                turns: script.turns.into(),
                ..Shared::default()
            })),
            chunking: script.chunking,
            info: script.info,
            capabilities: script.capabilities,
            dialect: script.dialect,
        }
    }

    /// Add a turn after the ones still waiting.
    pub fn push(&self, turn: Turn) {
        self.lock().turns.push_back(turn);
    }

    /// How many turns have not been played.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.lock().turns.len()
    }

    /// Every lowered request streamed so far, in order.
    #[must_use]
    pub fn requests(&self) -> Vec<LoweredRequest> {
        self.lock().requests.clone()
    }

    /// Every request streamed so far, decoded back to canonical form.
    ///
    /// # Panics
    ///
    /// If a recorded body is not a canonical request, which happens only
    /// when the request was lowered by another adapter.
    #[must_use]
    #[expect(
        clippy::panic,
        reason = "a test that mixes adapters must fail, as the documentation says"
    )]
    pub fn canonical_requests(&self) -> Vec<CanonicalRequest> {
        self.lock()
            .requests
            .iter()
            .enumerate()
            .map(|(position, request)| {
                decode_body(request).unwrap_or_else(|error| {
                    panic!(
                        "request {} is not a scripted request: {error}",
                        position + 1
                    )
                })
            })
            .collect()
    }

    /// Every way a request broke the script so far.
    #[must_use]
    pub fn violations(&self) -> Vec<ScriptViolation> {
        self.lock().violations.clone()
    }

    /// Check that every turn was played and every request met its turn's
    /// expectations.
    ///
    /// # Panics
    ///
    /// If either is not so, listing what went wrong.
    #[track_caller]
    pub fn assert_finished(&self) {
        let shared = self.lock();
        let mut problems: Vec<String> = shared.violations.iter().map(ToString::to_string).collect();
        if !shared.turns.is_empty() {
            problems.push(format!(
                "{} scripted turns were never played",
                shared.turns.len()
            ));
        }
        drop(shared);
        assert!(
            problems.is_empty(),
            "the script did not finish cleanly:\n- {}",
            problems.join("\n- ")
        );
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        // A panic while holding the lock leaves the record usable.
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record `request`, take the next turn and check it. A violation is
    /// recorded and returned as an error.
    fn next_turn(&self, request: &LoweredRequest) -> Result<(usize, Turn), ProviderError> {
        let mut shared = self.lock();
        shared.requests.push(request.clone());
        let number = shared.requests.len();
        let Some(turn) = shared.turns.pop_front() else {
            let violation = ScriptViolation::Exhausted { request: number };
            let error = script_error(&violation);
            shared.violations.push(violation);
            return Err(error);
        };
        if turn.matchers.is_empty() {
            return Ok((number, turn));
        }
        let decoded = decode_body(request);
        for matcher in &turn.matchers {
            let met = decoded
                .as_ref()
                .is_ok_and(|canonical| matcher.matches(canonical));
            if !met {
                let mut expectation = matcher.description().to_owned();
                if let Err(error) = &decoded {
                    expectation =
                        format!("{expectation}, but the body is not a canonical request: {error}");
                }
                let violation = ScriptViolation::Unmet {
                    request: number,
                    expectation,
                };
                let error = script_error(&violation);
                shared.violations.push(violation);
                return Err(error);
            }
        }
        Ok((number, turn))
    }
}

fn decode_body(request: &LoweredRequest) -> Result<CanonicalRequest, serde_json::Error> {
    serde_json::from_slice(&request.body)
}

fn script_error(violation: &ScriptViolation) -> ProviderError {
    ProviderError::InvalidRequest(ErrorDetail {
        code: Some(SCRIPT_ERROR_CODE.to_owned()),
        ..ErrorDetail::new(violation.to_string())
    })
}

impl ProviderAdapter for ScriptedProvider {
    fn deployment_scope(&self) -> Option<Vec<&[u8]>> {
        Some(vec![self.deployment.as_bytes()])
    }

    fn info(&self) -> AdapterInfo {
        self.info.clone()
    }

    fn capabilities(&self, _model: &ModelId) -> Capabilities {
        self.capabilities
    }

    fn dialect(&self, _model: &ModelId) -> WireDialect {
        self.dialect
    }

    /// Validate `request` and encode it as JSON, mapping each system block,
    /// tool and item to its place in the body.
    fn lower(&self, request: &CanonicalRequest) -> Result<LoweredRequest, LowerError> {
        request.validate()?;
        let body = serde_json::to_vec(request).map_err(|error| LowerError::Encode {
            message: error.to_string(),
        })?;
        let mut source_map = SourceMap::new();
        for (position, block) in request.preamble.system.iter().enumerate() {
            source_map.push(
                format!("/preamble/system/{position}"),
                block.source.clone(),
                None,
            );
        }
        for (position, tool) in request.preamble.tools.iter().enumerate() {
            source_map.push(
                format!("/preamble/tools/{position}"),
                tool.source.clone(),
                None,
            );
        }
        for (position, item) in request.items.iter().enumerate() {
            source_map.push(format!("/items/{position}"), item.source.clone(), None);
        }
        Ok(LoweredRequest::new(
            self.info.clone(),
            request.model.clone(),
            body,
            source_map,
        ))
    }

    /// Record `request` and play the next turn.
    ///
    /// When no turn is left, or the request fails one of the turn's
    /// matchers, the stream yields a [`ProviderError::InvalidRequest`] with
    /// code [`SCRIPT_ERROR_CODE`] and the violation is recorded.
    fn stream(
        &self,
        request: LoweredRequest,
        _credentials: Credentials,
        cancel: CancellationToken,
    ) -> ProviderStream {
        let plan = match self.next_turn(&request) {
            Ok((number, turn)) => turn.plan(number, &request.model, self.chunking),
            Err(error) => VecDeque::from([Planned::Fail(error)]),
        };
        let playback = Playback {
            plan,
            accumulator: ResponseAccumulator::new(),
            sent_any: false,
            cancel,
            done: false,
        };
        stream::unfold(playback, Playback::next).boxed()
    }
}

/// One thing the stream does next.
#[derive(Debug)]
enum Planned {
    Event(ProviderEvent),
    Delay(Duration),
    Fail(ProviderError),
}

/// A turn being streamed.
#[derive(Debug)]
struct Playback {
    plan: VecDeque<Planned>,
    /// Tracks what was sent, to report it if the stream fails.
    accumulator: ResponseAccumulator,
    sent_any: bool,
    cancel: CancellationToken,
    done: bool,
}

impl Playback {
    async fn next(mut self) -> Option<(Result<ProviderEvent, ProviderError>, Self)> {
        loop {
            if self.done {
                return None;
            }
            if self.cancel.is_cancelled() {
                return Some(self.finish_with(ProviderError::Cancelled));
            }
            match self.plan.pop_front()? {
                Planned::Delay(delay) => {
                    if !delay.is_zero() {
                        tokio::select! {
                            () = tokio::time::sleep(delay) => {}
                            () = self.cancel.cancelled() => {}
                        }
                    }
                }
                Planned::Event(event) => {
                    // A raw event may break the contract on purpose; it is
                    // still sent, and the accumulator keeps what it can.
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "a raw event may break the contract on purpose, and the accumulator keeps what it can"
                    )]
                    let _ = self.accumulator.apply(&event);
                    self.sent_any = true;
                    return Some((Ok(event), self));
                }
                Planned::Fail(error) => return Some(self.finish_with(error)),
            }
        }
    }

    /// End the stream with `error`, wrapped as the adapter contract requires.
    fn finish_with(mut self, error: ProviderError) -> (Result<ProviderEvent, ProviderError>, Self) {
        self.done = true;
        let error = if self.sent_any && !matches!(error, ProviderError::StreamInterrupted { .. }) {
            ProviderError::StreamInterrupted {
                cause: Box::new(error),
                decoded: Box::new(self.accumulator.snapshot()),
            }
        } else {
            error
        };
        (Err(error), self)
    }
}

/// Drive `stream` to its end and rebuild the response.
///
/// # Errors
///
/// The stream's error, if it yields one.
///
/// # Panics
///
/// If the stream breaks the event contract.
pub async fn collect(mut stream: ProviderStream) -> Result<DecodedResponse, ProviderError> {
    let mut accumulator = ResponseAccumulator::new();
    while let Some(event) = stream.next().await {
        let event = event?;
        #[expect(
            clippy::panic,
            reason = "a stream that breaks the event contract must fail the test, as the documentation says"
        )]
        if let Err(error) = accumulator.apply(&event) {
            panic!("the stream broke the event contract at {event:?}: {error}");
        }
    }
    Ok(accumulator.finish())
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::time::Instant;
    use verona_content::block::{
        Citation, CitationTarget, ProviderBinding, ServerToolResultBlock, ToolResultBlock,
    };
    use verona_content::item::Item;
    use verona_provider::request::{RequestItem, SystemBlock, ToolDefinition};

    use super::*;

    fn request() -> CanonicalRequest {
        let mut request = CanonicalRequest::new("scripted-model");
        request
            .preamble
            .system
            .push(SystemBlock::new("sys-1", "Be brief."));
        request.preamble.tools.push(ToolDefinition::function(
            "tool-read",
            "read",
            "Read a file.",
            json!({"type": "object"}),
        ));
        request
            .items
            .push(RequestItem::new("e1", Item::text(Role::User, "Hello")));
        request
    }

    fn with_tool_result(mut request: CanonicalRequest, call_id: &str) -> CanonicalRequest {
        let call = ToolCallBlock::new(call_id, "read", json!({}));
        request
            .items
            .push(RequestItem::new("e2", Item::assistant(vec![call.into()])));
        let result = ToolResultBlock::new(call_id, vec![ContentBlock::text("contents")]);
        request
            .items
            .push(RequestItem::new("e3", Item::user(vec![result.into()])));
        request
    }

    fn open(provider: &ScriptedProvider, request: &CanonicalRequest) -> ProviderStream {
        let lowered = provider.lower(request).expect("lowers");
        provider.stream(lowered, Credentials::None, CancellationToken::new())
    }

    async fn events(
        provider: &ScriptedProvider,
        request: &CanonicalRequest,
    ) -> Vec<Result<ProviderEvent, ProviderError>> {
        open(provider, request).collect().await
    }

    async fn respond(
        provider: &ScriptedProvider,
        request: &CanonicalRequest,
    ) -> Result<DecodedResponse, ProviderError> {
        collect(open(provider, request)).await
    }

    fn one(turn: Turn) -> ScriptedProvider {
        ScriptedProvider::new(Script::new().turn(turn))
    }

    fn network() -> ProviderError {
        ProviderError::Network {
            detail: ErrorDetail::new("connection reset"),
            should_retry: None,
        }
    }

    #[test]
    fn chunking_splits_on_characters() {
        assert_eq!(Chunking::chars(3).split("abcdefg"), ["abc", "def", "g"]);
        assert_eq!(Chunking::chars(2).split("héllo"), ["hé", "ll", "o"]);
        assert_eq!(Chunking::chars(0), Chunking::Whole);
        assert_eq!(Chunking::Whole.split("abc"), ["abc"]);
        assert_eq!(Chunking::chars(4).split(""), Vec::<String>::new());
        assert_eq!(Chunking::Whole.split(""), Vec::<String>::new());
    }

    #[test]
    fn lowering_encodes_the_request_and_accounts_for_every_source() {
        let provider = ScriptedProvider::new(Script::new());
        let request = request();
        let lowered = provider.lower(&request).expect("lowers");
        assert_eq!(lowered.adapter.id.as_str(), ADAPTER_ID);
        assert_eq!(lowered.model, request.model);
        assert_eq!(lowered.unaccounted_sources(&request).len(), 0);
        let body: Value = serde_json::from_slice(&lowered.body).expect("json");
        let mapping = lowered.source_map.resolve("/items/0").expect("mapped");
        assert_eq!(mapping.source.as_str(), "e1");
        assert_eq!(
            body.pointer("/preamble/tools/0/source"),
            Some(&json!("tool-read"))
        );
        assert_eq!(
            serde_json::from_value::<CanonicalRequest>(body).expect("decodes"),
            request
        );
    }

    #[test]
    fn lowering_rejects_invalid_requests() {
        let provider = ScriptedProvider::new(Script::new());
        let mut request = request();
        request
            .items
            .push(RequestItem::new("e1", Item::text(Role::User, "again")));
        assert!(matches!(
            provider.lower(&request),
            Err(LowerError::Protocol(_))
        ));
    }

    #[tokio::test]
    async fn text_streams_in_deterministic_chunks() {
        let provider = ScriptedProvider::new(
            Script::new()
                .chunking(Chunking::chars(4))
                .turn(Turn::new().text("Hello, world")),
        );
        let events: Vec<_> = events(&provider, &request())
            .await
            .into_iter()
            .map(|event| event.expect("ok"))
            .collect();
        let text = |text: &str| ProviderEvent::BlockDelta {
            index: BlockIndex::FIRST,
            delta: Delta::Text { text: text.into() },
        };
        assert_eq!(
            events,
            [
                ProviderEvent::ResponseStart {
                    response_id: Some("scripted-1".into()),
                    model: Some("scripted-model".into()),
                },
                ProviderEvent::BlockStart {
                    index: BlockIndex::FIRST,
                    block: ContentBlock::text(""),
                },
                text("Hell"),
                text("o, w"),
                text("orld"),
                ProviderEvent::BlockStop {
                    index: BlockIndex::FIRST
                },
                ProviderEvent::Stop {
                    reason: StopReason::EndTurn,
                },
            ]
        );
    }

    #[tokio::test]
    async fn the_same_script_yields_the_same_events() {
        let script = Script::new().turn(
            Turn::new()
                .reasoning("Think it over carefully.")
                .text("Done thinking now.")
                .tool_call("c1", "read", json!({"path": "src/lib.rs", "limit": 40})),
        );
        let first = events(&ScriptedProvider::new(script.clone()), &request()).await;
        let second = events(&ScriptedProvider::new(script), &request()).await;
        assert_eq!(first, second);
        assert!(first.len() > 10, "{first:?}");
    }

    #[tokio::test]
    async fn text_keeps_its_citations_and_native_fields() {
        let citation = Citation {
            target: CitationTarget::Url {
                url: "https://example.com/".into(),
            },
            cited_text: Some("example".into()),
            title: Some("Example".into()),
            native: None,
        };
        let block = TextBlock {
            text: "See the example.".into(),
            citations: vec![citation],
            native: Some(verona_content::block::NativePayload {
                provider: "fixture".into(),
                value: serde_json::json!({"phase":"commentary"}),
            }),
        };
        let provider = one(Turn::new().block(block.clone()));
        let response = respond(&provider, &request()).await.expect("ok");
        assert_eq!(response.blocks, [ContentBlock::Text(block)]);
    }

    #[tokio::test]
    async fn reasoning_streams_every_part() {
        let block = ReasoningBlock {
            native: Some(verona_content::block::NativePayload {
                provider: "fixture".into(),
                value: serde_json::json!({"status":"completed"}),
            }),
            text: "First, the shape of the problem.".into(),
            summary: vec!["Shape".into(), String::new(), "Then the answer".into()],
            signature: Some("c2lnbmF0dXJlLWJ5dGVz".into()),
            encrypted: Some("ZW5jcnlwdGVk".into()),
            item_id: Some("rs_1".into()),
            binding: Some(ProviderBinding::provider("scripted")),
        };
        let provider = one(Turn::new().block(block.clone()).text("Answer."));
        let response = respond(&provider, &request()).await.expect("ok");
        assert!(response.is_complete());
        assert_eq!(
            response.blocks,
            [
                ContentBlock::Reasoning(block),
                ContentBlock::text("Answer.")
            ]
        );
        assert_eq!(response.stop, Some(StopReason::EndTurn));

        let plain = one(Turn::new().reasoning("Hmm."));
        let response = respond(&plain, &request()).await.expect("ok");
        assert_eq!(
            response.blocks,
            [ReasoningBlock {
                text: "Hmm.".into(),
                ..ReasoningBlock::default()
            }
            .into()]
        );
    }

    #[tokio::test]
    async fn tool_calls_stream_arguments_and_stop_for_tool_use() {
        let arguments = json!({"path": "src/main.rs", "range": [1, 20], "note": "ünïcode"});
        let provider = one(Turn::new()
            .tool_call("c1", "read", arguments.clone())
            .tool_call("c2", "list", json!({})));
        let events = events(&provider, &request()).await;
        let fragments = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    Ok(ProviderEvent::BlockDelta {
                        index: BlockIndex::FIRST,
                        delta: Delta::ToolArguments { .. }
                    })
                )
            })
            .count();
        assert!(fragments > 1, "{events:?}");

        let provider = one(Turn::new()
            .tool_call("c1", "read", arguments.clone())
            .tool_call("c2", "list", json!({})));
        let response = respond(&provider, &request()).await.expect("ok");
        assert_eq!(
            response.blocks,
            [
                ToolCallBlock::new("c1", "read", arguments).into(),
                ToolCallBlock::new("c2", "list", json!({})).into(),
            ]
        );
        assert_eq!(response.stop, Some(StopReason::ToolUse));
    }

    #[tokio::test]
    async fn malformed_tool_arguments_arrive_verbatim() {
        let provider = one(Turn::new().tool_call_text("c1", "read", r#"{"path": "a.rs""#));
        let response = respond(&provider, &request()).await.expect("ok");
        assert_eq!(
            response.blocks,
            [ToolCallBlock::new("c1", "read", json!(r#"{"path": "a.rs""#)).into()]
        );
        assert_eq!(response.stop, Some(StopReason::ToolUse));
    }

    #[tokio::test]
    async fn other_blocks_arrive_whole() {
        let block = ServerToolResultBlock {
            provider: "scripted".into(),
            call_id: "srv_1".into(),
            result_type: "web_search_tool_result".into(),
            content: json!([{"url": "https://example.com/"}]),
            caller: None,
        };
        let provider = one(Turn::new().block(block.clone()));
        let events = events(&provider, &request()).await;
        assert_eq!(
            events[1],
            Ok(ProviderEvent::BlockStart {
                index: BlockIndex::FIRST,
                block: block.into(),
            })
        );
        assert_eq!(
            events[2],
            Ok(ProviderEvent::BlockStop {
                index: BlockIndex::FIRST
            })
        );
    }

    #[tokio::test]
    async fn usage_reports_merge() {
        let provider = one(Turn::new().tokens(100, 1).text("ok").usage(Usage {
            output_tokens: Some(BilledTokens::new(12)),
            cache_read_tokens: Some(BilledTokens::new(900)),
            ..Usage::default()
        }));
        let response = respond(&provider, &request()).await.expect("ok");
        assert_eq!(
            response.usage,
            Usage {
                input_tokens: Some(BilledTokens::new(100)),
                output_tokens: Some(BilledTokens::new(12)),
                cache_read_tokens: Some(BilledTokens::new(900)),
                ..Usage::default()
            }
        );
    }

    #[tokio::test]
    async fn stop_reasons_can_be_set_or_left_out() {
        for reason in [
            StopReason::MaxOutputTokens,
            StopReason::Refusal {
                category: Some("cyber".into()),
                explanation: None,
            },
            StopReason::StopSequence {
                sequence: Some("END".into()),
            },
            StopReason::Pause,
        ] {
            let provider = one(Turn::new().text("partial").stop(reason.clone()));
            let response = respond(&provider, &request()).await.expect("ok");
            assert_eq!(response.stop, Some(reason));
        }

        let provider = one(Turn::new().text("and then").without_stop());
        let response = respond(&provider, &request()).await.expect("ok");
        assert_eq!(response.stop, None);
        assert!(!response.is_complete());
        assert!(response.started);
    }

    #[tokio::test]
    async fn errors_before_the_response_arrive_alone() {
        let overloaded = ProviderError::Overloaded {
            detail: ErrorDetail::new("busy"),
            retry_after: Some(Duration::from_secs(2)),
            should_retry: None,
        };
        let provider = one(Turn::error(overloaded.clone()));
        let events = events(&provider, &request()).await;
        assert_eq!(events, [Err(overloaded)]);
    }

    #[tokio::test]
    async fn mid_stream_failures_carry_what_was_decoded() {
        let provider = one(Turn::new()
            .text("Half an answer")
            .fail(network())
            .text("never"));
        let events = events(&provider, &request()).await;
        let Some(Err(ProviderError::StreamInterrupted { cause, decoded })) = events.last() else {
            panic!("expected an interruption: {events:?}");
        };
        assert_eq!(**cause, network());
        assert!(decoded.started);
        assert_eq!(decoded.blocks, [ContentBlock::text("Half an answer")]);
        assert_eq!(decoded.stop, None);
        assert!(
            events[..events.len() - 1].iter().all(Result::is_ok),
            "only the last item is an error"
        );
    }

    #[tokio::test]
    async fn interruptions_can_fall_inside_a_block() {
        // Start, block start, two deltas: then the connection drops.
        let provider = one(Turn::new()
            .chunking(Chunking::chars(3))
            .text("abcdefghi")
            .interrupt_after(4, network()));
        let events = events(&provider, &request()).await;
        assert_eq!(events.len(), 5);
        let Some(Err(ProviderError::StreamInterrupted { cause, decoded })) = events.last() else {
            panic!("expected an interruption: {events:?}");
        };
        assert_eq!(**cause, network());
        assert_eq!(decoded.blocks, [ContentBlock::text("abcdef")]);
        assert_eq!(decoded.incomplete, [BlockIndex::FIRST]);

        // Interrupting before any event is a plain failure.
        let provider = one(Turn::new().text("x").interrupt_after(0, network()));
        assert_eq!(events_of(&provider).await, [Err(network())]);
    }

    async fn events_of(provider: &ScriptedProvider) -> Vec<Result<ProviderEvent, ProviderError>> {
        events(provider, &request()).await
    }

    #[tokio::test(start_paused = true)]
    async fn delays_pause_the_stream() {
        let delay = Duration::from_millis(30);
        let provider = one(Turn::new().delay(delay).text("late").delay(delay));
        let started = Instant::now();
        let response = respond(&provider, &request()).await.expect("ok");
        // The paused clock jumps to the end of each delay, so the response
        // takes no real time and exactly both delays on tokio's clock.
        assert_eq!(started.elapsed(), delay * 2);
        assert_eq!(response.blocks, [ContentBlock::text("late")]);
    }

    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test awaits the task that cancels"
    )]
    async fn cancelling_ends_a_delay() {
        let provider = one(Turn::new()
            .text("first")
            .delay(Duration::from_secs(600))
            .text("never"));
        let cancel = CancellationToken::new();
        let lowered = provider.lower(&request()).expect("lowers");
        let mut stream = provider.stream(lowered, Credentials::None, cancel.clone());
        // Start, then the first block's start, delta and stop.
        for _ in 0..4 {
            stream.next().await.expect("event").expect("ok");
        }
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            cancel.cancel();
        });
        let next = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("cancelled in time");
        canceller.await.expect("cancelled");
        let Some(Err(ProviderError::StreamInterrupted { cause, decoded })) = next else {
            panic!("expected a cancellation: {next:?}");
        };
        assert_eq!(*cause, ProviderError::Cancelled);
        assert_eq!(decoded.blocks, [ContentBlock::text("first")]);
        assert!(
            stream.next().await.is_none(),
            "the stream ends after an error"
        );
    }

    #[tokio::test]
    async fn a_request_cancelled_up_front_yields_cancelled_alone() {
        let provider = one(Turn::new().text("hi"));
        let lowered = provider.lower(&request()).expect("lowers");
        let cancel = CancellationToken::new();
        cancel.cancel();
        let events: Vec<_> = provider
            .stream(lowered, Credentials::None, cancel)
            .collect()
            .await;
        assert_eq!(events, [Err(ProviderError::Cancelled)]);
    }

    #[tokio::test]
    async fn raw_events_pass_through_and_move_the_index() {
        let raw = ProviderEvent::BlockStart {
            index: BlockIndex::FIRST,
            block: ContentBlock::text("whole"),
        };
        let provider = one(Turn::new()
            .event(raw)
            .event(ProviderEvent::BlockStop {
                index: BlockIndex::FIRST,
            })
            .text("next"));
        let response = respond(&provider, &request()).await.expect("ok");
        assert_eq!(
            response.blocks,
            [ContentBlock::text("whole"), ContentBlock::text("next")]
        );
    }

    #[tokio::test]
    async fn response_metadata_can_be_overridden() {
        let provider = ScriptedProvider::new(
            Script::new()
                .turn(Turn::new())
                .turn(Turn::new().response_id("msg_x").model("other-model")),
        );
        let first = respond(&provider, &request()).await.expect("ok");
        assert_eq!(first.response_id.as_deref(), Some("scripted-1"));
        assert_eq!(first.model, Some("scripted-model".into()));
        assert!(first.is_complete());
        assert_eq!(first.blocks.len(), 0);
        let second = respond(&provider, &request()).await.expect("ok");
        assert_eq!(second.response_id.as_deref(), Some("msg_x"));
        assert_eq!(second.model, Some("other-model".into()));
    }

    #[tokio::test]
    async fn matchers_check_the_request() {
        let provider = ScriptedProvider::new(
            Script::new()
                .turn(
                    Turn::new()
                        .expect(Matcher::model("scripted-model"))
                        .expect(Matcher::declares_tool("read"))
                        .expect(Matcher::item_count(1))
                        .expect(Matcher::contains_text("Hell"))
                        .text("one"),
                )
                .turn(
                    Turn::new()
                        .expect(Matcher::tool_result("c1"))
                        .expect(Matcher::contains_text("contents"))
                        .expect(Matcher::last_role(Role::User))
                        .text("two"),
                ),
        );
        respond(&provider, &request()).await.expect("first");
        respond(&provider, &with_tool_result(request(), "c1"))
            .await
            .expect("second");
        assert_eq!(provider.violations(), Vec::new());
        provider.assert_finished();
    }

    #[tokio::test]
    async fn an_unmet_expectation_is_an_error_and_recorded() {
        let provider = one(Turn::new().expect(Matcher::tool_result("c9")).text("no"));
        let error = respond(&provider, &with_tool_result(request(), "c1"))
            .await
            .expect_err("mismatch");
        let ProviderError::InvalidRequest(detail) = &error else {
            panic!("unexpected error: {error:?}");
        };
        assert_eq!(detail.code.as_deref(), Some(SCRIPT_ERROR_CODE));
        assert!(!error.is_retryable());
        assert_eq!(
            provider.violations(),
            [ScriptViolation::Unmet {
                request: 1,
                expectation: r#"the request holds a result for tool call "c9""#.into(),
            }]
        );
    }

    #[tokio::test]
    async fn running_out_of_turns_is_an_error_and_recorded() {
        let provider = one(Turn::new().text("only"));
        respond(&provider, &request()).await.expect("first");
        let error = respond(&provider, &request()).await.expect_err("exhausted");
        assert_eq!(
            error.detail().and_then(|d| d.code.as_deref()),
            Some(SCRIPT_ERROR_CODE)
        );
        assert_eq!(
            provider.violations(),
            [ScriptViolation::Exhausted { request: 2 }]
        );
        assert_eq!(provider.requests().len(), 2);
    }

    #[test]
    #[should_panic(expected = "1 scripted turns were never played")]
    fn assert_finished_reports_unplayed_turns() {
        one(Turn::new()).assert_finished();
    }

    #[tokio::test]
    #[should_panic(expected = "request 1 arrived after the script ran out")]
    async fn assert_finished_reports_violations() {
        let provider = ScriptedProvider::new(Script::new());
        respond(&provider, &request())
            .await
            .expect_err("the script has no turn");
        provider.assert_finished();
    }

    #[tokio::test]
    async fn requests_are_recorded_in_order_and_shared_by_clones() {
        let provider = ScriptedProvider::new(Script::new().turn(Turn::new().text("a")));
        let handle = provider.clone();
        handle.push(Turn::new().text("b"));
        assert_eq!(provider.remaining(), 2);

        let first = request();
        let second = with_tool_result(request(), "c1");
        let lowered = provider.lower(&first).expect("lowers");
        collect(provider.stream(lowered.clone(), Credentials::None, CancellationToken::new()))
            .await
            .expect("the first turn plays");
        respond(&provider, &second)
            .await
            .expect("the second turn plays");

        assert_eq!(handle.requests()[0], lowered);
        assert_eq!(handle.canonical_requests(), [first, second]);
        assert_eq!(handle.remaining(), 0);
        handle.assert_finished();
    }

    #[test]
    fn identity_and_capabilities_are_configurable() {
        let provider = ScriptedProvider::new(
            Script::new()
                .adapter_info(AdapterInfo::new("fake", "9"))
                .capabilities(Capabilities::default())
                .dialect(WireDialect::Responses),
        );
        assert_eq!(provider.info(), AdapterInfo::new("fake", "9"));
        assert_eq!(
            provider.capabilities(&ModelId::new("any")),
            Capabilities::default()
        );
        assert_eq!(
            provider.dialect(&ModelId::new("any")),
            WireDialect::Responses
        );
        let default = ScriptedProvider::new(Script::new());
        assert!(
            default
                .capabilities(&ModelId::new("any"))
                .parallel_tool_calls
        );
        assert_eq!(default.dialect(&ModelId::new("any")), WireDialect::Messages);
    }
}
