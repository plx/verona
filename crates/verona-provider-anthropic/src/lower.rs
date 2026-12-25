//! Lowering a canonical request to a Messages API request.
//!
//! Owned by #75: Anthropic: wire types and request lowering.
//!
//! [`lower`] turns a [`CanonicalRequest`] into a [`LoweredRequest`]: the exact
//! `POST /v1/messages` body, byte for byte as it will be sent, the headers
//! that are part of its meaning, a [`SourceMap`] from every system block,
//! tool and content block in the body back to the request element it came
//! from, and a [`Transformation`] for every material change. It does no I/O.
//!
//! # What it does
//!
//! - **Preamble.** System blocks become the top-level `system` array and tool
//!   definitions become `tools`. Native tools whose provider is
//!   [`ANTHROPIC_NAMESPACE`] are sent verbatim.
//! - **Messages.** Items become messages, and consecutive items that lower to
//!   the same role share one message, so all the results for one assistant
//!   turn's tool calls go in a single user message. System items become
//!   mid-conversation `system` messages where the model and their position
//!   allow, and user text otherwise (recorded as
//!   [`Change::Converted`]).
//! - **Provider-bound content.** Thinking blocks are replayed unchanged, text
//!   and signature alike, but only from an item in its original entry and
//!   epoch and to a model that can read them (spec section 4.5). Every
//!   omission is recorded.
//! - **Unfinished server tool calls.** The API runs a server tool call that
//!   has no result yet only while its turn is open and its tool is declared,
//!   and rejects the request otherwise. Such a call is left out, recorded.
//! - **Cache breakpoints** become `cache_control` on the last block of the
//!   marked element that can carry one. At most [`MAX_CACHE_BREAKPOINTS`]
//!   are sent, and one-hour breakpoints come before five-minute ones; extra
//!   or out-of-order breakpoints are dropped or shortened, and recorded.
//! - **Reasoning controls** become `thinking` and `output_config.effort`.
//!   See [`lower`] for the mapping.
//! - **Extras.** The request's `"anthropic"` extras are sent as top-level
//!   fields, except `betas`, which becomes the `anthropic-beta` header.
//!
//! # What it rejects
//!
//! Requests that break the provider-neutral rules
//! ([`CanonicalRequest::validate`]) fail with [`Rejection::Protocol`]. So do
//! requests that break the Messages API's tool-result adjacency rule: every
//! `tool_use` must be answered in the very next message, which must be a
//! user message. Other Messages API rules fail with
//! [`Rejection::Violations`], each a typed [`Violation`].
//!
//! Some rules depend on the model. [`ModelRules`] holds them, from the
//! catalog crate's table of models. Which images and documents a model
//! accepts, and how many, comes from a model catalog. How the definition of a
//! loaded tool reaches the model, and when the smaller limit on image
//! dimensions applies, also depend on the [`Route`].
//!
//! | Entry point | Catalog | Route |
//! | --- | --- | --- |
//! | [`lower`] | bundled | [`Route::CLAUDE_API`] |
//! | [`lower_with_catalog`] | the caller's | [`Route::CLAUDE_API`] |
//! | [`lower_for`] | the caller's | the caller's choice |
//!
//! ```
//! use serde_json::json;
//! use verona_content::item::{Item, Role};
//! use verona_provider::request::{CanonicalRequest, RequestItem, SystemBlock};
//! use verona_provider_anthropic::lower::lower;
//!
//! let mut request = CanonicalRequest::new("claude-opus-5-5");
//! request.preamble.system.push(SystemBlock::new("sys-1", "Be brief."));
//! request.items.push(RequestItem::new("entry-1", Item::text(Role::User, "Hi.")));
//!
//! let lowered = lower(&request)?;
//! let body: serde_json::Value = serde_json::from_slice(&lowered.body)?;
//! assert_eq!(body["system"], json!([{"type": "text", "text": "Be brief."}]));
//! assert_eq!(body["messages"][0]["role"], "user");
//!
//! let mapping = lowered.source_map.resolve("/messages/0/content/0").expect("mapped");
//! assert_eq!(mapping.source.as_str(), "entry-1");
//! assert!(lowered.unaccounted_sources(&request).is_empty());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

pub(crate) mod media;
mod reasoning;

use verona_catalog::anthropic::{ModelCapabilities, Reasoning, ThinkingModes, base_model_id};

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, LazyLock};

use serde_json::{Map, Value};
use verona_catalog::model::Catalog;
use verona_content::block::{
    Citation, ContentBlock, OpaqueBlock, ProviderBinding, ReasoningBlock, ServerToolCallBlock,
    ServerToolResultBlock, TextBlock, ToolCallBlock, ToolCaller, ToolResultBlock,
};
use verona_content::item::Role as ItemRole;
use verona_provider::adapter::{AdapterInfo, Change, LoweredRequest, SourceMap, Transformation};
use verona_provider::error::{LowerError, ProtocolError};
use verona_provider::request::{
    CacheBreakpoint, CacheTtl, CanonicalRequest, Provenance, ReasoningControls, ReasoningSummary,
    RequestItem, RequestSourceRef, ToolChoice, ToolSpec,
};
use verona_types::error::ErrorChain;
use verona_types::{
    ANTHROPIC_ADAPTER, ANTHROPIC_NAMESPACE, BilledTokens, ModelId, ReasoningEffort,
    ServerToolCallId, ToolCallId,
};

use crate::cuts::lowers_to_nothing;
use crate::wire::{
    API_VERSION, CacheControl, Caller, ContentBlockParam, CustomToolParam, Effort, MessageParam,
    MessagesRequest, OutputConfigParam, Role, ServerToolUseParam, SystemBlockParam, TextParam,
    ThinkingBlockParam, ThinkingDisplay, ThinkingParam, ToolChoiceParam, ToolParam,
    ToolResultParam, ToolUseParam,
};

pub use media::MediaError;

/// The lowering version recorded in [`AdapterInfo`]. It changes whenever the
/// same canonical request would lower to a different body.
pub const ADAPTER_VERSION: &str = "6";

/// `max_tokens` when the request does not set a limit. Every current model
/// accepts it; responses stream, so a large value does not risk a timeout.
pub const DEFAULT_MAX_TOKENS: u32 = 64_000;

/// The most cache breakpoints one request may carry, counting a top-level
/// `cache_control` from the extras.
pub const MAX_CACHE_BREAKPOINTS: usize = 4;

/// The smallest thinking budget the API accepts.
pub const MIN_THINKING_BUDGET: u32 = 1024;

/// The adapter identity recorded with every request this module lowers.
#[must_use]
pub fn adapter_info() -> AdapterInfo {
    AdapterInfo::new(ANTHROPIC_ADAPTER.clone(), ADAPTER_VERSION)
}

/// Messages API rules that differ by model.
///
/// [`ModelRules::for_model`] reads them from the catalog's
/// [model capabilities](ModelCapabilities). A model the catalog does not
/// name gets the most restrictive rules, so a request this adapter accepts is
/// never one such a model is likely to reject. Thinking and effort use the
/// same entry's [reasoning capabilities](verona_catalog::anthropic::Reasoning).
///
/// ```
/// use verona_provider_anthropic::lower::ModelRules;
///
/// let rules = ModelRules::for_model("claude-opus-5-5");
/// assert!(!rules.forced_tool_choice);
/// assert!(rules.system_messages);
/// assert!(ModelRules::for_model("claude-haiku-4-5-20251001").assistant_prefill);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ModelRules {
    /// Whether the conversation may end with an assistant message (prefill).
    /// Claude 4.6 and later models reject it.
    pub assistant_prefill: bool,
    /// Whether `tool_choice` may be `any` or `tool`. The newest models reject
    /// both.
    pub forced_tool_choice: bool,
    /// Whether `messages` may hold `system` messages.
    pub system_messages: bool,
}

impl ModelRules {
    /// The rules for `model` from its catalog entry, matched on the base id
    /// that [`base_model_id`] returns. [`ModelIdParts`](verona_types::ModelIdParts)
    /// lists the prefixes and suffixes that a base id leaves out.
    #[must_use]
    pub fn for_model(model: &str) -> Self {
        ModelCapabilities::for_model(model).map_or_else(Self::default, |model| Self {
            assistant_prefill: model.assistant_prefill,
            forced_tool_choice: model.forced_tool_choice,
            system_messages: model.system_messages,
        })
    }
}

/// How a [`Route`] gives the model a tool that a search loaded
/// ([`RequestItem::tool_load`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolDelivery {
    /// The definition by value, as a `tool_addition` block in a `system`
    /// message under the
    /// [`inline-tools` beta](https://platform.claude.com/docs/en/build-with-claude/mid-conversation-system-messages).
    /// The model gets the manual instead when it takes no `system` messages
    /// ([`ModelRules::system_messages`]), when one may not stand at that
    /// position, or when the API does not accept the tool's name. For the
    /// Claude API.
    Inline,
    /// The item's own text, which says how to call the tool through
    /// `call_tool`. For a route that does not accept the beta, such as Amazon
    /// Bedrock and Google-managed Claude on Vertex AI. Ordinary `system`
    /// messages stay available, but the manual is user text and a `system`
    /// message may not stand before user text, so a system item directly
    /// before the manual is sent as user text too.
    Manual,
}

/// What the platform that serves a request does differently from the others.
/// The caller declares it, because the model id does not say which platform
/// the request goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Route {
    /// How the platform gets a tool that a search loaded.
    pub tool_delivery: ToolDelivery,
    /// Whether document blocks count toward the
    /// [20 blocks](https://platform.claude.com/docs/en/build-with-claude/vision#request-limits)
    /// above which no image side may exceed 3,000 pixels. Image blocks always
    /// count.
    pub documents_count_as_images: bool,
}

impl Route {
    /// The first-party Claude API.
    pub const CLAUDE_API: Self = Self {
        tool_delivery: ToolDelivery::Inline,
        documents_count_as_images: false,
    };

    /// The platforms that a partner of Anthropic operates: Amazon Bedrock and
    /// Google-managed Claude on Vertex AI.
    pub const PARTNER_OPERATED: Self = Self {
        tool_delivery: ToolDelivery::Manual,
        documents_count_as_images: true,
    };
}

/// A Messages API rule a request breaks, beyond the provider-neutral ones.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Violation {
    /// The tool choice is `Required` or names a tool, and the model rejects
    /// forced tool use.
    #[error("{model} does not accept a forced tool choice")]
    ForcedToolChoice {
        /// The model.
        model: ModelId,
    },
    /// The tool choice is `Required` or names a tool while reasoning has a
    /// token budget. The API rejects forced tool use with manual extended
    /// thinking on every model; adaptive thinking does not block it.
    #[error("a forced tool choice cannot be combined with a thinking budget")]
    ForcedToolChoiceWithThinkingBudget,
    /// The conversation would end with an assistant message, and the model
    /// rejects prefill. A paused server-tool turn may end the conversation.
    #[error("{model} does not accept a conversation that ends with an assistant turn ({at})")]
    AssistantPrefill {
        /// The last item.
        at: RequestSourceRef,
        /// The model.
        model: ModelId,
    },
    /// A tool result follows other content in its user message. Tool results
    /// must come first.
    #[error("tool result for {call_id} in {at} follows other content in its message")]
    ToolResultNotFirst {
        /// The call the result answers.
        call_id: ToolCallId,
        /// The item with the result.
        at: RequestSourceRef,
    },
    /// A tool call id has characters the API rejects. It accepts ASCII
    /// letters, digits, `_` and `-`.
    #[error("tool call id {:?} in {at} has characters the API rejects", .call_id.as_str())]
    InvalidToolCallId {
        /// The id.
        call_id: ToolCallId,
        /// The item with the call.
        at: RequestSourceRef,
    },
    /// A tool's name is not 1 to 128 ASCII letters, digits, `_` or `-`.
    #[error("tool name {name:?} in {at} is not 1 to 128 ASCII letters, digits, _ or -")]
    InvalidToolName {
        /// The name.
        name: String,
        /// The tool definition.
        at: RequestSourceRef,
    },
    /// A native tool definition is not a JSON object.
    #[error("native tool {name} in {at} is not a JSON object")]
    InvalidNativeTool {
        /// The tool's name.
        name: String,
        /// The tool definition.
        at: RequestSourceRef,
    },
    /// A media input cannot be included at this source.
    #[error("block {block} of {at}")]
    Media {
        /// Canonical source of the input.
        at: RequestSourceRef,
        /// Canonical block position, including the containing tool result for nested media.
        block: usize,
        /// The media-specific problem.
        #[source]
        reason: MediaError,
    },
    /// The complete encoded Messages request exceeds the HTTP payload limit.
    #[error("the Messages body uses {bytes} bytes, above the limit of {limit}")]
    RequestTooLarge {
        /// Encoded request bytes.
        bytes: usize,
        /// Provider request limit.
        limit: usize,
    },
    /// A block nested where the API does not accept it.
    #[error("block {block} of {at} is {kind}, which this adapter cannot send there")]
    UnsupportedBlock {
        /// The item.
        at: RequestSourceRef,
        /// The block's position in the item.
        block: usize,
        /// The block's kind, as [`ContentBlock::kind`] names it.
        kind: &'static str,
    },
    /// Content sent verbatim (native tools, raw blocks, a top-level
    /// `cache_control` extra) already carries more cache breakpoints than the
    /// API allows, so none of them can be dropped to fit.
    #[error(
        "verbatim content carries {count} cache breakpoints; the API allows {MAX_CACHE_BREAKPOINTS}"
    )]
    TooManyCacheBreakpoints {
        /// How many it carries.
        count: usize,
    },
    /// A token count the request sets does not fit the API's 32-bit field.
    /// The adapter reports it rather than truncate it.
    #[error("{field} is {tokens} tokens, above the API's limit of {}", u32::MAX)]
    TokensOutOfRange {
        /// The field, such as `max_tokens`.
        field: &'static str,
        /// The count the request set.
        tokens: BilledTokens,
    },
    /// A thinking budget below the minimum or above the allowed output budget.
    #[error(
        "thinking budget {budget_tokens} must be at least {MIN_THINKING_BUDGET} \
         and below max_tokens ({max_tokens}) unless interleaved thinking is active"
    )]
    InvalidThinkingBudget {
        /// The budget asked for.
        budget_tokens: u32,
        /// The request's `max_tokens`.
        max_tokens: u32,
    },
    /// Reasoning effort `None` turns thinking off, which leaves nothing for
    /// a budget or a display setting to apply to.
    #[error("reasoning effort none cannot be combined with {other}")]
    ConflictingReasoning {
        /// What it was combined with.
        other: &'static str,
    },
    /// Requested thinking or effort is unavailable for the selected model.
    #[error("{model}: {problem}")]
    UnsupportedReasoning {
        /// Selected deployment.
        model: ModelId,
        /// The rejected setting.
        problem: &'static str,
    },
    /// An extra field sets something the adapter sets itself.
    #[error("extra field {key} conflicts with a field the adapter sets")]
    ConflictingExtra {
        /// The field, such as `output_config.effort`.
        key: String,
    },
    /// An extra field has the wrong shape.
    #[error("extra field {key} {problem}")]
    InvalidExtra {
        /// The field.
        key: String,
        /// What is wrong, such as "must be an array of strings".
        problem: &'static str,
    },
}

