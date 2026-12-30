//! Canonical content blocks.
//!
//! Owned by #51: Define canonical content blocks and the provider interface.
//!
//! A [`ContentBlock`] is one unit of model-visible content: text, reasoning,
//! a tool call or its result, an image, a document, a block a provider's own
//! server tool produced, or an [`OpaqueBlock`] holding anything Verona does
//! not model. Provider-native data that must survive a round trip (reasoning
//! signatures, encrypted reasoning, server-tool payloads, native citations)
//! is kept as the provider sent it instead of being flattened to text.
//!
//! # Provider-bound content
//!
//! Some content is valid only where it was produced (spec section 4.5). The
//! current example is signed reasoning: a provider accepts it back only after
//! the exact request prefix that preceded it. Such a block carries a
//! [`ProviderBinding`]. The rule an adapter applies is:
//!
//! > A provider-bound block is replayed only from its original entry, in its
//! > original epoch, to a model that can read it.
//!
//! The block records who can read it. Whether it sits in its original entry
//! and epoch is known to the caller, which tells the adapter per request item.
//! Only [`ReasoningBlock`] and [`OpaqueBlock`] can be bound: a copy keeps its
//! text and tool calls, so those are never bound.
//!
//! # Serialization
//!
//! Blocks serialize as JSON objects tagged by `type`. Round trips through
//! `serde_json` are lossless: deserializing what was serialized gives back an
//! equal value. Provider JSON held in [`serde_json::Value`] fields keeps every
//! field, although object keys come back in sorted order and integers beyond
//! the range of `u64` and `i64` come back as floating point.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_types::{
    BindingNamespace, MediaType, ModelId, ProviderFileId, ReasoningItemId, ServerToolCallId,
    ToolCallId, ToolName,
};

/// One unit of canonical content.
///
/// ```
/// use verona_content::block::ContentBlock;
///
/// let block = ContentBlock::text("Hello.");
/// let json = serde_json::to_string(&block)?;
/// assert_eq!(json, r#"{"type":"text","text":"Hello."}"#);
/// assert_eq!(serde_json::from_str::<ContentBlock>(&json)?, block);
/// # Ok::<(), serde_json::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    /// Plain text, with any citations the provider attached.
    Text(TextBlock),
    /// Model reasoning, possibly with an opaque signature or encrypted state.
    Reasoning(ReasoningBlock),
    /// A request from the model to run a tool the harness provides.
    ToolCall(ToolCallBlock),
    /// The harness's answer to a [`ToolCallBlock`].
    ToolResult(ToolResultBlock),
    /// An image.
    Image(ImageBlock),
    /// A document, such as a PDF or a plain-text file.
    Document(DocumentBlock),
    /// A call to a tool the provider runs on its own servers, such as web
    /// search.
    ServerToolCall(ServerToolCallBlock),
    /// The result of a provider-run tool.
    ServerToolResult(ServerToolResultBlock),
    /// Provider-native content Verona does not model, kept verbatim.
    Opaque(OpaqueBlock),
}

impl ContentBlock {
    /// A text block with no citations.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(TextBlock::new(text))
    }

    /// The `type` tag this block serializes with, such as `"tool_call"`.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Text(_) => "text",
            Self::Reasoning(_) => "reasoning",
            Self::ToolCall(_) => "tool_call",
            Self::ToolResult(_) => "tool_result",
            Self::Image(_) => "image",
            Self::Document(_) => "document",
            Self::ServerToolCall(_) => "server_tool_call",
            Self::ServerToolResult(_) => "server_tool_result",
            Self::Opaque(_) => "opaque",
        }
    }

    /// The binding that limits where this block may be replayed, if any.
    #[must_use]
    pub const fn binding(&self) -> Option<&ProviderBinding> {
        match self {
            Self::Reasoning(block) => block.binding.as_ref(),
            Self::Opaque(block) => block.binding.as_ref(),
            Self::Text(_)
            | Self::ToolCall(_)
            | Self::ToolResult(_)
            | Self::Image(_)
            | Self::Document(_)
            | Self::ServerToolCall(_)
            | Self::ServerToolResult(_) => None,
        }
    }

    /// Whether this block is provider-bound (spec section 4.5).
    #[must_use]
    pub const fn is_provider_bound(&self) -> bool {
        self.binding().is_some()
    }
}

