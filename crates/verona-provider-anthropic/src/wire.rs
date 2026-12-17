//! Messages API wire types.
//!
//! Owned by #75: Anthropic: wire types and request lowering.
//!
//! Serde types for the request Verona sends to `POST /v1/messages` and the
//! response it reads back, written against the live API reference for API
//! version [`API_VERSION`]. They model the shapes Verona produces or reads.
//! Everything else rides along verbatim:
//!
//! - Request fields Verona does not set come from the canonical request's
//!   `"anthropic"` extras and land in [`MessagesRequest::extra`].
//! - Content blocks Verona does not model travel as raw JSON
//!   ([`ContentBlockParam::Raw`], [`ContentBlock::Other`]).
//! - Unknown fields on modelled response objects are kept in `extra` maps, so
//!   a response survives a round trip through these types.
//!
//! Request types serialize their fields in declaration order and omit unset
//! optional fields, so equal values always produce equal bytes. That matters:
//! the prompt cache matches on an exact prefix.
//!
//! ```
//! use serde_json::json;
//! use verona_provider_anthropic::wire::{
//!     ContentBlockParam, MessageParam, MessagesRequest, Role, TextParam,
//! };
//!
//! let mut request = MessagesRequest::new("claude-opus-5-5", 1024);
//! request.messages.push(MessageParam {
//!     role: Role::User,
//!     content: vec![ContentBlockParam::Text(TextParam::new("Hello."))],
//! });
//! assert_eq!(
//!     serde_json::to_value(&request)?,
//!     json!({
//!         "model": "claude-opus-5-5",
//!         "max_tokens": 1024,
//!         "messages": [{"role": "user", "content": [{"type": "text", "text": "Hello."}]}],
//!     })
//! );
//! # Ok::<(), serde_json::Error>(())
//! ```

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use verona_types::ReasoningEffort;

/// The `anthropic-version` header value these types follow.
///
/// Version `2026-10-21` rejects `temperature`, `top_p` and `top_k`, citations
/// on text in user messages, and documents in assistant messages.
pub const API_VERSION: &str = "2026-10-21";

/// The body of a `POST /v1/messages` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagesRequest {
    /// The model id, such as `claude-opus-5-5`.
    pub model: String,
    /// The most tokens the model may generate, thinking included.
    pub max_tokens: u32,
    /// System prompt blocks. Rendered after `tools` and before `messages` in
    /// the cached prefix.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system: Vec<SystemBlockParam>,
    /// Tool definitions. First in the cached prefix.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolParam>,
    /// Whether and which tool the model must call. Omitted means `auto`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoiceParam>,
    /// The conversation.
    pub messages: Vec<MessageParam>,
    /// Thinking configuration. Omitted leaves the model's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingParam>,
    /// Output settings such as effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_config: Option<OutputConfigParam>,
    /// Strings that end the response when generated.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop_sequences: Vec<String>,
    /// Whether to stream the response as server-sent events.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stream: bool,
    /// Any other top-level fields, such as `metadata`, `speed` or a top-level
    /// `cache_control`, sent verbatim after the fields above.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl MessagesRequest {
    /// A non-streaming request for `model` with no messages yet.
    #[must_use]
    pub fn new(model: impl Into<String>, max_tokens: u32) -> Self {
        Self {
            model: model.into(),
            max_tokens,
            system: Vec::new(),
            tools: Vec::new(),
            tool_choice: None,
            messages: Vec::new(),
            thinking: None,
            output_config: None,
            stop_sequences: Vec::new(),
            stream: false,
            extra: Map::new(),
        }
    }
}

/// A block of the top-level `system` prompt. Only text is accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SystemBlockParam {
    /// A text block.
    Text(TextParam),
}

/// Who wrote a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// The person, or the harness on their behalf, including tool results.
    User,
    /// The model.
    Assistant,
    /// Operator instructions placed mid-conversation. Accepted only by some
    /// models, only with text content, and only after a user turn and before
    /// an assistant turn or the end of the conversation.
    System,
}