/// Why [`lower`] refused a request. Nothing was sent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Rejection {
    /// The request breaks the provider-neutral protocol rules, or the
    /// Messages API's rule that every tool call is answered in the next
    /// message. Structural problems are reported before any [`Violation`].
    #[error("{}", Listed("protocol rules", .0))]
    Protocol(Vec<ProtocolError>),
    /// The request breaks Messages API rules, in request order.
    #[error("{}", Listed("Messages API rules", .0))]
    Violations(Vec<Violation>),
    /// The body could not be encoded.
    #[error("could not encode the request body: {message}")]
    Encode {
        /// What went wrong.
        message: String,
    },
}

impl From<Rejection> for LowerError {
    fn from(rejection: Rejection) -> Self {
        match rejection {
            Rejection::Protocol(errors) => Self::Protocol(errors),
            Rejection::Violations(_) => Self::Unsupported {
                what: rejection.to_string(),
            },
            Rejection::Encode { message } => Self::Encode { message },
        }
    }
}

/// Formats a list of errors as one message.
struct Listed<'a, T>(&'static str, &'a [T]);

impl<T: std::error::Error> fmt::Display for Listed<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(what, errors) = self;
        match errors {
            [] => write!(f, "the request breaks {what}"),
            [only] => write!(f, "the request breaks {what}: {}", ErrorChain::new(only)),
            [first, rest @ ..] => write!(
                f,
                "the request breaks {what} in {} ways, first: {}",
                rest.len() + 1,
                ErrorChain::new(first)
            ),
        }
    }
}

/// Lower `request` with the rules [`ModelRules::for_model`] gives its model,
/// checking media input against the bundled model catalog. See
/// [`lower_with_catalog`] for another catalog.
///
/// User messages and tool results accept images and documents when the
/// catalog lists the model with image or PDF input. Inline image bytes,
/// dimensions, request-wide image count, inline PDF page totals and the
/// complete encoded request size are checked locally. The image count and
/// PDF page limit is 600 for a model whose catalog context window is at least
/// 1,000,000 tokens, and 100 otherwise. The provider resolves URL and Files
/// API sources and checks the referenced content. Verona keeps those
/// references in the wire request.
///
/// Reasoning controls map as follows:
///
/// | Canonical | Messages API |
/// | --- | --- |
/// | `reasoning: None` | no `thinking`, no effort: the model's defaults |
/// | effort `None` | `thinking: {type: "disabled"}` |
/// | effort `Minimal` or `Low` | `output_config.effort: "low"` |
/// | effort `Medium` to `Max` | the same `output_config.effort` |
/// | any effort but `None`, or a summary | `thinking: {type: "adaptive"}` |
/// | `budget_tokens` | `thinking: {type: "enabled", budget_tokens}` instead |
/// | summary `Omitted` | `display: "omitted"` |
/// | any other summary | `display: "summarized"` |
///
/// Adaptive thinking with an effort level is the current form. A token
/// budget is for models older than adaptive thinking, which the newest
/// models reject. The adapter checks the catalog’s supported combinations before transport.
///
/// # Errors
///
/// A [`Rejection`] when no valid request can be produced.
pub fn lower(request: &CanonicalRequest) -> Result<LoweredRequest, Rejection> {
    lower_with_catalog(request, &bundled_catalog())
}

/// Lower `request` as [`lower`] does, but decide which media the model
/// accepts, and the image count and PDF page limit, from `catalog`, such as
/// a session's effective catalog after a refresh. [`lower`] is this
/// function with the bundled catalog.
///
/// # Errors
///
/// As for [`lower`].
pub fn lower_with_catalog(
    request: &CanonicalRequest,
    catalog: &Catalog,
) -> Result<LoweredRequest, Rejection> {
    lower_for(request, catalog, Route::CLAUDE_API)
}

/// Lower `request` for the platform that `route` describes. Media input is
/// checked against `catalog`, as in [`lower_with_catalog`], which is this
/// function for the Claude API. The limit on the size of the body is the
/// Claude API's on every route, so a caller whose platform has a smaller one
/// checks the body it sends.
///
/// # Errors
///
/// As for [`lower`].
pub fn lower_for(
    request: &CanonicalRequest,
    catalog: &Catalog,
    route: Route,
) -> Result<LoweredRequest, Rejection> {
    request.validate().map_err(Rejection::Protocol)?;
    Lowering::new(request, catalog, route).run()
}

/// Whether `catalog` lists image input for `model`. Lowering with the same
/// catalog refuses an image for any other model.
#[must_use]
pub fn accepts_images(catalog: &Catalog, model: &ModelId) -> bool {
    media::support(catalog, model.as_str()).images
}

/// The bundled model catalog, loaded once: what an adapter reads until its
/// host gives it another. If it cannot be loaded, which the catalog crate's
/// tests rule out, the catalog is empty and no model accepts media.
#[must_use]
pub fn bundled_catalog() -> Arc<Catalog> {
    static BUNDLED: LazyLock<Arc<Catalog>> =
        LazyLock::new(|| Arc::new(verona_catalog::snapshot::bundled().unwrap_or_default()));
    Arc::clone(&BUNDLED)
}

/// Where a cache breakpoint lands in the body, in the order the API renders
/// the prefix: tools, then system, then messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Slot {
    /// A tool definition.
    Tool(usize),
    /// A top-level system block.
    System(usize),
    /// A block of a message.
    Message(usize, usize),
}

/// A cache breakpoint waiting to be placed.
struct Mark<'a> {
    source: &'a RequestSourceRef,
    ttl: CacheTtl,
    slot: Slot,
}

/// A message being assembled, with where each of its blocks came from.
struct Draft {
    role: Role,
    content: Vec<ContentBlockParam>,
    /// For each block: the item it came from and its position there.
    origins: Vec<(usize, usize)>,
}

/// The state of one lowering.
struct Lowering<'a> {
    request: &'a CanonicalRequest,
    rules: ModelRules,
    route: Route,
    source_map: SourceMap,
    transformations: Vec<Transformation>,
    protocol: Vec<ProtocolError>,
    violations: Vec<Violation>,
    marks: Vec<Mark<'a>>,
    media: media::MediaInput,
    /// The toolset of every toolset member call in the request, by call id,
    /// for its result to echo.
    toolsets: HashMap<&'a ToolCallId, &'a str>,
    /// The server tool calls that the API could not finish.
    abandoned: HashSet<&'a ServerToolCallId>,
}

impl<'a> Lowering<'a> {
    fn new(request: &'a CanonicalRequest, catalog: &Catalog, route: Route) -> Self {
        Self {
            request,
            rules: ModelRules::for_model(request.model.as_str()),
            route,
            source_map: SourceMap::new(),
            transformations: Vec::new(),
            protocol: Vec::new(),
            violations: Vec::new(),
            marks: Vec::new(),
            media: media::MediaInput::new(request, catalog),
            toolsets: request
                .items
                .iter()
                .flat_map(|item| &item.item.content)
                .filter_map(|block| match block {
                    ContentBlock::ToolCall(call) => {
                        call.toolset.as_deref().map(|toolset| (&call.id, toolset))
                    }
                    _ => None,
                })
                .collect(),
            abandoned: abandoned_server_calls(request),
        }
    }