impl From<TextBlock> for ContentBlock {
    fn from(block: TextBlock) -> Self {
        Self::Text(block)
    }
}

impl From<ReasoningBlock> for ContentBlock {
    fn from(block: ReasoningBlock) -> Self {
        Self::Reasoning(block)
    }
}

impl From<ToolCallBlock> for ContentBlock {
    fn from(block: ToolCallBlock) -> Self {
        Self::ToolCall(block)
    }
}

impl From<ToolResultBlock> for ContentBlock {
    fn from(block: ToolResultBlock) -> Self {
        Self::ToolResult(block)
    }
}

impl From<ImageBlock> for ContentBlock {
    fn from(block: ImageBlock) -> Self {
        Self::Image(block)
    }
}

impl From<DocumentBlock> for ContentBlock {
    fn from(block: DocumentBlock) -> Self {
        Self::Document(block)
    }
}

impl From<ServerToolCallBlock> for ContentBlock {
    fn from(block: ServerToolCallBlock) -> Self {
        Self::ServerToolCall(block)
    }
}

impl From<ServerToolResultBlock> for ContentBlock {
    fn from(block: ServerToolResultBlock) -> Self {
        Self::ServerToolResult(block)
    }
}

impl From<OpaqueBlock> for ContentBlock {
    fn from(block: OpaqueBlock) -> Self {
        Self::Opaque(block)
    }
}

/// Marks a block as provider-bound: valid only in the position where it was
/// produced, and readable only by the provider (and model) that produced it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProviderBinding {
    /// The provider that produced the block, such as `"anthropic"`: a
    /// binding namespace, not a provider's registration key.
    pub provider: BindingNamespace,
    /// The model that produced the block, when only that model can read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
}

impl ProviderBinding {
    /// A binding to `provider`, readable by any of its models.
    #[must_use]
    pub fn provider(provider: impl Into<BindingNamespace>) -> Self {
        Self {
            provider: provider.into(),
            model: None,
        }
    }

    /// A binding to one model of `provider`.
    #[must_use]
    pub fn model(provider: impl Into<BindingNamespace>, model: impl Into<ModelId>) -> Self {
        Self {
            provider: provider.into(),
            model: Some(model.into()),
        }
    }

    /// Whether a request to `model` at `provider` can read the bound block.
    ///
    /// This checks only the reader. Whether the block is still in its original
    /// entry and epoch is the caller's half of the rule.
    #[must_use]
    pub fn readable_by(&self, provider: &BindingNamespace, model: &ModelId) -> bool {
        &self.provider == provider && self.model.as_ref().is_none_or(|bound| bound == model)
    }
}

/// Provider-native JSON kept verbatim, with the provider that can read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativePayload {
    /// The provider whose format `value` is in, such as `"openai"`: a
    /// binding namespace, not a provider's registration key.
    pub provider: BindingNamespace,
    /// The provider's JSON, exactly as received.
    pub value: Value,
}

/// Plain text.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TextBlock {
    /// The text.
    pub text: String,
    /// Sources the provider cited for this text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<Citation>,
    /// Fields of the provider's message around this text that the same
    /// provider asks to get back, such as the `phase` of an OpenAI message
    /// (#1268). They label the text and do not bind it, so a copy keeps them.
    /// The text is complete without them, so an adapter for another provider
    /// sends the text alone and records no omission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<NativePayload>,
}

impl TextBlock {
    /// A text block with no citations.
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }
}

/// A source the model cited for a span of its text.
///
/// The portable fields describe the source for display and for other
/// providers. When the provider's own citation carries more (an encrypted
/// index, offsets into its own output), [`Citation::native`] keeps it so the
/// same provider gets it back unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Citation {
    /// What was cited.
    pub target: CitationTarget,
    /// The quoted source text, when the provider reports it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cited_text: Option<String>,
    /// The title of the cited source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The provider's citation, verbatim, for exact replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<NativePayload>,
}