/// One message of the conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageParam {
    /// Who wrote it.
    pub role: Role,
    /// Its blocks, in order. Always sent as an array, never as the string
    /// shorthand.
    pub content: Vec<ContentBlockParam>,
}

/// A content block in a request message.
///
/// Blocks Verona does not model, such as `redacted_thinking`, server-tool
/// results, or a block type newer than this adapter, are sent as
/// [`Raw`](Self::Raw) JSON exactly as the provider returned them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlockParam {
    /// Text.
    Text(TextParam),
    /// An image presented to the model.
    Image(ImageParam),
    /// A PDF or plain-text document presented to the model.
    Document(DocumentParam),
    /// A thinking block replayed from an earlier response.
    Thinking(ThinkingBlockParam),
    /// A call to a tool the harness runs.
    ToolUse(ToolUseParam),
    /// The harness's answer to a `tool_use` block.
    ToolResult(ToolResultParam),
    /// A call to a tool the provider runs, replayed from an earlier response.
    ServerToolUse(ServerToolUseParam),
    /// Any other block, as raw JSON with its own `type` field.
    #[serde(untagged)]
    Raw(Value),
}

impl ContentBlockParam {
    /// The block's `type` on the wire, such as `"tool_use"`, if known.
    #[must_use]
    pub fn kind(&self) -> Option<&str> {
        match self {
            Self::Text(_) => Some("text"),
            Self::Image(_) => Some("image"),
            Self::Document(_) => Some("document"),
            Self::Thinking(_) => Some("thinking"),
            Self::ToolUse(_) => Some("tool_use"),
            Self::ToolResult(_) => Some("tool_result"),
            Self::ServerToolUse(_) => Some("server_tool_use"),
            Self::Raw(value) => value.get("type").and_then(Value::as_str),
        }
    }

    /// The block's cache breakpoint slot, for the block types Verona places
    /// breakpoints on. Thinking blocks cannot carry one, and raw blocks are
    /// left exactly as received.
    pub fn cache_control_mut(&mut self) -> Option<&mut Option<CacheControl>> {
        match self {
            Self::Text(block) => Some(&mut block.cache_control),
            Self::Image(block) => Some(&mut block.cache_control),
            Self::Document(block) => Some(&mut block.cache_control),
            Self::ToolUse(block) => Some(&mut block.cache_control),
            Self::ToolResult(block) => Some(&mut block.cache_control),
            Self::ServerToolUse(block) => Some(&mut block.cache_control),
            Self::Thinking(_) | Self::Raw(_) => None,
        }
    }
}

/// Source of a native image or document in a Messages request (#195).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MediaSourceParam {
    /// Inline encoded bytes and their MIME type.
    Base64 {
        /// MIME type of the bytes.
        media_type: String,
        /// Standard base64 encoding.
        data: String,
    },
    /// A document represented as plain text.
    Text {
        /// The wire MIME type (`text/plain`).
        media_type: String,
        /// Document text.
        data: String,
    },
    /// HTTP or HTTPS source fetched by the provider.
    Url {
        /// The original URL.
        url: String,
    },
    /// Source already held by the Anthropic Files API.
    File {
        /// The uploaded file's ID.
        file_id: String,
    },
}

/// Image in a user message or client tool result (#195).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageParam {
    /// Native source.
    pub source: MediaSourceParam,
    /// Cache breakpoint on this image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

/// Enables citations for one document (#195).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CitationConfig {
    /// Whether the response can cite the document.
    pub enabled: bool,
}

/// Document in a user message or client tool result (#195).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentParam {
    /// Native source.
    pub source: MediaSourceParam,
    /// Optional display title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Optional additional context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// Per-document citations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citations: Option<CitationConfig>,
    /// Cache breakpoint on this document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

/// A text block.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TextParam {
    /// The text. The API rejects an empty string.
    pub text: String,
    /// Citations, each the provider's own JSON. Accepted on assistant text
    /// only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<Value>,
    /// A cache breakpoint at this block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

impl TextParam {
    /// A text block with no citations or cache breakpoint.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }
}