    fn model(&self) -> &'a ModelId {
        &self.request.model
    }

    fn run(mut self) -> Result<LoweredRequest, Rejection> {
        let request = self.request;
        // A cap that does not fit refuses the request, so the largest value
        // the field holds stands in for it only in the checks that follow.
        let max_tokens = match request.output.max_output_tokens {
            Some(max) => self.narrow("max_tokens", max).unwrap_or(u32::MAX),
            None => DEFAULT_MAX_TOKENS,
        };
        let mut body = MessagesRequest::new(request.model.as_str(), max_tokens);
        body.system = self.lower_system();
        body.tools = self.lower_tools();
        body.tool_choice = self.lower_tool_choice();
        let mut drafts = self.lower_items();
        self.check_messages(&drafts);
        self.media
            .check(&drafts, request, self.route, &mut self.violations);
        let (thinking, effort) = self.lower_reasoning();
        body.thinking = thinking;
        body.output_config = effort.map(|effort| OutputConfigParam {
            effort: Some(effort),
            extra: Map::new(),
        });
        if let Some(schema) = request.output_schema.as_ref().and_then(|schema| {
            verona_provider::output_schema::grammar(
                schema,
                verona_provider::output_schema::Dialect::Messages,
            )
        }) {
            body.output_config
                .get_or_insert_with(OutputConfigParam::default)
                .extra
                .insert(
                    "format".into(),
                    serde_json::json!({"type": "json_schema", "schema": schema}),
                );
        }
        body.stop_sequences
            .clone_from(&request.output.stop_sequences);
        body.stream = true;
        let mut headers = self.apply_extras(&mut body);
        if drafts.iter().any(|draft| {
            draft.role == Role::System
                && draft
                    .content
                    .iter()
                    .any(|block| block.kind() == Some("tool_addition"))
        }) {
            const INLINE: &str = "inline-tools-2026-09-15";
            match headers.iter_mut().find(|(key, _)| key == "anthropic-beta") {
                Some((_, value)) if !value.split(',').any(|beta| beta.trim() == INLINE) => {
                    value.push(',');
                    value.push_str(INLINE);
                }
                None => headers.push(("anthropic-beta".to_owned(), INLINE.to_owned())),
                Some(_) => {}
            }
        }
        reasoning::validate(&body, &headers, &mut self.violations);
        let reserved = usize::from(body.extra.contains_key("cache_control"))
            + preset_cache_controls(&body, &drafts);
        if reserved > MAX_CACHE_BREAKPOINTS {
            self.violations
                .push(Violation::TooManyCacheBreakpoints { count: reserved });
        }
        self.place_cache_breakpoints(&mut body, &mut drafts, reserved);

        if !self.protocol.is_empty() {
            return Err(Rejection::Protocol(self.protocol));
        }
        if !self.violations.is_empty() {
            return Err(Rejection::Violations(self.violations));
        }

        body.messages = drafts
            .into_iter()
            .map(|draft| MessageParam {
                role: draft.role,
                content: draft.content,
            })
            .collect();
        let bytes = serde_json::to_vec(&body).map_err(|error| Rejection::Encode {
            message: error.to_string(),
        })?;

        if bytes.len() > media::MAX_REQUEST_BYTES {
            return Err(Rejection::Violations(vec![Violation::RequestTooLarge {
                bytes: bytes.len(),
                limit: media::MAX_REQUEST_BYTES,
            }]));
        }
        let order: HashMap<&RequestSourceRef, usize> = request
            .sources()
            .enumerate()
            .map(|(position, source)| (source, position))
            .collect();
        let mut transformations = self.transformations;
        transformations.sort_by_key(|change| order.get(&change.source).copied());

        let mut lowered = LoweredRequest::new(
            adapter_info(),
            request.model.clone(),
            bytes,
            self.source_map,
        );
        lowered.headers = headers;
        lowered.transformations = transformations;
        Ok(lowered)
    }

    /// Record a material change to `source` (block `block` of it, if given).
    fn record(&mut self, source: &RequestSourceRef, block: Option<usize>, change: Change) {
        self.transformations.push(Transformation {
            source: source.clone(),
            block,
            change,
        });
    }

    fn omit(&mut self, source: &RequestSourceRef, block: Option<usize>, reason: impl Into<String>) {
        self.record(
            source,
            block,
            Change::Omitted {
                reason: reason.into(),
            },
        );
    }

    fn lower_system(&mut self) -> Vec<SystemBlockParam> {
        let mut system = Vec::new();
        for block in &self.request.preamble.system {
            if block.text.is_empty() {
                self.omit(&block.source, None, "empty system text; the API rejects it");
                self.drop_unplaced(&block.source, block.cache_breakpoint);
                continue;
            }
            let index = system.len();
            self.source_map
                .push(format!("/system/{index}"), block.source.clone(), None);
            if let Some(breakpoint) = block.cache_breakpoint {
                self.mark(&block.source, breakpoint, Slot::System(index));
            }
            system.push(SystemBlockParam::Text(TextParam::new(block.text.as_str())));
        }
        system
    }

    fn lower_tools(&mut self) -> Vec<ToolParam> {
        let mut tools = Vec::new();
        for tool in &self.request.preamble.tools {
            let param = match &tool.spec {
                ToolSpec::Function {
                    name,
                    description,
                    input_schema,
                } => {
                    if !is_valid_tool_name(name) {
                        self.violations.push(Violation::InvalidToolName {
                            name: name.clone(),
                            at: tool.source.clone(),
                        });
                    }
                    ToolParam::Custom(CustomToolParam {
                        name: name.clone(),
                        description: description.clone(),
                        input_schema: input_schema.clone(),
                        cache_control: None,
                    })
                }
                ToolSpec::Native {
                    provider,
                    name,
                    definition,
                } => {
                    if provider != &*ANTHROPIC_NAMESPACE {
                        self.omit(
                            &tool.source,
                            None,
                            format!("{provider} native tool; only that provider can declare it"),
                        );
                        self.drop_unplaced(&tool.source, tool.cache_breakpoint);
                        continue;
                    }
                    if !definition.is_object() {
                        self.violations.push(Violation::InvalidNativeTool {
                            name: name.clone(),
                            at: tool.source.clone(),
                        });
                    }
                    ToolParam::Native(definition.clone())
                }
            };
            let index = tools.len();
            self.source_map
                .push(format!("/tools/{index}"), tool.source.clone(), None);
            if let Some(breakpoint) = tool.cache_breakpoint {
                self.mark(&tool.source, breakpoint, Slot::Tool(index));
            }
            tools.push(param);
        }
        tools
    }

    fn lower_tool_choice(&mut self) -> Option<ToolChoiceParam> {
        let disable_parallel_tool_use =
            (self.request.parallel_tool_calls == Some(false)).then_some(true);
        let forced = match &self.request.tool_choice {
            ToolChoice::Auto => {
                return disable_parallel_tool_use.map(|_| ToolChoiceParam::Auto {
                    disable_parallel_tool_use,
                });
            }
            ToolChoice::None => return Some(ToolChoiceParam::None),
            ToolChoice::Required => ToolChoiceParam::Any {
                disable_parallel_tool_use,
            },
            ToolChoice::Tool { name } => ToolChoiceParam::Tool {
                name: name.clone(),
                disable_parallel_tool_use,
            },
        };
        if !self.rules.forced_tool_choice {
            self.violations.push(Violation::ForcedToolChoice {
                model: self.model().clone(),
            });
        }
        Some(forced)
    }

    fn lower_reasoning(&mut self) -> (Option<ThinkingParam>, Option<Effort>) {
        let Some(ReasoningControls {
            effort,
            budget_tokens,
            summary,
        }) = self.request.reasoning
        else {
            return (None, None);
        };
        let display = summary.map(|summary| match summary {
            ReasoningSummary::Omitted => ThinkingDisplay::Omitted,
            ReasoningSummary::Auto | ReasoningSummary::Concise | ReasoningSummary::Detailed => {
                ThinkingDisplay::Summarized
            }
        });
        let effort = match effort {
            Some(ReasoningEffort::None) => {
                if budget_tokens.is_some() {
                    self.violations.push(Violation::ConflictingReasoning {
                        other: "a thinking budget",
                    });
                }
                if summary.is_some() {
                    self.violations.push(Violation::ConflictingReasoning {
                        other: "a reasoning summary",
                    });
                }
                return (Some(ThinkingParam::Disabled), None);
            }
            Some(ReasoningEffort::Minimal | ReasoningEffort::Low) => Some(Effort::Low),
            Some(ReasoningEffort::Medium) => Some(Effort::Medium),
            Some(ReasoningEffort::High) => Some(Effort::High),
            Some(ReasoningEffort::Xhigh) => Some(Effort::Xhigh),
            Some(ReasoningEffort::Max) => Some(Effort::Max),
            None => None,
        };
        let thinking = if let Some(budget) = budget_tokens {
            // A budget that does not fit is reported, and the request is
            // refused, so no thinking setting is lowered for it.
            self.narrow("thinking.budget_tokens", budget)
                .map(|budget_tokens| ThinkingParam::Enabled {
                    budget_tokens,
                    display,
                })
        } else if display.is_none()
            && Reasoning::for_model(self.model().as_str())
                .is_some_and(|profile| profile.modes == ThinkingModes::Manual)
        {
            None
        } else if effort.is_some() || display.is_some() {
            Some(ThinkingParam::Adaptive { display })
        } else {
            None
        };
        (thinking, effort)
    }

    /// Narrows a billed token count to the API's 32-bit field. A count that
    /// does not fit is recorded as a [`Violation::TokensOutOfRange`], never
    /// truncated, so the request is refused.
    fn narrow(&mut self, field: &'static str, tokens: BilledTokens) -> Option<u32> {
        if let Ok(narrowed) = u32::try_from(tokens.get()) {
            return Some(narrowed);
        }
        // The conversion error says only that the count does not fit, which
        // the violation says with the count and the field.
        self.violations
            .push(Violation::TokensOutOfRange { field, tokens });
        None
    }

    // A loaded function may be defined by value where the route and the model
    // allow it. The item already contains its manual if the route, the model
    // or the placement needs a fallback.
    fn intended_role(&self, item: &RequestItem) -> ItemRole {
        if self.route.tool_delivery == ToolDelivery::Inline
            && self.rules.system_messages
            && item
                .tool_load
                .as_ref()
                .is_some_and(|load| is_valid_tool_name(&load.name))
        {
            ItemRole::System
        } else {
            item.item.role
        }
    }

    /// The role each item's message takes. System items become `system`
    /// messages where allowed and user content otherwise, recorded.
    fn message_roles(&mut self) -> Vec<Role> {
        let items = &self.request.items;
        let mut roles = Vec::with_capacity(items.len());
        let mut start = 0;
        while start < items.len() {
            match self.intended_role(&items[start]) {
                ItemRole::User => roles.push(Role::User),
                ItemRole::Assistant => roles.push(Role::Assistant),
                ItemRole::System => {
                    let end = items[start..]
                        .iter()
                        .position(|item| self.intended_role(item) != ItemRole::System)
                        .map_or(items.len(), |offset| start + offset);
                    let problem = self.system_run_problem(start, end);
                    for item in &items[start..end] {
                        if let Some(problem) = problem {
                            self.record(
                                &item.source,
                                None,
                                Change::Converted {
                                    reason: format!("system item sent as user text: {problem}"),
                                },
                            );
                            roles.push(Role::User);
                        } else {
                            roles.push(Role::System);
                        }
                    }
                    start = end;
                    continue;
                }
            }
            start += 1;
        }
        roles
    }

    /// Why the system items `start..end` cannot be a `system` message, if
    /// they cannot.
    fn system_run_problem(&self, start: usize, end: usize) -> Option<&'static str> {
        if !self.rules.system_messages {
            return Some("the model has no mid-conversation system role");
        }
        let items = &self.request.items;
        let only_text = items[start..end].iter().all(|item| {
            item.item
                .content
                .iter()
                .all(|block| matches!(block, ContentBlock::Text(_)))
        });
        if !only_text {
            return Some("a system message carries only text");
        }
        let after_user_turn = start
            .checked_sub(1)
            .map(|previous| &items[previous].item)
            .is_some_and(|previous| match previous.role {
                ItemRole::User => true,
                ItemRole::Assistant if items[start..end].iter().any(|i| i.tool_load.is_some()) => {
                    false
                }
                ItemRole::Assistant => {
                    matches!(
                        previous.content.last(),
                        Some(ContentBlock::ServerToolResult(_))
                    )
                }
                ItemRole::System => false,
            });
        let before_assistant_turn = items
            .get(end)
            .is_none_or(|next| next.item.role == ItemRole::Assistant);
        if after_user_turn && before_assistant_turn {
            None
        } else {
            Some(
                "a system message must follow a user turn and precede an assistant turn \
                 or end the conversation",
            )
        }
    }

    fn lower_items(&mut self) -> Vec<Draft> {
        let roles = self.message_roles();
        let mut drafts: Vec<Draft> = Vec::new();
        for (index, (item, role)) in self.request.items.iter().zip(roles).enumerate() {
            let mut cacheable = None;
            for (position, block) in item.item.content.iter().enumerate() {
                let Some(param) = self.lower_block(item, position, block, role) else {
                    continue;
                };
                if drafts.last().is_none_or(|draft| draft.role != role) {
                    drafts.push(Draft {
                        role,
                        content: Vec::new(),
                        origins: Vec::new(),
                    });
                }
                let message = drafts.len() - 1;
                let draft = &mut drafts[message];
                let at = draft.content.len();
                self.source_map.push(
                    format!("/messages/{message}/content/{at}"),
                    item.source.clone(),
                    Some(position),
                );
                let mut param = param;
                if param.cache_control_mut().is_some() {
                    cacheable = Some(Slot::Message(message, at));
                }
                draft.content.push(param);
                draft.origins.push((index, position));
            }
            if let Some(breakpoint) = item.cache_breakpoint {
                match cacheable {
                    Some(slot) => self.mark(&item.source, breakpoint, slot),
                    None => self.drop_unplaced(&item.source, Some(breakpoint)),
                }
            }
        }
        drafts
    }

    /// Lower one block of `item`, or return `None` (recorded) when it is not
    /// sent.
    fn lower_block(
        &mut self,
        item: &RequestItem,
        position: usize,
        block: &ContentBlock,
        role: Role,
    ) -> Option<ContentBlockParam> {
        let source = &item.source;
        if self.route.tool_delivery == ToolDelivery::Inline
            && role == Role::System
            && let Some(load) = &item.tool_load
        {
            return Some(ContentBlockParam::Raw(serde_json::json!({
                "type":"tool_addition",
                "tool":{"type":"tool_definition","definition":{
                    "name":load.name,"description":load.description,"input_schema":load.input_schema
                }}
            })));
        }
        match block {
            ContentBlock::Text(text) => self
                .lower_text(source, position, text, role)
                .map(ContentBlockParam::Text),
            ContentBlock::Reasoning(reasoning) => {
                self.lower_reasoning_block(item, position, reasoning)
            }
            ContentBlock::ToolCall(call) => Some(self.lower_tool_call(source, position, call)),
            ContentBlock::ToolResult(result) => {
                Some(self.lower_tool_result(item, position, result))
            }
            ContentBlock::ServerToolCall(call) => self.lower_server_call(source, position, call),
            ContentBlock::ServerToolResult(result) => {
                self.lower_server_result(source, position, result)
            }
            ContentBlock::Opaque(opaque) => self.lower_opaque(item, position, opaque),
            ContentBlock::Image(_) | ContentBlock::Document(_) => {
                self.lower_media(item, position, block, role)
            }
        }
    }

    fn lower_media(
        &mut self,
        item: &RequestItem,
        position: usize,
        block: &ContentBlock,
        role: Role,
    ) -> Option<ContentBlockParam> {
        if role != Role::User {
            self.violations.push(Violation::UnsupportedBlock {
                at: item.source.clone(),
                block: position,
                kind: block.kind(),
            });
            return None;
        }
        match self.media.lower(block) {
            Ok(wire) => Some(wire),
            Err(reason) => {
                self.violations.push(Violation::Media {
                    at: item.source.clone(),
                    block: position,
                    reason,
                });
                None
            }
        }
    }

    fn lower_text(
        &mut self,
        source: &RequestSourceRef,
        position: usize,
        text: &TextBlock,
        role: Role,
    ) -> Option<TextParam> {
        if text.text.is_empty() {
            self.omit(source, Some(position), "empty text; the API rejects it");
            return None;
        }
        let citations = if text.citations.is_empty() {
            Vec::new()
        } else if role == Role::Assistant {
            let native = native_citations(&text.citations);
            if native.len() < text.citations.len() {
                self.omit(
                    source,
                    Some(position),
                    "citations with no Anthropic form; the text was sent without them",
                );
            }
            native
        } else {
            self.omit(
                source,
                Some(position),
                "citations on user or system text, which the API rejects; \
                 the text was sent without them",
            );
            Vec::new()
        };
        Some(TextParam {
            text: text.text.clone(),
            citations,
            cache_control: None,
        })
    }

    /// Whether `item` may replay a block with `binding` to this model.
    fn may_replay(&self, item: &RequestItem, binding: Option<&ProviderBinding>) -> bool {
        binding.is_none_or(|binding| {
            item.provenance == Provenance::Original
                && binding.readable_by(&ANTHROPIC_NAMESPACE, self.model())
        })
    }

    fn lower_reasoning_block(
        &mut self,
        item: &RequestItem,
        position: usize,
        reasoning: &ReasoningBlock,
    ) -> Option<ContentBlockParam> {
        if !self.may_replay(item, reasoning.binding.as_ref()) {
            self.record(&item.source, Some(position), Change::OmittedBound);
            return None;
        }
        let Some(signature) = &reasoning.signature else {
            self.omit(
                &item.source,
                Some(position),
                "reasoning without an Anthropic signature cannot be replayed",
            );
            return None;
        };
        Some(ContentBlockParam::Thinking(ThinkingBlockParam {
            thinking: reasoning.text.clone(),
            signature: signature.clone(),
        }))
    }

    fn lower_tool_call(
        &mut self,
        source: &RequestSourceRef,
        position: usize,
        call: &ToolCallBlock,
    ) -> ContentBlockParam {
        if !is_valid_tool_call_id(call.id.as_str()) {
            self.violations.push(Violation::InvalidToolCallId {
                call_id: call.id.clone(),
                at: source.clone(),
            });
        }
        let input = if call.arguments.is_object() {
            call.arguments.clone()
        } else {
            self.record(
                source,
                Some(position),
                Change::Converted {
                    reason: "tool input that is not a JSON object sent as {}".into(),
                },
            );
            Value::Object(Map::new())
        };
        ContentBlockParam::ToolUse(ToolUseParam {
            id: call.id.to_string(),
            name: call.name.clone(),
            input,
            caller: call.caller.as_ref().map(wire_caller),
            toolset_name: call.toolset.clone(),
            cache_control: None,
        })
    }

    fn lower_tool_result(
        &mut self,
        item: &RequestItem,
        position: usize,
        result: &ToolResultBlock,
    ) -> ContentBlockParam {
        let source = &item.source;
        let mut content = Vec::new();
        for block in &result.content {
            match block {
                ContentBlock::Text(text) if text.text.is_empty() => {
                    self.omit(
                        source,
                        Some(position),
                        "empty text in a tool result; the API rejects it",
                    );
                }
                ContentBlock::Text(text) => {
                    if let Some(text) = self.lower_text(source, position, text, Role::User) {
                        content.push(ContentBlockParam::Text(text));
                    }
                }
                ContentBlock::Image(_) | ContentBlock::Document(_) => {
                    if let Some(media) = self.lower_media(item, position, block, Role::User) {
                        content.push(media);
                    }
                }
                ContentBlock::Opaque(opaque) => {
                    if let Some(raw) = self.lower_opaque(item, position, opaque) {
                        content.push(raw);
                    }
                }
                _ => self.violations.push(Violation::UnsupportedBlock {
                    at: source.clone(),
                    block: position,
                    kind: block.kind(),
                }),
            }
        }
        ContentBlockParam::ToolResult(ToolResultParam {
            tool_use_id: result.call_id.to_string(),
            content,
            is_error: result.is_error,
            toolset_name: self
                .toolsets
                .get(&result.call_id)
                .map(|toolset| (*toolset).to_owned()),
            cache_control: None,
        })
    }

    fn lower_server_call(
        &mut self,
        source: &RequestSourceRef,
        position: usize,
        call: &ServerToolCallBlock,
    ) -> Option<ContentBlockParam> {
        if call.provider != *ANTHROPIC_NAMESPACE {
            let omission = Change::other_provider(&call.provider, "server tool call");
            self.record(source, Some(position), omission);
            return None;
        }
        if self.abandoned.contains(&call.id) {
            self.omit(
                source,
                Some(position),
                "server tool call with no result, which the API can no longer run",
            );
            return None;
        }
        Some(ContentBlockParam::ServerToolUse(ServerToolUseParam {
            id: call.id.to_string(),
            name: call.name.clone(),
            input: call.input.clone(),
            caller: call.caller.as_ref().map(wire_caller),
            cache_control: None,
        }))
    }

    fn lower_server_result(
        &mut self,
        source: &RequestSourceRef,
        position: usize,
        result: &ServerToolResultBlock,
    ) -> Option<ContentBlockParam> {
        if result.provider != *ANTHROPIC_NAMESPACE {
            let omission = Change::other_provider(&result.provider, "server tool result");
            self.record(source, Some(position), omission);
            return None;
        }
        let mut raw = Map::new();
        raw.insert("type".into(), Value::String(result.result_type.clone()));
        raw.insert(
            "tool_use_id".into(),
            Value::String(result.call_id.to_string()),
        );
        raw.insert("content".into(), result.content.clone());
        if let Some(caller) = &result.caller {
            let mut wire = Map::new();
            wire.insert("type".into(), Value::String(caller.tool_type.clone()));
            wire.insert("tool_id".into(), Value::String(caller.call_id.to_string()));
            raw.insert("caller".into(), Value::Object(wire));
        }
        Some(ContentBlockParam::Raw(Value::Object(raw)))
    }

    fn lower_opaque(
        &mut self,
        item: &RequestItem,
        position: usize,
        opaque: &OpaqueBlock,
    ) -> Option<ContentBlockParam> {
        if opaque.provider != *ANTHROPIC_NAMESPACE {
            let omission = Change::other_provider(&opaque.provider, "content");
            self.record(&item.source, Some(position), omission);
            return None;
        }
        if !self.may_replay(item, opaque.binding.as_ref()) {
            self.record(&item.source, Some(position), Change::OmittedBound);
            return None;
        }
        Some(ContentBlockParam::Raw(opaque.raw.clone()))
    }

    /// Check the message-level rules: tool-result adjacency and order, and
    /// no prefill.
    fn check_messages(&mut self, drafts: &[Draft]) {
        let items = &self.request.items;
        let source = |(item, _): (usize, usize)| items[item].source.clone();
        for (index, draft) in drafts.iter().enumerate() {
            match draft.role {
                Role::Assistant => {
                    let answered: HashSet<&str> = drafts
                        .get(index + 1)
                        .filter(|next| next.role == Role::User)
                        .map_or_default(|next| tool_result_ids(next).collect());
                    for (call_id, origin) in tool_uses(draft) {
                        if !answered.contains(call_id) {
                            self.protocol.push(ProtocolError::ToolCallWithoutResult {
                                call_id: ToolCallId::from(call_id),
                                at: source(origin),
                            });
                        }
                    }
                }
                Role::User => {
                    let called: HashSet<&str> = index
                        .checked_sub(1)
                        .map(|previous| &drafts[previous])
                        .filter(|previous| previous.role == Role::Assistant)
                        .map_or_default(|previous| tool_uses(previous).map(|(id, _)| id).collect());
                    let mut after_other_content = false;
                    for (block, origin) in draft.content.iter().zip(&draft.origins) {
                        let ContentBlockParam::ToolResult(result) = block else {
                            after_other_content = true;
                            continue;
                        };
                        let call_id = ToolCallId::from(result.tool_use_id.as_str());
                        if !called.contains(result.tool_use_id.as_str()) {
                            self.protocol.push(ProtocolError::OrphanToolResult {
                                call_id,
                                at: source(*origin),
                            });
                        } else if after_other_content {
                            self.violations.push(Violation::ToolResultNotFirst {
                                call_id,
                                at: source(*origin),
                            });
                        }
                    }
                }
                Role::System => {}
            }
        }
        if let Some(last) = drafts.last()
            && last.role == Role::Assistant
            && !self.rules.assistant_prefill
            && !ends_paused_server_turn(last)
            && let Some(origin) = last.origins.last()
        {
            self.violations.push(Violation::AssistantPrefill {
                at: source(*origin),
                model: self.model().clone(),
            });
        }
    }

    /// Send the `"anthropic"` extras: `betas` as a header, `output_config`
    /// merged, everything else as top-level fields. Returns the headers.
    fn apply_extras(&mut self, body: &mut MessagesRequest) -> Vec<(String, String)> {
        let mut headers = vec![("anthropic-version".to_owned(), API_VERSION.to_owned())];
        let Some(extras) = self.request.extras.get(&*ANTHROPIC_NAMESPACE) else {
            return headers;
        };
        let typed = match serde_json::to_value(&*body) {
            Ok(Value::Object(fields)) => fields,
            _ => Map::new(),
        };
        for (key, value) in extras {
            match key.as_str() {
                "betas" => match beta_header(value) {
                    Some(betas) if betas.is_empty() => {}
                    Some(betas) => headers.push(("anthropic-beta".to_owned(), betas)),
                    None => self.violations.push(Violation::InvalidExtra {
                        key: key.clone(),
                        problem: "must be an array of strings",
                    }),
                },
                "output_config" => {
                    let Value::Object(fields) = value else {
                        self.violations.push(Violation::InvalidExtra {
                            key: key.clone(),
                            problem: "must be an object",
                        });
                        continue;
                    };
                    let config = body
                        .output_config
                        .get_or_insert_with(OutputConfigParam::default);
                    for (field, value) in fields {
                        if (field == "effort" && config.effort.is_some())
                            || config.extra.contains_key(field)
                        {
                            self.violations.push(Violation::ConflictingExtra {
                                key: format!("output_config.{field}"),
                            });
                        } else {
                            config.extra.insert(field.clone(), value.clone());
                        }
                    }
                }
                "model" | "max_tokens" | "system" | "tools" | "messages" | "stream" => {
                    self.violations
                        .push(Violation::ConflictingExtra { key: key.clone() });
                }
                _ if typed.contains_key(key) => {
                    self.violations
                        .push(Violation::ConflictingExtra { key: key.clone() });
                }
                _ => {
                    body.extra.insert(key.clone(), value.clone());
                }
            }
        }
        headers
    }

    /// Queue a cache breakpoint at `slot`.
    fn mark(&mut self, source: &'a RequestSourceRef, breakpoint: CacheBreakpoint, slot: Slot) {
        self.marks.push(Mark {
            source,
            ttl: breakpoint.ttl,
            slot,
        });
    }

    /// Record a breakpoint that had no block to sit on.
    fn drop_unplaced(&mut self, source: &RequestSourceRef, breakpoint: Option<CacheBreakpoint>) {
        if breakpoint.is_some() {
            self.drop_breakpoint(
                source,
                "no block of this element that can carry one was sent",
            );
        }
    }

    /// Record a requested cache breakpoint that is not sent.
    fn drop_breakpoint(&mut self, source: &RequestSourceRef, reason: impl Into<String>) {
        self.record(
            source,
            None,
            Change::CacheBreakpointDropped {
                reason: reason.into(),
            },
        );
    }

    /// Put `cache_control` on the queued slots, within the per-request limit
    /// less the `reserved` slots that verbatim content already uses, and with
    /// one-hour breakpoints first.
    fn place_cache_breakpoints(
        &mut self,
        body: &mut MessagesRequest,
        drafts: &mut [Draft],
        reserved: usize,
    ) {
        let mut marks = std::mem::take(&mut self.marks);
        marks.sort_by_key(|mark| mark.slot);
        let limit = MAX_CACHE_BREAKPOINTS.saturating_sub(reserved);
        if marks.len() > limit {
            // Keep the first, which guards the stable preamble, and the
            // latest, which guard the most recent prefixes.
            let dropped: Vec<_> = if limit == 0 {
                std::mem::take(&mut marks)
            } else {
                marks.drain(1..=marks.len() - limit).collect()
            };
            for mark in dropped {
                self.drop_breakpoint(mark.source, drop_reason(reserved, limit));
            }
        }
        let mut seen_default = false;
        for mark in marks {
            let mut ttl = mark.ttl;
            match ttl {
                CacheTtl::Default => seen_default = true,
                CacheTtl::Extended if seen_default => {
                    ttl = CacheTtl::Default;
                    self.record(
                        mark.source,
                        None,
                        Change::Converted {
                            reason: "one-hour cache breakpoint sent with the default lifetime: \
                                     the API requires one-hour breakpoints before shorter ones"
                                .into(),
                        },
                    );
                }
                CacheTtl::Extended => {}
            }
            let control = match ttl {
                CacheTtl::Default => CacheControl::ephemeral(),
                CacheTtl::Extended => CacheControl::one_hour(),
            };
            match mark.slot {
                Slot::Tool(index) => match &mut body.tools[index] {
                    ToolParam::Custom(tool) => tool.cache_control = Some(control),
                    ToolParam::Native(Value::Object(definition)) => {
                        if let Ok(value) = serde_json::to_value(control) {
                            definition.insert("cache_control".into(), value);
                        }
                    }
                    ToolParam::Native(_) => {}
                },
                Slot::System(index) => {
                    let SystemBlockParam::Text(text) = &mut body.system[index];
                    text.cache_control = Some(control);
                }
                Slot::Message(message, at) => {
                    if let Some(slot) = drafts[message].content[at].cache_control_mut() {
                        *slot = Some(control);
                    }
                }
            }
        }
    }
}