/// What a [`Citation`] points at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CitationTarget {
    /// A document that was part of the request.
    Document {
        /// Position of the document among the request's documents, from zero.
        index: u32,
        /// The cited part of the document, when the provider reports one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        range: Option<CitationRange>,
    },
    /// A web page.
    Url {
        /// The page's address.
        url: String,
    },
    /// A file in a provider's file store.
    File {
        /// The provider's file id.
        file_id: ProviderFileId,
    },
    /// A target Verona does not model. [`Citation::native`] holds the details.
    Other,
}

/// A span within a cited document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CitationRange {
    /// What `start` and `end` count.
    pub unit: RangeUnit,
    /// First unit of the span.
    pub start: u64,
    /// End of the span, exclusive.
    pub end: u64,
}

/// The unit a [`CitationRange`] counts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RangeUnit {
    /// Characters of a text document.
    Chars,
    /// Pages of a paged document such as a PDF.
    Pages,
    /// Content blocks of a document made of blocks.
    Blocks,
}

/// Model reasoning.
///
/// Readable reasoning sits in [`text`](Self::text) or, when the provider
/// returns it as separate summary parts, in [`summary`](Self::summary).
/// Either may be empty when the provider hides its reasoning. The opaque
/// state a provider needs to verify or resume the reasoning sits in
/// [`signature`](Self::signature) or [`encrypted`](Self::encrypted); a block
/// with either is normally provider-bound.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ReasoningBlock {
    /// Reasoning text as the provider exposed it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Reasoning summary parts, in order, for providers that summarize.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub summary: Vec<String>,
    /// An opaque signature that authenticates `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// Encrypted reasoning the provider can decrypt when it is sent back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<String>,
    /// The id of this reasoning item. Recorded blocks call it `provider_id`.
    #[serde(
        rename = "provider_id",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub item_id: Option<ReasoningItemId>,
    /// The provider's final replay item, including part order and native fields.
    /// Older recordings contain only the canonical fields above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<NativePayload>,
    /// Where this reasoning may be replayed, if it is provider-bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<ProviderBinding>,
}

/// A request from the model to run a tool the harness provides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallBlock {
    /// The call id. Its [`ToolResultBlock`] refers to it.
    pub id: ToolCallId,
    /// The tool's name.
    pub name: ToolName,
    /// The arguments.
    ///
    /// When the model's argument text was not valid JSON, the decoder keeps
    /// that text as a JSON string so that nothing is lost, and the harness
    /// reports the problem in the tool result.
    pub arguments: Value,
    /// The toolset this tool belongs to, when the provider groups tools into
    /// toolsets, such as Anthropic's `"computer"` toolset. The provider may
    /// require it on the call's result too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolset: Option<String>,
    /// The server tool whose code made this call. `None` when the model
    /// called the tool directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<ToolCaller>,
}

impl ToolCallBlock {
    /// A direct call to a tool outside any toolset.
    #[must_use]
    pub fn new(id: impl Into<ToolCallId>, name: impl Into<ToolName>, arguments: Value) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments,
            toolset: None,
            caller: None,
        }
    }
}

/// The provider-run tool that made a tool call from inside its own code, as
/// in programmatic tool calling, where code execution calls the harness's
/// tools.
///
/// A call the model makes directly has no caller.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ToolCaller {
    /// The provider's type for the calling tool, such as
    /// `"code_execution_20260120"`.
    pub tool_type: String,
    /// The id of the calling tool's [`ServerToolCallBlock`].
    pub call_id: ServerToolCallId,
}

/// The harness's answer to a tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResultBlock {
    /// The id of the [`ToolCallBlock`] this answers.
    pub call_id: ToolCallId,
    /// The result content, usually text and sometimes images or documents.
    pub content: Vec<ContentBlock>,
    /// Whether the tool failed. The content then describes the failure.
    #[serde(default)]
    pub is_error: bool,
}

impl ToolResultBlock {
    /// A successful result.
    #[must_use]
    pub fn new(call_id: impl Into<ToolCallId>, content: Vec<ContentBlock>) -> Self {
        Self {
            call_id: call_id.into(),
            content,
            is_error: false,
        }
    }