/// A thinking block, passed back exactly as an earlier response returned it.
///
/// The API verifies `signature`; a changed block is rejected. With thinking
/// display `omitted`, `thinking` is empty and the signature alone carries the
/// reasoning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingBlockParam {
    /// The thinking text as returned, possibly empty.
    pub thinking: String,
    /// The signature as returned.
    pub signature: String,
}

/// A call to a tool the harness runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolUseParam {
    /// The call id. The API accepts ASCII letters, digits, `_` and `-`.
    pub id: String,
    /// The tool's name.
    pub name: String,
    /// The arguments. Must be a JSON object.
    pub input: Value,
    /// Who made the call, as the response reported it. Omitted for a direct
    /// call by the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<Caller>,
    /// The toolset the tool belongs to, for a toolset member call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolset_name: Option<String>,
    /// A cache breakpoint at this block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

/// The result of a `tool_use` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResultParam {
    /// The id of the call this answers.
    pub tool_use_id: String,
    /// The result's blocks. Omitted when the result is empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<ContentBlockParam>,
    /// Whether the tool failed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
    /// The toolset of the call this answers, for a toolset member call. The
    /// API rejects a member call's result without it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolset_name: Option<String>,
    /// A cache breakpoint at this block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

/// A call to a tool the provider runs, replayed from an earlier response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerToolUseParam {
    /// The call id, such as `srvtoolu_...`.
    pub id: String,
    /// The server tool's name, such as `web_search`.
    pub name: String,
    /// The input, as returned.
    pub input: Value,
    /// Who made the call, as returned. Omitted for a direct call by the
    /// model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<Caller>,
    /// A cache breakpoint at this block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

/// Who made a tool call: the model directly, or a server tool's code, as in
/// programmatic tool calling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caller {
    /// `"direct"`, or the calling tool's type, such as
    /// `"code_execution_20260120"`.
    #[serde(rename = "type")]
    pub kind: String,
    /// The calling server tool's call id, such as `srvtoolu_...`. Absent for
    /// a direct call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_id: Option<String>,
    /// Any other fields, verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Caller {
    /// The `kind` of a call the model made directly.
    pub const DIRECT: &'static str = "direct";

    /// A call the model made directly.
    #[must_use]
    pub fn direct() -> Self {
        Self {
            kind: Self::DIRECT.to_owned(),
            tool_id: None,
            extra: Map::new(),
        }
    }

    /// A call made by the code of the server tool call `tool_id`, whose
    /// type is `kind`.
    #[must_use]
    pub fn server_tool(kind: impl Into<String>, tool_id: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            tool_id: Some(tool_id.into()),
            extra: Map::new(),
        }
    }

    /// Whether the model made the call directly.
    #[must_use]
    pub fn is_direct(&self) -> bool {
        self.kind == Self::DIRECT
    }
}

/// A prompt-cache breakpoint: cache the prefix through this block.
///
/// A request may carry at most four, counting a top-level `cache_control`,
/// and a breakpoint with a one-hour lifetime must come before every
/// breakpoint with the default five-minute lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct CacheControl {
    /// Always [`CacheControlType::Ephemeral`].
    #[serde(rename = "type")]
    pub kind: CacheControlType,
    /// How long the entry lives. Omitted means five minutes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<CacheTtl>,
}

impl CacheControl {
    /// A breakpoint with the default five-minute lifetime.
    #[must_use]
    pub const fn ephemeral() -> Self {
        Self {
            kind: CacheControlType::Ephemeral,
            ttl: None,
        }
    }

    /// A breakpoint with a one-hour lifetime.
    #[must_use]
    pub const fn one_hour() -> Self {
        Self {
            kind: CacheControlType::Ephemeral,
            ttl: Some(CacheTtl::OneHour),
        }
    }
}

/// The kind of cache a breakpoint writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheControlType {
    /// The only kind the API offers.
    #[default]
    Ephemeral,
}

/// A cache entry's lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CacheTtl {
    /// Five minutes, the default.
    #[serde(rename = "5m")]
    FiveMinutes,
    /// One hour.
    #[serde(rename = "1h")]
    OneHour,
}