/// Why a cache breakpoint was dropped to fit the per-request limit.
fn drop_reason(reserved: usize, limit: usize) -> String {
    let taken = match reserved {
        0 => String::new(),
        1 => " and 1 is taken by verbatim content or extras".to_owned(),
        n => format!(" and {n} are taken by verbatim content or extras"),
    };
    let kept = match limit {
        0 => "none could be placed".to_owned(),
        1 => "only the first was kept".to_owned(),
        n => format!("the first and the latest {} were kept", n - 1),
    };
    format!("the API allows {MAX_CACHE_BREAKPOINTS} per request{taken}, so {kept}")
}

/// How many `cache_control` fields content sent verbatim already carries:
/// native tool definitions, and raw blocks in messages or in tool results.
fn preset_cache_controls(body: &MessagesRequest, drafts: &[Draft]) -> usize {
    let carries = |value: &Value| value.get("cache_control").is_some();
    let tools = body
        .tools
        .iter()
        .filter(|tool| matches!(tool, ToolParam::Native(definition) if carries(definition)))
        .count();
    let raw =
        |block: &ContentBlockParam| matches!(block, ContentBlockParam::Raw(raw) if carries(raw));
    let blocks = drafts
        .iter()
        .flat_map(|draft| &draft.content)
        .map(|block| match block {
            ContentBlockParam::ToolResult(result) => {
                result.content.iter().filter(|nested| raw(nested)).count()
            }
            other => usize::from(raw(other)),
        })
        .sum::<usize>();
    tools + blocks
}

/// The API's form of a server-tool caller.
fn wire_caller(caller: &ToolCaller) -> Caller {
    Caller::server_tool(caller.tool_type.as_str(), caller.call_id.as_str())
}

/// The tool calls in `draft`, with where each came from.
fn tool_uses(draft: &Draft) -> impl Iterator<Item = (&str, (usize, usize))> {
    draft
        .content
        .iter()
        .zip(&draft.origins)
        .filter_map(|(block, origin)| match block {
            ContentBlockParam::ToolUse(call) => Some((call.id.as_str(), *origin)),
            _ => None,
        })
}

/// The ids of the tool results in `draft`.
fn tool_result_ids(draft: &Draft) -> impl Iterator<Item = &str> {
    draft.content.iter().filter_map(|block| match block {
        ContentBlockParam::ToolResult(result) => Some(result.tool_use_id.as_str()),
        _ => None,
    })
}

/// The server tool calls that have no result and that the API cannot run on
/// this request. It would answer with a 400 error if one were sent. [1]
///
/// The API runs a waiting call at the start of a request that continues the
/// call's turn. Anything other than a tool result ends that turn. The request
/// must also declare the server tool. The two are not matched by name, because
/// `code_execution` also serves calls named `bash_code_execution`, so only a
/// request without any server tool counts as one that does not declare it.
///
/// A program that already called a client tool is not waiting to start. Its
/// call is left alone.
///
/// [1]: https://platform.claude.com/docs/en/build-with-claude/handling-stop-reasons#when-a-server-tool-is-still-waiting
fn abandoned_server_calls(request: &CanonicalRequest) -> HashSet<&ServerToolCallId> {
    let declared = request.preamble.tools.iter().any(|tool| {
        matches!(&tool.spec, ToolSpec::Native { provider, .. } if *provider == *ANTHROPIC_NAMESPACE)
    });
    let ends_turn = |item: &RequestItem| {
        item.item.role != ItemRole::Assistant
            && item.item.content.iter().any(|block| {
                !matches!(block, ContentBlock::ToolResult(_)) && !lowers_to_nothing(block)
            })
    };
    let ended = if declared {
        request.items.iter().rposition(ends_turn).unwrap_or(0)
    } else {
        request.items.len()
    };
    let mut abandoned = HashSet::new();
    for (index, item) in request.items.iter().enumerate() {
        for block in &item.item.content {
            match block {
                ContentBlock::ServerToolCall(call) if index < ended => abandoned.insert(&call.id),
                ContentBlock::ServerToolResult(result) => abandoned.remove(&result.call_id),
                ContentBlock::ToolCall(ToolCallBlock {
                    caller: Some(caller),
                    ..
                }) => abandoned.remove(&caller.call_id),
                _ => false,
            };
        }
    }
    abandoned
}

/// Whether `draft` ends a server-tool turn the API paused, which may be sent
/// back as the last message so the model can continue.
fn ends_paused_server_turn(draft: &Draft) -> bool {
    match draft.content.last() {
        Some(ContentBlockParam::ServerToolUse(_)) => true,
        Some(ContentBlockParam::Raw(raw)) => raw
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.ends_with("_tool_result")),
        _ => false,
    }
}

/// The Anthropic-native forms of `citations`, in order, skipping the rest.
fn native_citations(citations: &[Citation]) -> Vec<Value> {
    citations
        .iter()
        .filter_map(|citation| citation.native.as_ref())
        .filter(|native| native.provider == *ANTHROPIC_NAMESPACE)
        .map(|native| native.value.clone())
        .collect()
}

/// The `anthropic-beta` header value for a `betas` extra, or `None` when it
/// is not an array of strings.
fn beta_header(value: &Value) -> Option<String> {
    let betas = value.as_array()?;
    let names: Option<Vec<&str>> = betas.iter().map(Value::as_str).collect();
    Some(names?.join(","))
}