    /// A failed result whose content explains the failure.
    #[must_use]
    pub fn error(call_id: impl Into<ToolCallId>, content: Vec<ContentBlock>) -> Self {
        Self {
            call_id: call_id.into(),
            content,
            is_error: true,
        }
    }
}

/// An image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageBlock {
    /// Where the image's bytes come from.
    pub source: MediaSource,
}

/// A document, such as a PDF or a plain-text file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentBlock {
    /// Where the document's content comes from.
    pub source: MediaSource,
    /// A title shown to the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Context about the document shown to the model, such as where it came
    /// from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// Whether the model may cite this document.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enable_citations: bool,
}

/// Where an image's or document's content comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaSource {
    /// Inline bytes, base64-encoded.
    Base64 {
        /// The IANA media type, such as `image/png` or `application/pdf`.
        ///
        /// Read leniently: blocks recorded before this field had a type may
        /// hold text that does not validate, and must still load and keep
        /// their bytes. Such a value matches no media type. See
        /// [`MediaType::deserialize_recorded`].
        #[serde(deserialize_with = "MediaType::deserialize_recorded")]
        media_type: MediaType,
        /// The base64-encoded bytes.
        data: String,
    },
    /// Inline text. Valid for documents only.
    Text {
        /// The IANA media type, such as `text/plain`.
        ///
        /// Read leniently, as [`MediaSource::Base64`]'s is.
        #[serde(deserialize_with = "MediaType::deserialize_recorded")]
        media_type: MediaType,
        /// The text.
        text: String,
    },
    /// A URL the provider fetches.
    Url {
        /// The address.
        url: String,
    },
    /// A file already uploaded to a provider's file store.
    File {
        /// The provider holding the file: a binding namespace, not a
        /// provider's registration key.
        provider: BindingNamespace,
        /// The provider's file id.
        file_id: ProviderFileId,
    },
}

/// A call to a tool the provider runs on its own servers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerToolCallBlock {
    /// The provider that ran the tool: a binding namespace, not a
    /// provider's registration key.
    pub provider: BindingNamespace,
    /// The provider's call id. The matching result refers to it.
    pub id: ServerToolCallId,
    /// The tool's name, such as `"web_search"`.
    pub name: ToolName,
    /// The tool's input, verbatim.
    pub input: Value,
    /// The server tool whose code made this call. `None` when the model
    /// called the tool directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<ToolCaller>,
}

/// The result of a provider-run tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerToolResultBlock {
    /// The provider that ran the tool: a binding namespace, not a
    /// provider's registration key.
    pub provider: BindingNamespace,
    /// The id of the [`ServerToolCallBlock`] this answers.
    pub call_id: ServerToolCallId,
    /// The provider's type name for this result, such as
    /// `"web_search_tool_result"`.
    pub result_type: String,
    /// The result, verbatim.
    pub content: Value,
    /// The server tool whose code made the call this answers. `None` when
    /// the model called the tool directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<ToolCaller>,
}

/// Provider-native content Verona does not model, kept verbatim.
///
/// ```
/// use serde_json::json;
/// use verona_content::block::{ContentBlock, OpaqueBlock};
///
/// let raw = json!({"type": "future_block", "payload": {"x": 1}, "new_field": true});
/// let block = ContentBlock::from(OpaqueBlock::new("anthropic", raw.clone()));
/// let back: ContentBlock = serde_json::from_str(&serde_json::to_string(&block)?)?;
/// let ContentBlock::Opaque(opaque) = back else { unreachable!() };
/// assert_eq!(opaque.raw, raw);
/// # Ok::<(), serde_json::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpaqueBlock {
    /// The provider whose format `raw` is in: a binding namespace, not a
    /// provider's registration key.
    pub provider: BindingNamespace,
    /// The provider's JSON for the block, exactly as received.
    pub raw: Value,
    /// Where this block may be replayed, if it is provider-bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<ProviderBinding>,
}