/// A tool definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolParam {
    /// A tool the harness runs, described by a JSON Schema.
    Custom(CustomToolParam),
    /// A tool in the provider's own format, such as a server tool like
    /// `{"type": "web_search_20260318", "name": "web_search"}`, sent
    /// verbatim.
    Native(Value),
}

/// A tool the harness runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomToolParam {
    /// The name the model calls it by: 1 to 128 ASCII letters, digits, `_`
    /// or `-`.
    pub name: String,
    /// What the tool does. Omitted when empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// A JSON Schema for the input. Its top-level `type` must be `object`.
    pub input_schema: Value,
    /// A cache breakpoint after this definition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

/// How the model may use tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolChoiceParam {
    /// The model decides.
    Auto {
        /// `true` allows at most one tool call.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disable_parallel_tool_use: Option<bool>,
    },
    /// The model must call some tool. Rejected by the newest models.
    Any {
        /// `true` allows exactly one tool call.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disable_parallel_tool_use: Option<bool>,
    },
    /// The model must call the named tool. Rejected by the newest models.
    Tool {
        /// The tool's name.
        name: String,
        /// `true` allows exactly one tool call.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disable_parallel_tool_use: Option<bool>,
    },
    /// The model must not call a tool.
    None,
}

/// Thinking configuration.
///
/// Current models take [`Adaptive`](Self::Adaptive) and control depth with
/// [`OutputConfigParam::effort`]. [`Enabled`](Self::Enabled) with a token
/// budget is for older models; the newest reject it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ThinkingParam {
    /// The model decides when and how much to think.
    Adaptive {
        /// How much thinking text to return.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<ThinkingDisplay>,
    },
    /// Thinking with a fixed token budget, for models older than adaptive
    /// thinking.
    Enabled {
        /// At least 1,024 and less than `max_tokens`.
        budget_tokens: u32,
        /// How much thinking text to return.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<ThinkingDisplay>,
    },
    /// No thinking. Rejected by models whose thinking is always on.
    Disabled,
    /// Thinking only between tool calls (Claude Sonnet 5.5). Takes no other
    /// field.
    BetweenTools,
}

/// How much thinking text the response carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingDisplay {
    /// A readable summary of the reasoning.
    Summarized,
    /// Empty thinking text; the signature still carries the reasoning.
    Omitted,
}

/// Output settings.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OutputConfigParam {
    /// How much effort to spend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// Any other output settings, such as `format` or `task_budget`, sent
    /// verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// An effort level for `output_config.effort`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    /// Low effort.
    Low,
    /// Medium effort.
    Medium,
    /// High effort.
    High,
    /// Extra-high effort.
    Xhigh,
    /// Maximum effort.
    Max,
}

// jscpd:ignore-start The wire enum needs its own exhaustive From, as the protocol's has (#778).
impl From<Effort> for ReasoningEffort {
    fn from(effort: Effort) -> Self {
        match effort {
            Effort::Low => Self::Low,
            Effort::Medium => Self::Medium,
            Effort::High => Self::High,
            Effort::Xhigh => Self::Xhigh,
            Effort::Max => Self::Max,
        }
    }
}
// jscpd:ignore-end

/// A complete, non-streaming response, and the shape a stream's
/// `message_start` event carries before its content arrives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// The response id, such as `msg_...`.
    pub id: String,
    /// Always [`Role::Assistant`].
    pub role: Role,
    /// The content blocks, in order.
    #[serde(default)]
    pub content: Vec<ContentBlock>,
    /// The model that answered.
    pub model: String,
    /// Why generation stopped. `None` only at the start of a stream.
    #[serde(default)]
    pub stop_reason: Option<StopReason>,
    /// The stop sequence that ended generation, if one did.
    #[serde(default)]
    pub stop_sequence: Option<String>,
    /// Details for a `refusal`, `None` for every other stop reason.
    #[serde(default)]
    pub stop_details: Option<StopDetails>,
    /// Token usage.
    #[serde(default)]
    pub usage: Usage,
    /// Every other field, such as `type`, `container` or `diagnostics`,
    /// verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A content block in a response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    /// Text, with any citations.
    Text(TextBlock),
    /// Thinking, with the signature that authenticates it.
    Thinking(ThinkingBlock),
    /// Thinking the API returned encrypted.
    RedactedThinking(RedactedThinkingBlock),
    /// A call to a tool the harness runs.
    ToolUse(ToolUseBlock),
    /// A call to a tool the provider runs.
    ServerToolUse(ToolUseBlock),
    /// Any other block, such as a server-tool result, as raw JSON with its
    /// own `type` field.
    #[serde(untagged)]
    Other(Value),
}