/// Whether `id` is a tool call id the API accepts.
fn is_valid_tool_call_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Whether `name` is a custom tool name the API accepts.
fn is_valid_tool_name(name: &str) -> bool {
    name.len() <= 128 && is_valid_tool_call_id(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use verona_content::block::{ImageBlock, MediaSource, NativePayload};
    use verona_content::item::Item;
    use verona_provider::request::{OutputLimits, SystemBlock, ToolDefinition};

    const MODEL: &str = "claude-opus-5-5";

    fn function_tool(source: impl Into<RequestSourceRef>, name: &str) -> ToolDefinition {
        ToolDefinition::function(
            source,
            name,
            format!("The {name} tool."),
            json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
            }),
        )
    }

    fn call(id: &str, path: &str) -> ContentBlock {
        ToolCallBlock::new(id, "read", json!({"path": path})).into()
    }

    fn result(id: &str, text: &str) -> ContentBlock {
        ToolResultBlock::new(id, vec![ContentBlock::text(text)]).into()
    }

    fn user(source: &str, text: &str) -> RequestItem {
        RequestItem::new(source, Item::text(ItemRole::User, text))
    }

    fn assistant(source: &str, blocks: Vec<ContentBlock>) -> RequestItem {
        RequestItem::new(source, Item::assistant(blocks))
    }

    fn results(source: &str, blocks: Vec<ContentBlock>) -> RequestItem {
        RequestItem::new(source, Item::user(blocks))
    }

    fn signed(text: &str, signature: &str, binding: ProviderBinding) -> ContentBlock {
        ReasoningBlock {
            text: text.into(),
            signature: Some(signature.into()),
            binding: Some(binding),
            ..ReasoningBlock::default()
        }
        .into()
    }

    /// A request for [`MODEL`] with one tool, `read`.
    fn request(items: Vec<RequestItem>) -> CanonicalRequest {
        let mut request = CanonicalRequest::new(MODEL);
        request
            .preamble
            .tools
            .push(function_tool("tool-read", "read"));
        request.items = items;
        request
    }

    fn body(lowered: &LoweredRequest) -> Value {
        serde_json::from_slice(&lowered.body).expect("the body is JSON")
    }

    /// A search and the tool it loaded, at the end of the conversation.
    fn loaded_tool() -> CanonicalRequest {
        use verona_provider::request::ToolLoad;
        let load = ToolLoad {
            call_id: "lookup".into(),
            name: "mcp__remote__weather".into(),
            description: "Forecast".into(),
            input_schema: json!({"type":"object"}),
        };
        let mut capability = RequestItem::new("load", load.manual());
        capability.tool_load = Some(load);
        let mut request = request(vec![
            user("q", "Forecast"),
            assistant(
                "a",
                vec![
                    ToolCallBlock::new("lookup", ToolLoad::SEARCH, json!({"query":"forecast"}))
                        .into(),
                ],
            ),
            results("r", vec![result("lookup", "Found weather")]),
            capability,
        ]);
        request
            .preamble
            .tools
            .push(function_tool(ToolLoad::SEARCH_SOURCE, ToolLoad::SEARCH));
        request
    }

    #[test]
    fn tool_search_uses_inline_definition_only_in_a_legal_system_turn() {
        let mut request = loaded_tool();
        request.extras.insert(
            ANTHROPIC_NAMESPACE.clone(),
            Map::from_iter([("betas".into(), json!(["existing-beta"]))]),
        );
        let native = checked(&request);
        let wire = body(&native);
        assert_eq!(wire["messages"][3]["role"], "system");
        assert_eq!(
            wire["messages"][3]["content"][0],
            json!({
                "type":"tool_addition",
                "tool":{"type":"tool_definition","definition":{
                    "name":"mcp__remote__weather", "description":"Forecast","input_schema":{"type":"object"}
                }}
            })
        );
        assert!(native.headers.contains(&(
            "anthropic-beta".to_owned(),
            "existing-beta,inline-tools-2026-09-15".to_owned()
        )));
        assert!(!wire["tools"].to_string().contains("weather"));

        for model in ["claude-sonnet-4-6", "us.anthropic.claude-opus-4-6-v1"] {
            request.model = model.into();
            let fallback = checked(&request);
            assert!(
                body(&fallback)["messages"]
                    .to_string()
                    .contains("call_tool")
            );
            assert!(
                !fallback
                    .headers
                    .iter()
                    .any(|(_, v)| v.contains("inline-tools"))
            );
        }
        request.model = MODEL.into();
        request.items.push(user("extra", "More input."));
        let fallback = body(&checked(&request));
        assert!(fallback["messages"].to_string().contains("call_tool"));
        assert!(!fallback.to_string().contains("tool_addition"));
    }

    #[test]
    fn the_route_and_the_model_rules_decide_how_a_loaded_tool_is_sent() {
        let catalog = bundled_catalog();
        let mut request = loaded_tool();
        let notice =
            |source: &str, text| RequestItem::new(source, Item::text(ItemRole::System, text));
        // An ordinary system message after the tool does not depend on the
        // route. One right before it does: a manual is user text, and a system
        // message may not stand before that.
        let load = request.items.len() - 1;
        request
            .items
            .insert(load, notice("before", "The tests passed."));
        request.items.push(notice("after", "The branch changed."));
        for (model, system_messages) in [
            ("claude-opus-4-8", true),
            ("anthropic.claude-opus-4-8", true),
            ("us.anthropic.claude-opus-5-5", true),
            ("claude-opus-4-6", false),
            ("us.anthropic.claude-opus-4-6-v1", false),
            ("claude-future-9", false),
        ] {
            request.model = model.into();
            for (route, inline) in [
                (Route::CLAUDE_API, system_messages),
                (Route::PARTNER_OPERATED, false),
            ] {
                let lowered = lower_for(&request, &catalog, route).expect("lowers");
                let body = body(&lowered);
                let role_of = |source: &str| {
                    let source = source.into();
                    let mapping = lowered.source_map.locate(&source).next().expect("mapped");
                    let message = mapping.pointer.split("/content/").next();
                    body.pointer(message.expect("a message"))
                        .and_then(|message| message["role"].as_str())
                };
                let system = |system: bool| Some(if system { "system" } else { "user" });
                assert_eq!(role_of("load"), system(inline), "{model} {route:?}");
                // The manual is the item's own text, not a conversion of it.
                let converted = lowered
                    .transformations
                    .iter()
                    .any(|change| change.source.as_str() == "load");
                assert!(!converted, "{model} {route:?}");
                assert_eq!(role_of("before"), system(inline), "{model} {route:?}");
                assert_eq!(
                    role_of("after"),
                    system(system_messages),
                    "{model} {route:?}"
                );
                let body = body.to_string();
                assert_eq!(body.contains("tool_addition"), inline, "{model}");
                assert_eq!(body.contains("call_tool"), !inline, "{model}");
                let beta = lowered
                    .headers
                    .iter()
                    .any(|(_, value)| value.contains("inline-tools"));
                assert_eq!(beta, inline, "{model} {route:?}");
            }
        }
    }

    fn rejection(request: &CanonicalRequest) -> Rejection {
        lower(request).expect_err("expected a rejection")
    }

    fn violations(request: &CanonicalRequest) -> Vec<Violation> {
        match rejection(request) {
            Rejection::Violations(violations) => violations,
            other => panic!("expected violations, got {other:?}"),
        }
    }

    /// Check what every lowering must satisfy, and return the lowered request.
    ///
    /// - Lowering twice gives the same bytes, and those bytes parse as a
    ///   wire request that encodes back to the same JSON.
    /// - Every source-map pointer resolves in the body, and every block it
    ///   names exists in its item.
    /// - Every block of every item is either mapped or named by a
    ///   transformation, and so is every other request element.
    fn checked(request: &CanonicalRequest) -> LoweredRequest {
        let lowered = lower(request).expect("lowers");
        assert_eq!(lower(request).expect("lowers again").body, lowered.body);
        let wire: MessagesRequest = serde_json::from_slice(&lowered.body).expect("wire request");
        let body = body(&lowered);
        assert_eq!(serde_json::to_value(&wire).expect("encode"), body);

        for mapping in lowered.source_map.mappings() {
            assert!(
                body.pointer(&mapping.pointer).is_some(),
                "{} does not resolve in the body",
                mapping.pointer
            );
            if let Some(block) = mapping.block {
                let item = request.item(&mapping.source).expect("an item");
                assert!(block < item.item.content.len(), "{mapping:?}");
            }
        }
        for item in &request.items {
            for block in 0..item.item.content.len() {
                let mapped = lowered
                    .source_map
                    .locate(&item.source)
                    .any(|mapping| mapping.block == Some(block));
                let changed = lowered
                    .transformations
                    .iter()
                    .any(|change| change.source == item.source && change.block == Some(block));
                assert!(
                    mapped || changed,
                    "block {block} of {} is unaccounted for",
                    item.source
                );
            }
        }
        assert_eq!(
            lowered.unaccounted_sources(request),
            Vec::<&RequestSourceRef>::new()
        );
        lowered
    }

    /// Indent compact JSON without changing anything else, so a snapshot
    /// shows the body's bytes in the order they are sent.
    fn indent(compact: &[u8]) -> String {
        let text = std::str::from_utf8(compact).expect("UTF-8");
        let mut out = String::with_capacity(text.len() * 2);
        let mut depth = 0_usize;
        let (mut in_string, mut escaped) = (false, false);
        let mut chars = text.chars().peekable();
        let newline = |out: &mut String, depth: usize| {
            out.push('\n');
            out.push_str(&"  ".repeat(depth));
        };
        while let Some(ch) = chars.next() {
            if in_string {
                out.push(ch);
                match ch {
                    _ if escaped => escaped = false,
                    '\\' => escaped = true,
                    '"' => in_string = false,
                    _ => {}
                }
                continue;
            }
            match ch {
                '"' => {
                    in_string = true;
                    out.push(ch);
                }
                '{' | '[' if matches!(chars.peek(), Some('}' | ']')) => {
                    out.push(ch);
                    out.extend(chars.next());
                }
                '{' | '[' => {
                    depth += 1;
                    out.push(ch);
                    newline(&mut out, depth);
                }
                '}' | ']' => {
                    depth -= 1;
                    newline(&mut out, depth);
                    out.push(ch);
                }
                ',' => {
                    out.push(ch);
                    newline(&mut out, depth);
                }
                ':' => out.push_str(": "),
                _ => out.push(ch),
            }
        }
        out
    }

    /// `text` with the whitespace outside strings removed.
    fn squeeze(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let (mut in_string, mut escaped) = (false, false);
        for ch in text.chars() {
            if in_string {
                match ch {
                    _ if escaped => escaped = false,
                    '\\' => escaped = true,
                    '"' => in_string = false,
                    _ => {}
                }
            } else if ch == '"' {
                in_string = true;
            } else if ch.is_whitespace() {
                continue;
            }
            out.push(ch);
        }
        out
    }

    fn pretty(value: &impl serde::Serialize) -> String {
        serde_json::to_string_pretty(value).expect("serialize")
    }

    /// Lower `request`, check it, and render what a snapshot shows: the
    /// headers, the body exactly as sent (only indented), the source map and
    /// the transformations.
    fn snapshot(request: &CanonicalRequest) -> (LoweredRequest, String) {
        let lowered = checked(request);
        let body = indent(&lowered.body);
        assert_eq!(
            squeeze(&body).as_bytes(),
            lowered.body.as_ref(),
            "indenting changed more than whitespace"
        );
        let rendered = format!(
            "headers: {}\n\nbody:\n{body}\n\nsource_map: {}\n\ntransformations: {}\n",
            pretty(&lowered.headers),
            pretty(&lowered.source_map),
            pretty(&lowered.transformations),
        );
        (lowered, rendered)
    }

    #[test]
    fn plain_text() {
        let mut request = CanonicalRequest::new(MODEL);
        request
            .preamble
            .system
            .push(SystemBlock::new("sys-1", "You are terse."));
        request
            .preamble
            .system
            .push(SystemBlock::new("sys-2", "Answer in English."));
        request.items = vec![
            user("e1", "Hi."),
            RequestItem::new("e2", Item::text(ItemRole::Assistant, "Hello.")),
            user("e3", "What is 2 + 2?"),
        ];
        request.output = OutputLimits {
            max_output_tokens: Some(BilledTokens::new(1024)),
            stop_sequences: vec!["END".into()],
        };
        insta::assert_snapshot!(snapshot(&request).1);
    }

    #[test]
    fn tools() {
        let mut request = request(vec![
            user("e1", "Read a.rs, then search the web."),
            assistant(
                "e2",
                vec![
                    ContentBlock::text("Reading."),
                    ToolCallBlock::new("toolu_1", "read", json!({"path": "a.rs"})).into(),
                ],
            ),
            results("e3", vec![result("toolu_1", "fn main() {}")]),
            RequestItem::new("e4", Item::text(ItemRole::Assistant, "It is empty.")),
            user("e5", "Thanks."),
        ]);
        request.preamble.tools.push(ToolDefinition {
            source: "tool-search".into(),
            spec: ToolSpec::Native {
                provider: ANTHROPIC_NAMESPACE.clone(),
                name: "web_search".into(),
                definition: json!({"type": "web_search_20260318", "name": "web_search", "max_uses": 3}),
            },
            cache_breakpoint: None,
        });
        request.preamble.tools.push(ToolDefinition {
            source: "tool-openai-shell".into(),
            spec: ToolSpec::Native {
                provider: "openai".into(),
                name: "shell".into(),
                definition: json!({"type": "local_shell"}),
            },
            cache_breakpoint: None,
        });
        request.parallel_tool_calls = Some(false);
        insta::assert_snapshot!(snapshot(&request).1);
    }

    #[test]
    fn parallel_tool_results() {
        let request = request(vec![
            user("e1", "Compare a.rs and b.rs."),
            assistant(
                "e2",
                vec![
                    signed(
                        "",
                        "EqA1",
                        ProviderBinding::model(ANTHROPIC_NAMESPACE.clone(), MODEL),
                    ),
                    ContentBlock::text("Reading both."),
                    call("toolu_1", "a.rs"),
                    call("toolu_2", "b.rs"),
                ],
            ),
            results("e3", vec![result("toolu_1", "fn a() {}")]),
            results(
                "e4",
                vec![
                    ToolResultBlock::error("toolu_2", vec![ContentBlock::text("not found")]).into(),
                ],
            ),
            user("e5", "Also check c.rs."),
            RequestItem::new(
                "e6",
                Item::text(ItemRole::System, "The user may now approve writes."),
            ),
        ]);
        let (lowered, rendered) = snapshot(&request);
        let messages = body(&lowered)["messages"].as_array().map(Vec::len);
        assert_eq!(messages, Some(4), "the three user items share one message");
        insta::assert_snapshot!(rendered);
    }

    #[test]
    fn callers_and_toolsets_go_back_to_the_api() {
        let caller = ToolCaller {
            tool_type: "code_execution_20260120".into(),
            call_id: "srvtoolu_1".into(),
        };
        let request = request(vec![
            user("e1", "Check sales, then look at the screen."),
            assistant(
                "e2",
                vec![
                    ServerToolCallBlock {
                        provider: ANTHROPIC_NAMESPACE.clone(),
                        id: "srvtoolu_1".into(),
                        name: "code_execution".into(),
                        input: json!({"code": "print(await read(path='a.rs'))"}),
                        caller: None,
                    }
                    .into(),
                    ToolCallBlock {
                        caller: Some(caller.clone()),
                        ..ToolCallBlock::new("toolu_1", "read", json!({"path": "a.rs"}))
                    }
                    .into(),
                    ToolCallBlock {
                        toolset: Some("computer".into()),
                        ..ToolCallBlock::new("toolu_2", "screenshot", json!({}))
                    }
                    .into(),
                ],
            ),
            results(
                "e3",
                vec![result("toolu_1", "fn a() {}"), result("toolu_2", "OK")],
            ),
            assistant(
                "e4",
                vec![
                    ServerToolCallBlock {
                        provider: ANTHROPIC_NAMESPACE.clone(),
                        id: "srvtoolu_2".into(),
                        name: "web_search".into(),
                        input: json!({"query": "sales"}),
                        caller: Some(caller.clone()),
                    }
                    .into(),
                    ServerToolResultBlock {
                        provider: ANTHROPIC_NAMESPACE.clone(),
                        call_id: "srvtoolu_2".into(),
                        result_type: "web_search_tool_result".into(),
                        content: json!([]),
                        caller: Some(caller),
                    }
                    .into(),
                    ContentBlock::text("Done."),
                ],
            ),
            user("e5", "Thanks."),
        ]);
        let body = body(&checked(&request));
        let messages = &body["messages"];
        let from_code = json!({"type": "code_execution_20260120", "tool_id": "srvtoolu_1"});
        assert_eq!(messages[1]["content"][0].get("caller"), None);
        assert_eq!(messages[1]["content"][1]["caller"], from_code);
        assert_eq!(messages[1]["content"][1].get("toolset_name"), None);
        assert_eq!(messages[1]["content"][2]["toolset_name"], "computer");
        assert_eq!(messages[1]["content"][2].get("caller"), None);
        // Only the toolset member's result echoes its toolset.
        assert_eq!(messages[2]["content"][0].get("toolset_name"), None);
        assert_eq!(messages[2]["content"][1]["toolset_name"], "computer");
        assert_eq!(messages[3]["content"][0]["caller"], from_code);
        assert_eq!(messages[3]["content"][1]["caller"], from_code);
    }

    #[test]
    fn a_waiting_server_call_is_sent_only_where_the_api_can_run_it() {
        let call: ContentBlock = ServerToolCallBlock {
            provider: ANTHROPIC_NAMESPACE.clone(),
            id: "srvtoolu_1".into(),
            name: "web_search".into(),
            input: json!({"query": "serde"}),
            caller: None,
        }
        .into();
        let found: ContentBlock = ServerToolResultBlock {
            provider: ANTHROPIC_NAMESPACE.clone(),
            call_id: "srvtoolu_1".into(),
            result_type: "web_search_tool_result".into(),
            content: json!([]),
            caller: None,
        }
        .into();
        let text = ContentBlock::text("I search and read.");
        let paused = vec![
            user("e1", "Search."),
            assistant("e2", vec![text.clone(), call.clone()]),
        ];
        let mixed = vec![
            user("e1", "Search."),
            assistant("e2", vec![text, call, self::call("toolu_1", "a.rs")]),
            results("e3", vec![result("toolu_1", "fn a() {}")]),
        ];
        let answered = vec![assistant("e4", vec![found, ContentBlock::text("Done.")])];
        let more = vec![user("e5", "Go on.")];
        let empty = vec![user("e5", "")];

        // What follows the call, and whether the request can include it with
        // the server tool declared and without.
        for (items, declared, undeclared) in [
            (paused.clone(), true, None),
            ([paused.clone(), more.clone()].concat(), false, Some(false)),
            (mixed.clone(), true, Some(false)),
            ([mixed.clone(), empty].concat(), true, Some(false)),
            ([mixed.clone(), more.clone()].concat(), false, Some(false)),
            ([mixed, answered, more].concat(), true, Some(true)),
        ] {
            let mut request = request(items);
            // The harness's own function of the same name does not count.
            request
                .preamble
                .tools
                .push(function_tool("tool-search", "web_search"));
            let sends = |request: &CanonicalRequest| {
                let lowered = checked(request);
                let sent = body(&lowered)["messages"]
                    .to_string()
                    .contains("srvtoolu_1");
                let reason = "server tool call with no result, which the API can no longer run";
                let omitted = lowered.transformations.contains(&Transformation {
                    source: "e2".into(),
                    block: Some(1),
                    change: Change::Omitted {
                        reason: reason.into(),
                    },
                });
                assert_eq!(sent, !omitted);
                sent
            };
            if let Some(expected) = undeclared {
                assert_eq!(sends(&request), expected, "{:?}", request.items);
            } else {
                // Without the call, the paused turn is an ordinary prefill.
                assert_eq!(
                    violations(&request),
                    [Violation::AssistantPrefill {
                        at: "e2".into(),
                        model: MODEL.into(),
                    }]
                );
            }
            request.preamble.tools.pop();
            request.preamble.tools.push(ToolDefinition {
                source: "tool-search".into(),
                spec: ToolSpec::Native {
                    provider: ANTHROPIC_NAMESPACE.clone(),
                    name: "web_search".into(),
                    definition: json!({"type": "web_search_20250305", "name": "web_search"}),
                },
                cache_breakpoint: None,
            });
            assert_eq!(sends(&request), declared, "{:?}", request.items);
        }
    }

    #[test]
    fn cache_breakpoints() {
        let one_hour = CacheBreakpoint {
            ttl: CacheTtl::Extended,
        };
        let five_minutes = CacheBreakpoint::default();
        let mut request = request(vec![
            user("e1", "Read a.rs.").with_cache_breakpoint(five_minutes),
            assistant("e2", vec![call("toolu_1", "a.rs")]),
            results("e3", vec![result("toolu_1", "fn a() {}")]).with_cache_breakpoint(five_minutes),
            RequestItem::new("e4", Item::text(ItemRole::Assistant, "Done.")),
            user("e5", "Now b.rs.").with_cache_breakpoint(one_hour),
            assistant("e6", vec![call("toolu_2", "b.rs")]),
            results("e7", vec![result("toolu_2", "fn b() {}")]).with_cache_breakpoint(five_minutes),
        ]);
        request.preamble.tools[0].cache_breakpoint = Some(one_hour);
        request.preamble.system.push(SystemBlock {
            source: "sys-1".into(),
            text: "You are terse.".into(),
            cache_breakpoint: Some(five_minutes),
        });
        let (lowered, rendered) = snapshot(&request);
        let text = body(&lowered).to_string();
        assert_eq!(text.matches("cache_control").count(), MAX_CACHE_BREAKPOINTS);
        insta::assert_snapshot!(rendered);
    }

    #[test]
    fn replayed_thinking() {
        let mut request = request(vec![
            user("e1", "Refactor a.rs."),
            assistant(
                "e2",
                vec![
                    signed(
                        "",
                        "EqA1",
                        ProviderBinding::model(ANTHROPIC_NAMESPACE.clone(), MODEL),
                    ),
                    OpaqueBlock {
                        provider: ANTHROPIC_NAMESPACE.clone(),
                        raw: json!({"type": "redacted_thinking", "data": "EmwK"}),
                        binding: Some(ProviderBinding::provider(ANTHROPIC_NAMESPACE.clone())),
                    }
                    .into(),
                    call("toolu_1", "a.rs"),
                ],
            ),
            results("e3", vec![result("toolu_1", "fn a() {}")]),
            RequestItem::copy(
                "e4",
                Item::assistant(vec![
                    signed(
                        "Plan the change.",
                        "EqC0",
                        ProviderBinding::model(ANTHROPIC_NAMESPACE.clone(), MODEL),
                    ),
                    ContentBlock::text("Copied answer."),
                ]),
            ),
            user("e5", "Go on."),
            assistant(
                "e6",
                vec![
                    signed(
                        "Check callers.",
                        "EqS5",
                        ProviderBinding::model(ANTHROPIC_NAMESPACE.clone(), "claude-sonnet-5-5"),
                    ),
                    // A foreign item recorded before the Rust field rename
                    // must still be excluded when replaying this history.
                    serde_json::from_value(json!({
                        "type": "reasoning",
                        "summary": ["Thought about it."],
                        "encrypted": "gAAAA",
                        "provider_id": "rs_1",
                        "binding": {"provider": "openai"},
                    }))
                    .expect("recorded OpenAI reasoning"),
                    signed(
                        "Summarized thought.",
                        "EqA2",
                        ProviderBinding::model(ANTHROPIC_NAMESPACE.clone(), MODEL),
                    ),
                    ContentBlock::text("Done."),
                ],
            ),
            user("e7", "Thanks."),
        ]);
        request.reasoning = Some(ReasoningControls {
            effort: Some(ReasoningEffort::Xhigh),
            budget_tokens: None,
            summary: Some(ReasoningSummary::Auto),
        });
        let (lowered, rendered) = snapshot(&request);
        assert_eq!(
            body(&lowered)["messages"][1]["content"][0],
            json!({"type": "thinking", "thinking": "", "signature": "EqA1"})
        );
        insta::assert_snapshot!(rendered);
    }

    #[test]
    fn an_orphan_tool_result_is_rejected() {
        let request = request(vec![
            user("e1", "Hi."),
            results("e2", vec![result("toolu_9", "stray")]),
        ]);
        assert_eq!(
            rejection(&request),
            Rejection::Protocol(vec![ProtocolError::OrphanToolResult {
                call_id: "toolu_9".into(),
                at: "e2".into(),
            }])
        );
    }

    #[test]
    fn a_tool_call_with_no_result_is_rejected() {
        let request = request(vec![
            user("e1", "Read a.rs and b.rs."),
            assistant("e2", vec![call("toolu_1", "a.rs"), call("toolu_2", "b.rs")]),
            results("e3", vec![result("toolu_2", "fn b() {}")]),
        ]);
        assert_eq!(
            rejection(&request),
            Rejection::Protocol(vec![ProtocolError::ToolCallWithoutResult {
                call_id: "toolu_1".into(),
                at: "e2".into(),
            }])
        );
    }

    #[test]
    fn a_result_must_arrive_in_the_next_message() {
        // Valid in canonical terms, since the result follows its call, but
        // the Messages API wants it in the very next message.
        let request = request(vec![
            user("e1", "Read a.rs."),
            assistant("e2", vec![call("toolu_1", "a.rs")]),
            user("e3", "Wait."),
            RequestItem::new("e4", Item::text(ItemRole::Assistant, "Waiting.")),
            results("e5", vec![result("toolu_1", "fn a() {}")]),
        ]);
        assert_eq!(request.validate(), Ok(()));
        assert_eq!(
            rejection(&request),
            Rejection::Protocol(vec![
                ProtocolError::ToolCallWithoutResult {
                    call_id: "toolu_1".into(),
                    at: "e2".into(),
                },
                ProtocolError::OrphanToolResult {
                    call_id: "toolu_1".into(),
                    at: "e5".into(),
                },
            ])
        );
    }

    #[test]
    fn tool_results_must_come_first_in_their_message() {
        let request = request(vec![
            user("e1", "Read a.rs."),
            assistant("e2", vec![call("toolu_1", "a.rs")]),
            user("e3", "Hurry."),
            results("e4", vec![result("toolu_1", "fn a() {}")]),
        ]);
        assert_eq!(
            violations(&request),
            [Violation::ToolResultNotFirst {
                call_id: "toolu_1".into(),
                at: "e4".into(),
            }]
        );

        // A system item between a call and its result cannot be a system
        // message there, and as user text it would precede the result.
        let request = self::request(vec![
            user("e1", "Read a.rs."),
            assistant("e2", vec![call("toolu_1", "a.rs")]),
            RequestItem::new("e3", Item::text(ItemRole::System, "Writes are allowed.")),
            results("e4", vec![result("toolu_1", "fn a() {}")]),
        ]);
        assert_eq!(
            violations(&request),
            [Violation::ToolResultNotFirst {
                call_id: "toolu_1".into(),
                at: "e4".into(),
            }]
        );
    }

    #[test]
    fn forced_tool_choice_depends_on_the_model() {
        let mut request = request(vec![user("e1", "Read a.rs.")]);
        request.tool_choice = ToolChoice::Required;
        assert_eq!(
            violations(&request),
            [Violation::ForcedToolChoice {
                model: MODEL.into()
            }]
        );

        request.model = "claude-opus-4-8".into();
        let lowered = checked(&request);
        assert_eq!(body(&lowered)["tool_choice"], json!({"type": "any"}));

        request.tool_choice = ToolChoice::Tool {
            name: "read".into(),
        };
        request.parallel_tool_calls = Some(false);
        let lowered = checked(&request);
        assert_eq!(
            body(&lowered)["tool_choice"],
            json!({"type": "tool", "name": "read", "disable_parallel_tool_use": true})
        );

        request.tool_choice = ToolChoice::None;
        let lowered = checked(&request);
        assert_eq!(body(&lowered)["tool_choice"], json!({"type": "none"}));

        request.tool_choice = ToolChoice::Auto;
        request.parallel_tool_calls = Some(true);
        let lowered = checked(&request);
        assert_eq!(body(&lowered).get("tool_choice"), None);
    }

    #[test]
    fn prefill_is_rejected_where_the_model_has_none() {
        let mut request = request(vec![
            user("e1", "Name a color."),
            RequestItem::new("e2", Item::text(ItemRole::Assistant, "The color is")),
        ]);
        assert_eq!(
            violations(&request),
            [Violation::AssistantPrefill {
                at: "e2".into(),
                model: MODEL.into(),
            }]
        );
        request.model = "claude-haiku-4-5".into();
        checked(&request);

        // A paused server-tool turn goes back as the last message.
        let mut request = self::request(vec![
            user("e1", "Search for serde."),
            assistant(
                "e2",
                vec![
                    ServerToolCallBlock {
                        provider: ANTHROPIC_NAMESPACE.clone(),
                        id: "srvtoolu_1".into(),
                        name: "web_search".into(),
                        input: json!({"query": "serde"}),
                        caller: None,
                    }
                    .into(),
                    ServerToolResultBlock {
                        provider: ANTHROPIC_NAMESPACE.clone(),
                        call_id: "srvtoolu_1".into(),
                        result_type: "web_search_tool_result".into(),
                        content: json!([{"type": "web_search_result", "url": "https://serde.rs/"}]),
                        caller: None,
                    }
                    .into(),
                ],
            ),
        ]);
        let lowered = checked(&request);
        assert_eq!(
            body(&lowered)["messages"][1]["content"][1],
            json!({
                "type": "web_search_tool_result",
                "tool_use_id": "srvtoolu_1",
                "content": [{"type": "web_search_result", "url": "https://serde.rs/"}],
            })
        );
        request.model = "claude-sonnet-5-5".into();
        checked(&request);
    }

    #[test]
    fn ids_and_names_must_suit_the_api() {
        let mut request = request(vec![
            user("e1", "Read a.rs."),
            assistant("e2", vec![call("call.1", "a.rs")]),
            results("e3", vec![result("call.1", "fn a() {}")]),
        ]);
        request
            .preamble
            .tools
            .push(function_tool("tool-bad", "read file"));
        assert_eq!(
            violations(&request),
            [
                Violation::InvalidToolName {
                    name: "read file".into(),
                    at: "tool-bad".into(),
                },
                Violation::InvalidToolCallId {
                    call_id: "call.1".into(),
                    at: "e2".into(),
                },
            ]
        );
        assert_eq!(
            violations(&request)[1].to_string(),
            r#"tool call id "call.1" in e2 has characters the API rejects"#
        );
        assert!(is_valid_tool_name(&"x".repeat(128)));
        assert!(!is_valid_tool_name(&"x".repeat(129)));
        assert!(!is_valid_tool_call_id(""));
    }

    #[test]
    fn native_media_across_user_messages_and_tool_results() {
        use verona_content::block::DocumentBlock;
        let inline = ContentBlock::Image(ImageBlock {
            source: MediaSource::Base64 {
                media_type: verona_types::MediaType::IMAGE_PNG,
                data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+nmz8AAAAASUVORK5CYII=".into(),
            },
        });
        let pdf = ContentBlock::Document(DocumentBlock {
            source: MediaSource::File {
                provider: ANTHROPIC_NAMESPACE.clone(),
                file_id: "file_pdf".into(),
            },
            title: Some("Design".into()),
            context: Some("Submitted by the user".into()),
            enable_citations: true,
        });
        let uploaded = ContentBlock::Image(ImageBlock {
            source: MediaSource::File {
                provider: ANTHROPIC_NAMESPACE.clone(),
                file_id: "file_image".into(),
            },
        });
        let url = ContentBlock::Document(DocumentBlock {
            source: MediaSource::Url {
                url: "https://example.org/input.pdf".into(),
            },
            title: None,
            context: None,
            enable_citations: false,
        });
        let text = ContentBlock::Document(DocumentBlock {
            source: MediaSource::Text {
                media_type: verona_types::MediaType::TEXT_PLAIN,
                text: "Supplement".into(),
            },
            title: None,
            context: None,
            enable_citations: false,
        });
        let mut request = request(vec![
            RequestItem::new("user-media", Item::user(vec![inline, pdf])),
            assistant("call", vec![call("toolu_1", "image.png")]),
            results(
                "tool-media",
                vec![ToolResultBlock::new("toolu_1", vec![uploaded, url, text]).into()],
            ),
        ]);
        request.items[0].cache_breakpoint = Some(CacheBreakpoint {
            ttl: CacheTtl::Default,
        });
        let (lowered, snapshot) = snapshot(&request);
        let data = body(&lowered);
        assert_eq!(
            data["messages"][0]["content"][1]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(
            data["messages"][2]["content"][0]["content"][1]["type"],
            "document"
        );
        insta::assert_snapshot!("native_image_pdf_request", snapshot);
    }

    #[test]
    fn reasoning_controls_map_to_thinking_and_effort() {
        let cases = [
            (None, None, None, Value::Null, Value::Null),
            (
                Some(ReasoningEffort::High),
                None,
                None,
                json!({"type": "adaptive"}),
                json!({"effort": "high"}),
            ),
            (
                Some(ReasoningEffort::Minimal),
                None,
                Some(ReasoningSummary::Omitted),
                json!({"type": "adaptive", "display": "omitted"}),
                json!({"effort": "low"}),
            ),
            (
                None,
                None,
                Some(ReasoningSummary::Concise),
                json!({"type": "adaptive", "display": "summarized"}),
                Value::Null,
            ),
            (
                Some(ReasoningEffort::Max),
                Some(4096),
                Some(ReasoningSummary::Detailed),
                json!({"type": "enabled", "budget_tokens": 4096, "display": "summarized"}),
                json!({"effort": "max"}),
            ),
            (
                Some(ReasoningEffort::None),
                None,
                None,
                json!({"type": "disabled"}),
                Value::Null,
            ),
        ];
        for (effort, budget_tokens, summary, thinking, output_config) in cases {
            let mut request = request(vec![user("e1", "Hi.")]);
            request.model = "claude-opus-4-6".into();
            request.reasoning = Some(ReasoningControls {
                effort,
                budget_tokens: budget_tokens.map(BilledTokens::new),
                summary,
            });
            let body = body(&checked(&request));
            let field = |name: &str| body.get(name).cloned().unwrap_or(Value::Null);
            assert_eq!(field("thinking"), thinking, "{effort:?} {budget_tokens:?}");
            assert_eq!(field("output_config"), output_config, "{effort:?}");
        }
        let request = request(vec![user("e1", "Hi.")]);
        let body = body(&checked(&request));
        assert_eq!(body.get("thinking"), None);
        assert_eq!(body["max_tokens"], DEFAULT_MAX_TOKENS);
    }

    #[test]
    fn model_profiles_reject_unsupported_settings_before_transport() {
        let cases = [
            ("claude-opus-5-5", Some(ReasoningEffort::None), None, false),
            ("claude-opus-5-5", None, Some(2048), false),
            (
                "claude-sonnet-5-5",
                Some(ReasoningEffort::None),
                None,
                false,
            ),
            ("claude-opus-4-6", Some(ReasoningEffort::Xhigh), None, false),
            (
                "claude-opus-4-6",
                Some(ReasoningEffort::Max),
                Some(4096),
                true,
            ),
            ("claude-sonnet-4-6", Some(ReasoningEffort::Max), None, true),
            (
                "claude-haiku-4-5-20251001",
                Some(ReasoningEffort::Medium),
                None,
                false,
            ),
            ("claude-haiku-4-5-20251001", None, Some(4096), true),
            (
                "us.anthropic.claude-opus-4-5-20251101-v1:0",
                Some(ReasoningEffort::Max),
                Some(2048),
                false,
            ),
            ("claude-unknown", Some(ReasoningEffort::High), None, false),
            ("claude-unknown", None, None, true),
        ];
        for (model, effort, budget_tokens, valid) in cases {
            let mut req = request(vec![user("input", "ok")]);
            req.model = model.into();
            req.reasoning = Some(ReasoningControls {
                effort,
                budget_tokens: budget_tokens.map(BilledTokens::new),
                summary: None,
            });
            assert_eq!(
                lower(&req).is_ok(),
                valid,
                "{model} {effort:?} {budget_tokens:?}"
            );
        }
        let mut legacy = request(vec![user("input", "ok")]);
        legacy.model = "claude-opus-4-5".into();
        legacy.reasoning = Some(ReasoningControls {
            effort: Some(ReasoningEffort::High),
            ..ReasoningControls::default()
        });
        let sent = body(&checked(&legacy));
        assert_eq!(sent["output_config"]["effort"], "high");
        assert!(sent.get("thinking").is_none());
    }

    #[test]
    fn raw_and_canonical_controls_obey_the_same_model_rules() {
        let cases = [
            (
                "claude-opus-5",
                json!({"thinking":{"type":"disabled"},"output_config":{"effort":"max"}}),
                false,
            ),
            (
                "claude-sonnet-5",
                json!({"thinking":{"type":"disabled"},"output_config":{"effort":"max"}}),
                true,
            ),
            (
                "claude-sonnet-5-5",
                json!({"thinking":{"type":"between_tools","display":"omitted"}}),
                false,
            ),
            (
                "claude-sonnet-5-5",
                json!({"thinking":{"type":"between_tools"},"output_config":{"effort":"max"}}),
                false,
            ),
            (
                "claude-opus-4-7",
                json!({"thinking":{"type":"enabled","budget_tokens":4096}}),
                false,
            ),
            (
                "claude-opus-4-6",
                json!({"thinking":{"type":"adaptive","budget_tokens":4096}}),
                false,
            ),
            (
                "claude-opus-4-6",
                json!({"thinking":{"type":"enabled","budget_tokens":10}}),
                false,
            ),
            (
                "claude-opus-5-5",
                json!({"thinking":{"type":"adaptive","display":"updates"}}),
                false,
            ),
            (
                "claude-opus-5-5",
                json!({"betas":["thinking-display-updates-2026-08-18"],"thinking":{"type":"adaptive","display":"updates"}}),
                true,
            ),
        ];
        for (model, extra, valid) in cases {
            let mut req = with_extras(&extra);
            req.model = model.into();
            assert_eq!(lower(&req).is_ok(), valid, "{model} {extra}");
        }
    }

    #[test]
    fn manual_interleaved_budget_spans_tool_calls_only_on_supported_models() {
        for (model, tools, beta, valid) in [
            ("claude-sonnet-4-6", true, true, true),
            ("claude-haiku-4-5-20251001", true, true, true),
            ("claude-sonnet-4-6", false, true, false),
            ("claude-sonnet-4-6", true, false, false),
            ("claude-opus-4-6", true, true, false),
            ("claude-opus-4-7", true, true, false),
        ] {
            for raw in [true, false] {
                let mut extra = json!({});
                if beta {
                    extra["betas"] = json!(["interleaved-thinking-2025-05-14"]);
                }
                if raw {
                    extra["thinking"] = json!({"type":"enabled","budget_tokens":16000});
                }
                let mut req = with_extras(&extra);
                req.model = model.into();
                req.output.max_output_tokens = Some(BilledTokens::new(8192));
                if !tools {
                    req.preamble.tools.clear();
                }
                if !raw {
                    req.reasoning = Some(ReasoningControls {
                        budget_tokens: Some(BilledTokens::new(16000)),
                        ..ReasoningControls::default()
                    });
                }
                assert_eq!(
                    lower(&req).is_ok(),
                    valid,
                    "{model}, tools={tools}, beta={beta}, raw={raw}"
                );
            }
        }
    }

    proptest::proptest! {
        #[test]
        fn dated_deployments_apply_the_same_budget_rules(
            date in "[0-9]{8}", budget in 0u32..100_000, max in 1u32..100_000
        ) {
            let mut req=request(vec![user("input","ok")]);
            req.output.max_output_tokens=Some(BilledTokens::new(max.into()));
            req.model = format!("anthropic.claude-opus-4-6-{date}-v1:0").into();
            req.reasoning=Some(ReasoningControls{budget_tokens:Some(BilledTokens::new(budget.into())),..ReasoningControls::default()});
            proptest::prop_assert_eq!(lower(&req).is_ok(), (MIN_THINKING_BUDGET..max).contains(&budget));
        }
    }

    #[test]
    fn a_token_count_too_wide_for_the_api_is_a_violation_not_truncated() {
        let largest = BilledTokens::new(u32::MAX.into());
        let above = BilledTokens::new(u64::from(u32::MAX) + 1);
        let mut request = request(vec![user("e1", "Hi.")]);
        request.output.max_output_tokens = Some(largest);
        assert_eq!(body(&checked(&request))["max_tokens"], u32::MAX);

        for tokens in [above, BilledTokens::new(u64::MAX)] {
            request.output.max_output_tokens = Some(tokens);
            assert_eq!(
                violations(&request),
                [Violation::TokensOutOfRange {
                    field: "max_tokens",
                    tokens,
                }]
            );
        }

        request.model = "claude-opus-4-6".into();
        request.output.max_output_tokens = Some(BilledTokens::new(8192));
        request.reasoning = Some(ReasoningControls {
            budget_tokens: Some(above),
            ..ReasoningControls::default()
        });
        assert_eq!(
            violations(&request),
            [Violation::TokensOutOfRange {
                field: "thinking.budget_tokens",
                tokens: above,
            }]
        );
        assert_eq!(
            Violation::TokensOutOfRange {
                field: "max_tokens",
                tokens: above,
            }
            .to_string(),
            "max_tokens is 4294967296 tokens, above the API's limit of 4294967295"
        );
    }

    #[test]
    fn contradictory_reasoning_is_rejected() {
        let mut request = request(vec![user("e1", "Hi.")]);
        request.model = "claude-opus-4-6".into();
        request.output.max_output_tokens = Some(BilledTokens::new(2048));
        for (budget, max) in [(512, 2048), (2048, 2048)] {
            request.reasoning = Some(ReasoningControls {
                effort: None,
                budget_tokens: Some(BilledTokens::new(budget.into())),
                summary: None,
            });
            assert_eq!(
                violations(&request),
                [Violation::InvalidThinkingBudget {
                    budget_tokens: budget,
                    max_tokens: max,
                }]
            );
        }
        request.reasoning = Some(ReasoningControls {
            effort: Some(ReasoningEffort::None),
            budget_tokens: Some(BilledTokens::new(1024)),
            summary: Some(ReasoningSummary::Auto),
        });
        assert_eq!(
            violations(&request),
            [
                Violation::ConflictingReasoning {
                    other: "a thinking budget",
                },
                Violation::ConflictingReasoning {
                    other: "a reasoning summary",
                },
            ]
        );
    }

    fn with_extras(extras: &Value) -> CanonicalRequest {
        let mut request = request(vec![user("e1", "Hi.")]);
        request.extras.insert(
            ANTHROPIC_NAMESPACE.clone(),
            extras.as_object().cloned().expect("an object"),
        );
        request
    }

    #[test]
    fn extras_become_fields_and_headers() {
        let mut request = with_extras(&json!({
            "betas": ["fast-mode-2026-02-01", "task-budgets-2026-03-13"],
            "metadata": {"user_id": "u-1"},
            "speed": "fast",
            "output_config": {"task_budget": {"type": "tokens", "total": 64000}},
        }));
        request.reasoning = Some(ReasoningControls {
            effort: Some(ReasoningEffort::High),
            ..ReasoningControls::default()
        });
        request.extras.insert(
            "openai".into(),
            json!({"store": false})
                .as_object()
                .cloned()
                .expect("object"),
        );
        let lowered = checked(&request);
        assert_eq!(
            lowered.headers,
            [
                ("anthropic-version".to_owned(), API_VERSION.to_owned()),
                (
                    "anthropic-beta".to_owned(),
                    "fast-mode-2026-02-01,task-budgets-2026-03-13".to_owned()
                ),
            ]
        );
        let body = body(&lowered);
        assert_eq!(body["metadata"], json!({"user_id": "u-1"}));
        assert_eq!(body["speed"], "fast");
        assert_eq!(body.get("store"), None);
        assert_eq!(
            body["output_config"],
            json!({"effort": "high", "task_budget": {"type": "tokens", "total": 64000}})
        );
    }

    #[test]
    fn extras_may_not_override_the_adapter() {
        let mut request = with_extras(&json!({
            "model": "claude-fable-5-2",
            "output_config": {"effort": "low"},
            "stop_sequences": ["X"],
            "betas": "fast-mode",
        }));
        request.reasoning = Some(ReasoningControls {
            effort: Some(ReasoningEffort::High),
            ..ReasoningControls::default()
        });
        request.output.stop_sequences = vec!["END".into()];
        assert_eq!(
            violations(&request),
            [
                Violation::InvalidExtra {
                    key: "betas".into(),
                    problem: "must be an array of strings",
                },
                Violation::ConflictingExtra {
                    key: "model".into(),
                },
                Violation::ConflictingExtra {
                    key: "output_config.effort".into(),
                },
                Violation::ConflictingExtra {
                    key: "stop_sequences".into(),
                },
            ]
        );
        // Fields the adapter leaves unset are the extras' to set.
        let mut request = with_extras(&json!({"thinking": {"type": "between_tools"}}));
        request.model = "claude-sonnet-5-5".into();
        let body = body(&checked(&request));
        assert_eq!(body["thinking"], json!({"type": "between_tools"}));
    }

    #[test]
    fn a_top_level_cache_control_takes_a_breakpoint_slot() {
        let mut request = with_extras(&json!({"cache_control": {"type": "ephemeral"}}));
        request.preamble.tools[0].cache_breakpoint = Some(CacheBreakpoint::default());
        request.preamble.system = (1..=3)
            .map(|n| SystemBlock {
                source: format!("sys-{n}").into(),
                text: format!("Rule {n}."),
                cache_breakpoint: Some(CacheBreakpoint::default()),
            })
            .collect();
        let lowered = checked(&request);
        assert_eq!(
            body(&lowered).to_string().matches("cache_control").count(),
            MAX_CACHE_BREAKPOINTS
        );
        let dropped: Vec<_> = lowered
            .transformations
            .iter()
            .map(|change| change.source.as_str())
            .collect();
        assert_eq!(dropped, ["sys-1"]);
    }

    #[test]
    fn cache_controls_in_verbatim_content_take_slots() {
        let mut request = request(vec![
            RequestItem::new(
                "e1",
                Item::user(vec![
                    OpaqueBlock::new(
                        ANTHROPIC_NAMESPACE.clone(),
                        json!({"type": "search_result", "source": "s", "title": "t",
                               "content": [], "cache_control": {"type": "ephemeral"}}),
                    )
                    .into(),
                ]),
            ),
            assistant("e2", vec![call("toolu_1", "a.rs")]),
            results(
                "e3",
                vec![
                    ToolResultBlock::new(
                        "toolu_1",
                        vec![
                            OpaqueBlock::new(
                                ANTHROPIC_NAMESPACE.clone(),
                                json!({"type": "tool_reference", "tool_name": "read",
                                       "cache_control": {"type": "ephemeral"}}),
                            )
                            .into(),
                        ],
                    )
                    .into(),
                ],
            )
            .with_cache_breakpoint(CacheBreakpoint::default()),
        ]);
        request.preamble.tools.push(ToolDefinition {
            source: "tool-search".into(),
            spec: ToolSpec::Native {
                provider: ANTHROPIC_NAMESPACE.clone(),
                name: "web_search".into(),
                definition: json!({"type": "web_search_20260318", "name": "web_search",
                                   "cache_control": {"type": "ephemeral"}}),
            },
            cache_breakpoint: None,
        });
        request.preamble.system = (1..=2)
            .map(|n| SystemBlock {
                source: format!("sys-{n}").into(),
                text: format!("Rule {n}."),
                cache_breakpoint: Some(CacheBreakpoint::default()),
            })
            .collect();
        // Three slots are taken by verbatim content, so only the first of
        // the three canonical breakpoints fits.
        let lowered = checked(&request);
        assert_eq!(
            body(&lowered).to_string().matches("cache_control").count(),
            MAX_CACHE_BREAKPOINTS
        );
        let dropped: Vec<_> = lowered
            .transformations
            .iter()
            .map(|change| change.source.as_str())
            .collect();
        assert_eq!(dropped, ["sys-2", "e3"]);

        // Verbatim content alone over the limit cannot be fixed by dropping.
        request.extras.insert(
            ANTHROPIC_NAMESPACE.clone(),
            json!({"cache_control": {"type": "ephemeral"}})
                .as_object()
                .cloned()
                .expect("object"),
        );
        request.preamble.tools.push(ToolDefinition {
            source: "tool-fetch".into(),
            spec: ToolSpec::Native {
                provider: ANTHROPIC_NAMESPACE.clone(),
                name: "web_fetch".into(),
                definition: json!({"type": "web_fetch_20260318", "name": "web_fetch",
                                   "cache_control": {"type": "ephemeral"}}),
            },
            cache_breakpoint: None,
        });
        assert_eq!(
            violations(&request),
            [Violation::TooManyCacheBreakpoints { count: 5 }]
        );
    }

    #[test]
    fn forced_tool_choice_cannot_take_a_thinking_budget() {
        let mut request = request(vec![user("e1", "Read a.rs.")]);
        request.model = "claude-haiku-4-5".into();
        request.tool_choice = ToolChoice::Required;
        request.reasoning = Some(ReasoningControls {
            effort: None,
            budget_tokens: Some(BilledTokens::new(2048)),
            summary: None,
        });
        assert_eq!(
            violations(&request),
            [Violation::ForcedToolChoiceWithThinkingBudget]
        );

        // Adaptive thinking does not block forced tool use.
        request.model = "claude-opus-5".into();
        request.reasoning = Some(ReasoningControls {
            effort: Some(ReasoningEffort::High),
            ..ReasoningControls::default()
        });
        let body = body(&checked(&request));
        assert_eq!(body["tool_choice"], json!({"type": "any"}));
        assert_eq!(body["thinking"], json!({"type": "adaptive"}));
    }

    #[test]
    fn a_breakpoint_needs_a_block_to_sit_on() {
        let mut request = request(vec![
            user("e1", "Hi."),
            RequestItem::copy(
                "e2",
                Item::assistant(vec![signed(
                    "",
                    "EqA1",
                    ProviderBinding::model(ANTHROPIC_NAMESPACE.clone(), MODEL),
                )]),
            )
            .with_cache_breakpoint(CacheBreakpoint::default()),
            user("e3", "Go on."),
        ]);
        request.preamble.system.push(SystemBlock {
            source: "sys-empty".into(),
            text: String::new(),
            cache_breakpoint: Some(CacheBreakpoint::default()),
        });
        let lowered = checked(&request);
        let changes: Vec<_> = lowered
            .transformations
            .iter()
            .map(|change| (change.source.as_str(), change.block, &change.change))
            .collect();
        assert!(matches!(
            changes.as_slice(),
            [
                ("sys-empty", None, Change::Omitted { .. }),
                ("sys-empty", None, Change::CacheBreakpointDropped { .. }),
                ("e2", Some(0), Change::OmittedBound),
                ("e2", None, Change::CacheBreakpointDropped { .. }),
            ]
        ));
        assert!(!body(&lowered).to_string().contains("cache_control"));
        // The bound block was the whole assistant turn, so the user turns
        // around it now share one message.
        assert_eq!(body(&lowered)["messages"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn system_items_become_system_messages_where_allowed() {
        let notice = |source: &str| {
            RequestItem::new(source, Item::text(ItemRole::System, "Writes are allowed."))
        };
        let roles = |request: &CanonicalRequest| -> Vec<String> {
            body(&checked(request))["messages"]
                .as_array()
                .expect("messages")
                .iter()
                .map(|message| message["role"].as_str().expect("role").to_owned())
                .collect()
        };

        // After a user turn and before an assistant turn.
        let mut request = request(vec![
            user("e1", "Hi."),
            notice("e2"),
            notice("e3"),
            RequestItem::new("e4", Item::text(ItemRole::Assistant, "Hello.")),
            user("e5", "Bye."),
        ]);
        assert_eq!(roles(&request), ["user", "system", "assistant", "user"]);

        // Not before a user turn: sent as user text instead.
        request.items.remove(3);
        assert_eq!(roles(&request), ["user"]);
        let lowered = checked(&request);
        let converted = lowered
            .transformations
            .iter()
            .filter(|change| matches!(change.change, Change::Converted { .. }))
            .count();
        assert_eq!(converted, 2);

        // Not on a model without a mid-conversation system role.
        let mut request = self::request(vec![user("e1", "Hi."), notice("e2")]);
        request.model = "claude-sonnet-5".into();
        assert_eq!(roles(&request), ["user"]);
        request.model = MODEL.into();
        assert_eq!(roles(&request), ["user", "system"]);
    }

    #[test]
    fn content_the_api_cannot_take_is_omitted_and_recorded() {
        let cited = TextBlock {
            text: "Serde is a framework.".into(),
            citations: vec![
                Citation {
                    target: verona_content::block::CitationTarget::Url {
                        url: "https://serde.rs/".into(),
                    },
                    cited_text: None,
                    title: None,
                    native: Some(NativePayload {
                        provider: ANTHROPIC_NAMESPACE.clone(),
                        value: json!({"type": "web_search_result_location", "encrypted_index": "Eo8B"}),
                    }),
                },
                Citation {
                    target: verona_content::block::CitationTarget::Other,
                    cited_text: None,
                    title: None,
                    native: None,
                },
            ],
            // The label of another provider. The text is whole without it, so
            // leaving it out is no omission (#1268).
            native: Some(NativePayload {
                provider: "openai".into(),
                value: json!({"phase": "final_answer"}),
            }),
        };
        let request = request(vec![
            RequestItem::new(
                "e1",
                Item::user(vec![
                    ContentBlock::text(""),
                    TextBlock {
                        text: "Quote this.".into(),
                        citations: cited.citations.clone(),
                        ..TextBlock::default()
                    }
                    .into(),
                    OpaqueBlock::new("openai", json!({"type": "input_file"})).into(),
                ]),
            ),
            assistant(
                "e2",
                vec![
                    cited.into(),
                    ServerToolCallBlock {
                        provider: "openai".into(),
                        id: "ws_1".into(),
                        name: "web_search".into(),
                        input: json!({}),
                        caller: None,
                    }
                    .into(),
                    ServerToolResultBlock {
                        provider: "openai".into(),
                        call_id: "ws_1".into(),
                        result_type: "web_search_call".into(),
                        content: json!({}),
                        caller: None,
                    }
                    .into(),
                    ReasoningBlock {
                        text: "Unsigned.".into(),
                        ..ReasoningBlock::default()
                    }
                    .into(),
                    ToolCallBlock::new("toolu_1", "read", json!("{\"path\": \"a.")).into(),
                ],
            ),
            results("e3", vec![result("toolu_1", "")]),
        ]);
        insta::assert_snapshot!(snapshot(&request).1);
    }

    #[test]
    fn model_rules_match_base_ids() {
        let opus = ModelRules::for_model("claude-opus-5-5");
        for id in [
            "us.anthropic.claude-opus-5-5",
            "anthropic.claude-opus-5-5",
            "claude-opus-5-5@20260101",
        ] {
            assert_eq!(ModelRules::for_model(id), opus, "{id}");
        }
        let haiku = ModelRules::for_model("claude-haiku-4-5");
        assert!(haiku.assistant_prefill && haiku.forced_tool_choice && !haiku.system_messages);
        for id in [
            "claude-haiku-4-5-20251001",
            "anthropic.claude-haiku-4-5-20251001-v1:0",
        ] {
            assert_eq!(ModelRules::for_model(id), haiku, "{id}");
        }
        let opus_5 = ModelRules::for_model("claude-opus-5");
        assert!(opus_5.forced_tool_choice && opus_5.system_messages);
        assert_ne!(opus_5, opus);
        assert_eq!(
            ModelRules::for_model("some-local-model"),
            ModelRules::default()
        );
    }

    #[test]
    fn rejections_convert_to_lower_errors() {
        let protocol = Rejection::Protocol(vec![ProtocolError::EmptyItem { at: "e1".into() }]);
        assert!(
            matches!(LowerError::from(protocol), LowerError::Protocol(errors) if errors.len() == 1)
        );

        let violations = Rejection::Violations(vec![
            Violation::ForcedToolChoice {
                model: MODEL.into(),
            },
            Violation::ConflictingExtra {
                key: "model".into(),
            },
        ]);
        let LowerError::Unsupported { what } = LowerError::from(violations) else {
            panic!("expected an unsupported error");
        };
        assert_eq!(
            what,
            "the request breaks Messages API rules in 2 ways, first: \
             claude-opus-5-5 does not accept a forced tool choice"
        );
    }

    #[test]
    fn a_rejection_shows_the_cause_of_its_first_violation() {
        let media = Violation::Media {
            at: "e1".into(),
            block: 2,
            reason: MediaError::Invalid("unsupported image MIME type"),
        };
        assert_eq!(media.to_string(), "block 2 of e1");
        assert_eq!(
            Rejection::Violations(vec![media.clone()]).to_string(),
            "the request breaks Messages API rules: block 2 of e1: unsupported image MIME type"
        );
        assert_eq!(
            Rejection::Violations(vec![media.clone(), media]).to_string(),
            "the request breaks Messages API rules in 2 ways, first: \
             block 2 of e1: unsupported image MIME type"
        );
    }
}