impl OpaqueBlock {
    /// An unbound opaque block.
    #[must_use]
    pub fn new(provider: impl Into<BindingNamespace>, raw: Value) -> Self {
        Self {
            provider: provider.into(),
            raw,
            binding: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Serialize, deserialize, and check the value and its JSON both survive.
    fn round_trip(block: &ContentBlock) {
        let json = serde_json::to_string(block).expect("serialize");
        let back: ContentBlock = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(&back, block, "value changed through {json}");
        let again = serde_json::to_string(&back).expect("serialize again");
        assert_eq!(again, json, "JSON changed on the second trip");
    }

    fn citation() -> Citation {
        Citation {
            target: CitationTarget::Document {
                index: 0,
                range: Some(CitationRange {
                    unit: RangeUnit::Chars,
                    start: 4,
                    end: 19,
                }),
            },
            cited_text: Some("the cited words".into()),
            title: Some("Notes".into()),
            native: Some(NativePayload {
                provider: "anthropic".into(),
                value: json!({"type": "char_location", "start_char_index": 4}),
            }),
        }
    }

    fn citations() -> Vec<Citation> {
        vec![
            citation(),
            Citation {
                target: CitationTarget::Url {
                    url: "https://example.com/".into(),
                },
                cited_text: None,
                title: None,
                native: None,
            },
            Citation {
                target: CitationTarget::File {
                    file_id: "file_1".into(),
                },
                cited_text: None,
                title: None,
                native: None,
            },
            Citation {
                target: CitationTarget::Other,
                cited_text: None,
                title: None,
                native: Some(NativePayload {
                    provider: "openai".into(),
                    value: json!({"type": "container_file_citation"}),
                }),
            },
        ]
    }

    /// Text that keeps a field of the provider's message around it.
    fn phased_text() -> TextBlock {
        TextBlock {
            native: Some(NativePayload {
                provider: "openai".into(),
                value: json!({"phase": "commentary"}),
            }),
            ..TextBlock::new("Looking.")
        }
    }

    fn caller() -> ToolCaller {
        ToolCaller {
            tool_type: "code_execution_20260120".into(),
            call_id: "srvtoolu_0".into(),
        }
    }

    /// Calls made from inside a server tool's code, and a toolset member.
    fn called_blocks() -> Vec<ContentBlock> {
        vec![
            ToolCallBlock {
                toolset: Some("computer".into()),
                caller: Some(caller()),
                ..ToolCallBlock::new("call_3", "screenshot", json!({}))
            }
            .into(),
            ServerToolCallBlock {
                provider: "anthropic".into(),
                id: "srvtoolu_2".into(),
                name: "web_search".into(),
                input: json!({"query": "serde flatten"}),
                caller: Some(caller()),
            }
            .into(),
            ServerToolResultBlock {
                provider: "anthropic".into(),
                call_id: "srvtoolu_2".into(),
                result_type: "web_search_tool_result".into(),
                content: json!([]),
                caller: Some(caller()),
            }
            .into(),
        ]
    }

    fn every_block() -> Vec<ContentBlock> {
        let mut blocks = vec![
            ContentBlock::text("plain"),
            TextBlock {
                text: "cited".into(),
                citations: citations(),
                ..TextBlock::default()
            }
            .into(),
            phased_text().into(),
            ReasoningBlock {
                text: "First, read the file.".into(),
                signature: Some("sig-abc".into()),
                binding: Some(ProviderBinding::model("anthropic", "claude-opus-5-5")),
                ..ReasoningBlock::default()
            }
            .into(),
            ReasoningBlock {
                summary: vec!["Part one.".into(), "Part two.".into()],
                encrypted: Some("gAAAA".into()),
                item_id: Some("rs_1".into()),
                binding: Some(ProviderBinding::provider("openai")),
                ..ReasoningBlock::default()
            }
            .into(),
            ReasoningBlock::default().into(),
            ToolCallBlock::new("call_1", "read", json!({"path": "a.rs", "limit": 2.5})).into(),
            ToolCallBlock::new("call_2", "read", json!("{not json")).into(),
            ToolResultBlock::new("call_1", vec![ContentBlock::text("fn main() {}")]).into(),
            ToolResultBlock::error(
                "call_2",
                vec![
                    ContentBlock::text("bad arguments"),
                    ImageBlock {
                        source: MediaSource::Url {
                            url: "https://example.com/a.png".into(),
                        },
                    }
                    .into(),
                ],
            )
            .into(),
            ImageBlock {
                source: MediaSource::Base64 {
                    media_type: MediaType::IMAGE_PNG,
                    data: "iVBORw0KGgo=".into(),
                },
            }
            .into(),
            DocumentBlock {
                source: MediaSource::Text {
                    media_type: MediaType::TEXT_PLAIN,
                    text: "Some notes.".into(),
                },
                title: Some("Notes".into()),
                context: Some("From the user".into()),
                enable_citations: true,
            }
            .into(),
            DocumentBlock {
                source: MediaSource::File {
                    provider: "anthropic".into(),
                    file_id: "file_2".into(),
                },
                title: None,
                context: None,
                enable_citations: false,
            }
            .into(),
            ServerToolCallBlock {
                provider: "anthropic".into(),
                id: "srvtoolu_1".into(),
                name: "web_search".into(),
                input: json!({"query": "rust serde"}),
                caller: None,
            }
            .into(),
            ServerToolResultBlock {
                provider: "anthropic".into(),
                call_id: "srvtoolu_1".into(),
                result_type: "web_search_tool_result".into(),
                content: json!([{"type": "web_search_result", "encrypted_content": "Eq..."}]),
                caller: None,
            }
            .into(),
            OpaqueBlock::new("openai", json!({"type": "compaction", "id": "cmp_1"})).into(),
            OpaqueBlock {
                provider: "anthropic".into(),
                raw: json!({"type": "redacted_thinking", "data": "EmwK"}),
                binding: Some(ProviderBinding::provider("anthropic")),
            }
            .into(),
        ];
        blocks.extend(called_blocks());
        blocks
    }

    #[test]
    fn every_block_round_trips() {
        let blocks = every_block();
        let kinds: std::collections::BTreeSet<_> = blocks.iter().map(ContentBlock::kind).collect();
        assert_eq!(kinds.len(), 9, "the fixture covers every variant");
        for block in &blocks {
            round_trip(block);
        }
    }

    #[test]
    fn kind_matches_the_serialized_tag() {
        for block in every_block() {
            let value = serde_json::to_value(&block).expect("serialize");
            assert_eq!(value["type"], block.kind());
        }
    }

    #[test]
    fn opaque_keeps_unknown_fields() {
        let raw = json!({
            "type": "brand_new_block",
            "nested": {"deep": [1, 2, {"three": null}], "flag": true},
            "big": 18_446_744_073_709_551_615_u64,
            "negative": -9_223_372_036_854_775_808_i64,
            "fraction": 0.1,
            "unicode": "na\u{ef}ve \u{1f980}",
        });
        let block = ContentBlock::from(OpaqueBlock::new("acme", raw.clone()));
        round_trip(&block);
        let back: ContentBlock =
            serde_json::from_str(&serde_json::to_string(&block).expect("serialize"))
                .expect("deserialize");
        let ContentBlock::Opaque(opaque) = back else {
            panic!("expected an opaque block");
        };
        assert_eq!(opaque.raw, raw);
        assert_eq!(opaque.provider.as_str(), "acme");
    }

    #[test]
    fn native_citation_keeps_unknown_fields() {
        let mut cited = citation();
        cited.native = Some(NativePayload {
            provider: "anthropic".into(),
            value: json!({"type": "web_search_result_location", "encrypted_index": "Eo8B", "later": [1]}),
        });
        round_trip(
            &TextBlock {
                text: "x".into(),
                citations: vec![cited],
                ..TextBlock::default()
            }
            .into(),
        );
    }

    #[test]
    fn wire_shape_is_stable() {
        // Text with nothing from its provider is written as it always was.
        assert_eq!(
            serde_json::to_string(&ContentBlock::text("Looking.")).expect("serialize"),
            r#"{"type":"text","text":"Looking."}"#
        );
        assert_eq!(
            serde_json::to_value(ContentBlock::from(phased_text())).expect("serialize"),
            json!({
                "type": "text",
                "text": "Looking.",
                "native": {"provider": "openai", "value": {"phase": "commentary"}},
            })
        );
        let block = ContentBlock::from(ToolCallBlock::new("c1", "read", json!({"path": "a"})));
        assert_eq!(
            serde_json::to_value(&block).expect("serialize"),
            json!({"type": "tool_call", "id": "c1", "name": "read", "arguments": {"path": "a"}})
        );
        let block = ContentBlock::from(ToolCallBlock {
            toolset: Some("browser".into()),
            caller: Some(caller()),
            ..ToolCallBlock::new("c2", "navigate", json!({}))
        });
        assert_eq!(
            serde_json::to_value(&block).expect("serialize"),
            json!({
                "type": "tool_call",
                "id": "c2",
                "name": "navigate",
                "arguments": {},
                "toolset": "browser",
                "caller": {"tool_type": "code_execution_20260120", "call_id": "srvtoolu_0"},
            })
        );
        let block = ContentBlock::from(ReasoningBlock {
            text: "hmm".into(),
            signature: Some("s".into()),
            binding: Some(ProviderBinding::provider("anthropic")),
            ..ReasoningBlock::default()
        });
        assert_eq!(
            serde_json::to_value(&block).expect("serialize"),
            json!({
                "type": "reasoning",
                "text": "hmm",
                "signature": "s",
                "binding": {"provider": "anthropic"},
            })
        );
    }

    /// The call ids are typed, but blocks written before they were still
    /// read, and new blocks are written byte for byte as before.
    #[test]
    fn typed_call_ids_keep_the_json_of_plain_strings() {
        let caller = ToolCaller {
            tool_type: "code_execution_20260120".into(),
            call_id: ServerToolCallId::new("srvtoolu_0"),
        };
        let cases = [
            (
                ContentBlock::from(ToolCallBlock {
                    caller: Some(caller.clone()),
                    ..ToolCallBlock::new("toolu_1", "read", json!({"path": "a.rs"}))
                }),
                r#"{"type":"tool_call","id":"toolu_1","name":"read","arguments":{"path":"a.rs"},"caller":{"tool_type":"code_execution_20260120","call_id":"srvtoolu_0"}}"#,
            ),
            (
                ToolResultBlock::new("toolu_1", vec![ContentBlock::text("fn main() {}")]).into(),
                r#"{"type":"tool_result","call_id":"toolu_1","content":[{"type":"text","text":"fn main() {}"}],"is_error":false}"#,
            ),
            (
                ServerToolCallBlock {
                    provider: "anthropic".into(),
                    id: ServerToolCallId::new("srvtoolu_1"),
                    name: "web_search".into(),
                    input: json!({"query": "rust"}),
                    caller: Some(caller),
                }
                .into(),
                r#"{"type":"server_tool_call","provider":"anthropic","id":"srvtoolu_1","name":"web_search","input":{"query":"rust"},"caller":{"tool_type":"code_execution_20260120","call_id":"srvtoolu_0"}}"#,
            ),
        ];
        for (block, recorded) in cases {
            assert_eq!(serde_json::to_string(&block).expect("serialize"), recorded);
            assert_eq!(
                serde_json::from_str::<ContentBlock>(recorded).expect("deserialize"),
                block
            );
        }
    }

    #[test]
    fn recorded_reasoning_and_file_ids_keep_their_bytes() {
        for json in [
            r#"{"type":"reasoning"}"#,
            r#"{"type":"reasoning","provider_id":"rs_1"}"#,
            r#"{"type":"reasoning","provider_id":""}"#,
            r#"{"type":"reasoning","provider_id":" Ω:\n\"/7 "}"#,
            r#"{"type":"image","source":{"kind":"file","provider":"openai","file_id":" Ω:\n\"/7 "}}"#,
            r#"{"type":"text","text":"x","citations":[{"target":{"kind":"file","file_id":" Ω:\n\"/7 "}}]}"#,
        ] {
            let block: ContentBlock = serde_json::from_str(json).expect("a recorded block loads");
            assert_eq!(serde_json::to_string(&block).expect("serialize"), json);
        }
    }

    #[test]
    fn recorded_bindings_keep_their_bytes() {
        for json in [
            r#"{"type":"reasoning","binding":{"provider":"anthropic"}}"#,
            r#"{"type":"reasoning","binding":{"provider":"anthropic","model":"model-a"}}"#,
            r#"{"type":"reasoning","binding":{"provider":"openai","model":""}}"#,
            r#"{"type":"opaque","provider":"openai","raw":{},"binding":{"provider":"openai","model":" Ω:\n\"/7 "}}"#,
        ] {
            let block: ContentBlock = serde_json::from_str(json).expect("a recorded block loads");
            assert_eq!(serde_json::to_string(&block).expect("serialize"), json);
        }
    }

    #[test]
    fn recorded_media_types_keep_their_bytes() {
        let recorded = [
            r#"{"type":"image","source":{"kind":"base64","media_type":"image/PNG","data":"iVBORw0KGgo="}}"#,
            r#"{"type":"image","source":{"kind":"base64","media_type":"png","data":"iVBORw0KGgo="}}"#,
            r#"{"type":"document","source":{"kind":"text","media_type":"Text/Plain; charset=utf-8","text":"x"}}"#,
            r#"{"type":"document","source":{"kind":"text","media_type":"","text":"x"}}"#,
        ];
        for json in recorded {
            let block: ContentBlock = serde_json::from_str(json).expect("a recorded block loads");
            assert_eq!(serde_json::to_string(&block).expect("serialize"), json);
            round_trip(&block);
        }
        let block: ContentBlock = serde_json::from_str(recorded[1]).expect("deserialize");
        let ContentBlock::Image(ImageBlock {
            source: MediaSource::Base64 { media_type, .. },
        }) = block
        else {
            panic!("expected a base64 image");
        };
        assert_eq!(media_type.as_str(), "png");
        assert_eq!(media_type.essence(), None);
        assert!(!media_type.is(&MediaType::IMAGE_PNG));
    }

    #[test]
    fn missing_optional_fields_take_defaults() {
        let block: ContentBlock =
            serde_json::from_value(json!({"type": "tool_result", "call_id": "c", "content": []}))
                .expect("deserialize");
        assert_eq!(block, ToolResultBlock::new("c", vec![]).into());
        let block: ContentBlock =
            serde_json::from_value(json!({"type": "reasoning"})).expect("deserialize");
        assert_eq!(block, ReasoningBlock::default().into());
    }

    #[test]
    fn unknown_block_type_is_an_error() {
        let result = serde_json::from_value::<ContentBlock>(json!({"type": "hologram"}));
        assert!(result.is_err());
    }

    #[test]
    fn only_reasoning_and_opaque_blocks_can_be_bound() {
        for block in every_block() {
            let can_bind = matches!(block, ContentBlock::Reasoning(_) | ContentBlock::Opaque(_));
            if !can_bind {
                assert!(!block.is_provider_bound(), "{} is bound", block.kind());
            }
        }
        let bound = ContentBlock::from(OpaqueBlock {
            provider: "anthropic".into(),
            raw: json!({}),
            binding: Some(ProviderBinding::provider("anthropic")),
        });
        assert!(bound.is_provider_bound());
        assert!(!ContentBlock::from(ReasoningBlock::default()).is_provider_bound());
    }

    #[test]
    fn binding_readers() {
        let bound = ModelId::new("model-a");
        let any_model = ProviderBinding::provider("anthropic");
        assert!(any_model.readable_by(&verona_types::ANTHROPIC_NAMESPACE, &bound));
        assert!(!any_model.readable_by(&verona_types::OPENAI_NAMESPACE, &bound));

        let one_model = ProviderBinding::model("anthropic", bound.clone());
        assert!(one_model.readable_by(&verona_types::ANTHROPIC_NAMESPACE, &bound));
        let other = ModelId::new("model-b");
        assert!(!one_model.readable_by(&verona_types::ANTHROPIC_NAMESPACE, &other));
    }
}