/// A text block in a response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextBlock {
    /// The text.
    pub text: String,
    /// Citations, each the provider's own JSON. `None` when the text cites
    /// nothing.
    #[serde(default)]
    pub citations: Option<Vec<Value>>,
    /// Any other fields, verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A thinking block in a response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingBlock {
    /// The thinking text, empty when display is `omitted`.
    pub thinking: String,
    /// The signature to send back with the block.
    pub signature: String,
    /// Any other fields, verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// An encrypted thinking block in a response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedThinkingBlock {
    /// The encrypted thinking, to send back unchanged.
    pub data: String,
    /// Any other fields, verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A tool call in a response, to a harness tool or a server tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolUseBlock {
    /// The call id.
    pub id: String,
    /// The tool's name.
    pub name: String,
    /// The arguments.
    pub input: Value,
    /// Who made the call. The API reports a direct call as
    /// `{"type": "direct"}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<Caller>,
    /// The toolset the tool belongs to, for a toolset member call such as
    /// one from the computer or browser toolset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolset_name: Option<String>,
    /// Any other fields, verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Why the model stopped.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The model finished its turn.
    EndTurn,
    /// The response reached `max_tokens` or the model's limit.
    MaxTokens,
    /// The model generated one of the request's stop sequences.
    StopSequence,
    /// The model called one or more tools.
    ToolUse,
    /// A long server-tool turn paused. Send the response back to continue.
    PauseTurn,
    /// Safety classifiers declined the request. See [`StopDetails`].
    Refusal,
    /// The conversation reached the model's context window.
    ModelContextWindowExceeded,
    /// A stop reason newer than this adapter, as the API spelled it.
    #[serde(untagged)]
    Other(String),
}

/// Why a response was refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopDetails {
    /// The detail kind, such as `"refusal"`.
    #[serde(rename = "type")]
    pub kind: String,
    /// The refusal category, such as `"cyber"`, when there is one.
    #[serde(default)]
    pub category: Option<String>,
    /// A human-readable explanation, when there is one.
    #[serde(default)]
    pub explanation: Option<String>,
    /// Any other fields, verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Token usage for a request.
///
/// Total input is `input_tokens` plus `cache_creation_input_tokens` plus
/// `cache_read_input_tokens`. In a stream, `message_delta` events carry
/// cumulative counts.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Usage {
    /// Input tokens neither read from nor written to the cache.
    #[serde(default)]
    pub input_tokens: u64,
    /// Output tokens, thinking included.
    #[serde(default)]
    pub output_tokens: u64,
    /// Input tokens written to the cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    /// Input tokens read from the cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u64>,
    /// Cache writes split by lifetime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation: Option<CacheCreation>,
    /// A breakdown of `output_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens_details: Option<OutputTokensDetails>,
    /// Server-tool requests made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_tool_use: Option<ServerToolUsage>,
    /// The tier that served the request: `"standard"`, `"priority"` or
    /// `"batch"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    /// The inference speed mode used: `"standard"` or `"fast"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<String>,
    /// Where inference ran, such as `"global"` or `"us"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_geo: Option<String>,
    /// Any other fields, verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Cache writes split by lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CacheCreation {
    /// Tokens written to five-minute entries.
    #[serde(default)]
    pub ephemeral_5m_input_tokens: u64,
    /// Tokens written to one-hour entries.
    #[serde(default)]
    pub ephemeral_1h_input_tokens: u64,
}

/// A breakdown of output tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OutputTokensDetails {
    /// Output tokens spent on reasoning, whether or not its text was
    /// returned.
    #[serde(default)]
    pub thinking_tokens: u64,
}

/// Server-tool request counts.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ServerToolUsage {
    /// Web search requests.
    #[serde(default)]
    pub web_search_requests: u64,
    /// Web fetch requests.
    #[serde(default)]
    pub web_fetch_requests: u64,
    /// Counts for other server tools, verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// An error response body, and the payload of a stream's `error` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    /// What went wrong.
    pub error: ApiError,
    /// The request id, when the API reports it in the body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Any other fields, such as `type`, verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The error inside an [`ErrorResponse`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    /// The error type, such as `"overloaded_error"`.
    #[serde(rename = "type")]
    pub kind: String,
    /// A human-readable message.
    pub message: String,
    /// Any other fields, verbatim.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Deserialize `value` as `T`, serialize it back, and check nothing
    /// changed.
    fn round_trips<T>(value: &Value) -> T
    where
        T: serde::de::DeserializeOwned + Serialize,
    {
        let typed: T = serde_json::from_value(value.clone()).expect("deserialize");
        let back = serde_json::to_value(&typed).expect("serialize");
        assert_eq!(&back, value);
        typed
    }

    #[test]
    fn a_full_response_round_trips() {
        let response = json!({
            "id": "msg_01",
            "type": "message",
            "role": "assistant",
            "model": "claude-opus-5-5",
            "content": [
                {"type": "thinking", "thinking": "", "signature": "EqQB"},
                {"type": "redacted_thinking", "data": "EmwK"},
                {"type": "text", "text": "Reading it.", "citations": null},
                {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search",
                 "input": {"query": "serde"}, "caller": {"type": "direct"}},
                {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1",
                 "content": [{"type": "web_search_result", "url": "https://serde.rs/",
                              "title": "Serde", "encrypted_content": "Eq"}]},
                {"type": "tool_use", "id": "toolu_1", "name": "read",
                 "input": {"path": "a.rs"}, "caller": {"type": "direct"}},
                {"type": "tool_use", "id": "toolu_2", "name": "left_click",
                 "input": {"coordinate": [10, 20]},
                 "caller": {"type": "code_execution_20260120", "tool_id": "srvtoolu_2"},
                 "toolset_name": "computer"},
                {"type": "hologram", "payload": [1, 2]},
            ],
            "stop_reason": "tool_use",
            "stop_sequence": null,
            "stop_details": null,
            "container": null,
            "usage": {
                "input_tokens": 12,
                "output_tokens": 40,
                "cache_creation_input_tokens": 100,
                "cache_read_input_tokens": 2000,
                "cache_creation": {"ephemeral_5m_input_tokens": 100, "ephemeral_1h_input_tokens": 0},
                "output_tokens_details": {"thinking_tokens": 25},
                "server_tool_use": {"web_search_requests": 1, "web_fetch_requests": 0},
                "service_tier": "standard",
                "speed": "fast",
                "inference_geo": "global",
            },
        });
        let message: Message = round_trips(&response);
        assert_eq!(message.stop_reason, Some(StopReason::ToolUse));
        assert_eq!(message.usage.cache_read_input_tokens, Some(2000));
        assert!(matches!(message.content[0], ContentBlock::Thinking(_)));
        assert!(matches!(
            message.content[1],
            ContentBlock::RedactedThinking(_)
        ));
        assert!(matches!(message.content[3], ContentBlock::ServerToolUse(_)));
        assert!(matches!(message.content[4], ContentBlock::Other(_)));
        let ContentBlock::ToolUse(call) = &message.content[5] else {
            panic!("expected a tool call");
        };
        assert_eq!(call.caller, Some(Caller::direct()));
        assert!(call.caller.as_ref().is_some_and(Caller::is_direct));
        assert_eq!(call.toolset_name, None);
        assert!(call.extra.is_empty());
        let ContentBlock::ToolUse(call) = &message.content[6] else {
            panic!("expected a tool call");
        };
        assert_eq!(
            call.caller,
            Some(Caller::server_tool("code_execution_20260120", "srvtoolu_2"))
        );
        assert_eq!(call.toolset_name.as_deref(), Some("computer"));
        assert!(call.extra.is_empty());
        assert!(matches!(message.content[7], ContentBlock::Other(_)));
        assert_eq!(message.usage.service_tier.as_deref(), Some("standard"));
        assert_eq!(message.usage.speed.as_deref(), Some("fast"));
        assert_eq!(message.usage.inference_geo.as_deref(), Some("global"));
        assert!(message.usage.extra.is_empty());
    }

    #[test]
    fn every_stop_reason_parses_and_unknown_ones_survive() {
        for (text, reason) in [
            ("end_turn", StopReason::EndTurn),
            ("max_tokens", StopReason::MaxTokens),
            ("stop_sequence", StopReason::StopSequence),
            ("tool_use", StopReason::ToolUse),
            ("pause_turn", StopReason::PauseTurn),
            ("refusal", StopReason::Refusal),
            (
                "model_context_window_exceeded",
                StopReason::ModelContextWindowExceeded,
            ),
            ("nap_time", StopReason::Other("nap_time".into())),
        ] {
            assert_eq!(round_trips::<StopReason>(&json!(text)), reason);
        }
    }

    #[test]
    fn a_refusal_keeps_its_details() {
        let details = json!({"type": "refusal", "category": "cyber", "explanation": null});
        let details: StopDetails = round_trips(&details);
        assert_eq!(details.category.as_deref(), Some("cyber"));
    }

    #[test]
    fn an_error_body_parses() {
        let body = json!({
            "type": "error",
            "error": {"type": "overloaded_error", "message": "Overloaded"},
            "request_id": "req_011",
        });
        let error: ErrorResponse = round_trips(&body);
        assert_eq!(error.error.kind, "overloaded_error");
        assert_eq!(error.request_id.as_deref(), Some("req_011"));
    }

    #[test]
    fn request_blocks_serialize_with_their_tags() {
        let blocks = vec![
            ContentBlockParam::Text(TextParam {
                text: "hi".into(),
                citations: vec![json!({"type": "char_location"})],
                cache_control: Some(CacheControl::one_hour()),
            }),
            ContentBlockParam::Thinking(ThinkingBlockParam {
                thinking: String::new(),
                signature: "sig".into(),
            }),
            ContentBlockParam::ToolUse(ToolUseParam {
                id: "toolu_1".into(),
                name: "read".into(),
                input: json!({}),
                caller: None,
                toolset_name: None,
                cache_control: None,
            }),
            ContentBlockParam::ToolResult(ToolResultParam {
                tool_use_id: "toolu_1".into(),
                content: vec![],
                is_error: true,
                toolset_name: None,
                cache_control: Some(CacheControl::ephemeral()),
            }),
            ContentBlockParam::ToolUse(ToolUseParam {
                id: "toolu_2".into(),
                name: "screenshot".into(),
                input: json!({}),
                caller: Some(Caller::server_tool("code_execution_20260120", "srvtoolu_1")),
                toolset_name: Some("computer".into()),
                cache_control: None,
            }),
            ContentBlockParam::ToolResult(ToolResultParam {
                tool_use_id: "toolu_2".into(),
                content: vec![ContentBlockParam::Text(TextParam::new("OK"))],
                is_error: false,
                toolset_name: Some("computer".into()),
                cache_control: None,
            }),
            ContentBlockParam::Raw(json!({"type": "redacted_thinking", "data": "Em"})),
        ];
        let value = serde_json::to_value(&blocks).expect("serialize");
        assert_eq!(
            value,
            json!([
                {"type": "text", "text": "hi", "citations": [{"type": "char_location"}],
                 "cache_control": {"type": "ephemeral", "ttl": "1h"}},
                {"type": "thinking", "thinking": "", "signature": "sig"},
                {"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}},
                {"type": "tool_result", "tool_use_id": "toolu_1", "is_error": true,
                 "cache_control": {"type": "ephemeral"}},
                {"type": "tool_use", "id": "toolu_2", "name": "screenshot", "input": {},
                 "caller": {"type": "code_execution_20260120", "tool_id": "srvtoolu_1"},
                 "toolset_name": "computer"},
                {"type": "tool_result", "tool_use_id": "toolu_2",
                 "content": [{"type": "text", "text": "OK"}], "toolset_name": "computer"},
                {"type": "redacted_thinking", "data": "Em"},
            ])
        );
        let back: Vec<ContentBlockParam> = serde_json::from_value(value).expect("deserialize");
        assert_eq!(back, blocks);
        let kinds: Vec<_> = back.iter().map(ContentBlockParam::kind).collect();
        assert_eq!(
            kinds,
            [
                Some("text"),
                Some("thinking"),
                Some("tool_use"),
                Some("tool_result"),
                Some("tool_use"),
                Some("tool_result"),
                Some("redacted_thinking"),
            ]
        );
    }

    #[test]
    fn request_settings_serialize_as_documented() {
        let mut request = MessagesRequest::new("claude-opus-5-5", 64_000);
        request
            .system
            .push(SystemBlockParam::Text(TextParam::new("Be brief.")));
        request.tools.push(ToolParam::Custom(CustomToolParam {
            name: "read".into(),
            description: String::new(),
            input_schema: json!({"type": "object"}),
            cache_control: None,
        }));
        request.tools.push(ToolParam::Native(
            json!({"type": "web_search_20260318", "name": "web_search"}),
        ));
        request.tool_choice = Some(ToolChoiceParam::Auto {
            disable_parallel_tool_use: Some(true),
        });
        request.thinking = Some(ThinkingParam::Adaptive {
            display: Some(ThinkingDisplay::Summarized),
        });
        request.output_config = Some(OutputConfigParam {
            effort: Some(Effort::Xhigh),
            extra: Map::new(),
        });
        request.stream = true;
        request
            .extra
            .insert("metadata".into(), json!({"user_id": "u-1"}));
        let value = round_trips::<MessagesRequest>(&serde_json::to_value(&request).expect("ser"));
        assert_eq!(value, request);
        assert_eq!(
            serde_json::to_string(&request).expect("serialize"),
            concat!(
                r#"{"model":"claude-opus-5-5","max_tokens":64000,"#,
                r#""system":[{"type":"text","text":"Be brief."}],"#,
                r#""tools":[{"name":"read","input_schema":{"type":"object"}},"#,
                r#"{"name":"web_search","type":"web_search_20260318"}],"#,
                r#""tool_choice":{"type":"auto","disable_parallel_tool_use":true},"#,
                r#""messages":[],"thinking":{"type":"adaptive","display":"summarized"},"#,
                r#""output_config":{"effort":"xhigh"},"stream":true,"#,
                r#""metadata":{"user_id":"u-1"}}"#,
            )
        );
        for (thinking, expected) in [
            (
                ThinkingParam::Enabled {
                    budget_tokens: 2048,
                    display: None,
                },
                json!({"type": "enabled", "budget_tokens": 2048}),
            ),
            (ThinkingParam::Disabled, json!({"type": "disabled"})),
            (
                ThinkingParam::BetweenTools,
                json!({"type": "between_tools"}),
            ),
        ] {
            assert_eq!(serde_json::to_value(thinking).expect("ser"), expected);
        }
        for (choice, expected) in [
            (
                ToolChoiceParam::Any {
                    disable_parallel_tool_use: None,
                },
                json!({"type": "any"}),
            ),
            (
                ToolChoiceParam::Tool {
                    name: "read".into(),
                    disable_parallel_tool_use: None,
                },
                json!({"type": "tool", "name": "read"}),
            ),
            (ToolChoiceParam::None, json!({"type": "none"})),
        ] {
            assert_eq!(serde_json::to_value(choice).expect("ser"), expected);
        }
    }
}
