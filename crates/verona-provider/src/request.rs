//! The canonical request every adapter lowers.
//!
//! Owned by #51: Define canonical content blocks and the provider interface.
//!
//! A [`CanonicalRequest`] says what to send without saying how any provider
//! spells it: a model id, a [`Preamble`] of system blocks and tool
//! definitions, ordered [`RequestItem`]s, cache breakpoints, reasoning
//! controls, output limits, a tool choice, and provider-specific extras.
//!
//! Every element (system block, tool definition, item) carries a
//! [`RequestSourceRef`] the caller assigns, naming where the element came
//! from: a preamble element ([`PreambleSource`]) or, for the engine's items,
//! the context entry. A lowered request maps its body back to these
//! references (spec section 13).
//!
//! [`CanonicalRequest::validate`] checks the provider-neutral protocol rules,
//! such as every tool call having exactly one result. Adapters run it before
//! lowering and add their own provider-specific checks.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use verona_content::block::ContentBlock;
use verona_content::item::{Item, Role};
use verona_types::{BilledTokens, BindingNamespace, ModelId, ToolCallId};

use crate::error::ProtocolError;

/// A reference from a request element back to where it came from.
///
/// The caller assigns it, and lowering maps the parts of the body back to it
/// (`SourceMap` in [`crate::adapter`]). Its text takes one of two forms:
///
/// - `preamble:` and what it names, for a system block or tool definition of
///   the preamble. [`RequestSourceRef::preamble`] writes one from a
///   [`PreambleSource`], and [`RequestSourceRef::as_preamble`] reads it back.
///   Build and read these only through the two, never by formatting or
///   splitting the text.
/// - Any other text the caller chooses. The engine uses a context entry's
///   id, followed by `#` and an occurrence number when one entry is placed
///   more than once.
///
/// Adapters copy it into source maps and transformation records. The only
/// one an adapter reads is [`ToolLoad::SEARCH_SOURCE`]. Recorded requests
/// and source maps keep the text, so the text of every form stays as it is.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RequestSourceRef(String);

impl RequestSourceRef {
    /// A reference with the given text.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The source of a preamble element: `preamble:` and what `source`
    /// names.
    #[must_use]
    pub fn preamble(source: PreambleSource<'_>) -> Self {
        Self(source.to_string())
    }

    /// The preamble element this reference names, or `None` when it is not
    /// a preamble source or names an element in a form this version does not
    /// know.
    #[must_use]
    pub fn as_preamble(&self) -> Option<PreambleSource<'_>> {
        PreambleSource::parse(&self.0)
    }

    /// The reference's text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RequestSourceRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl PartialEq<str> for RequestSourceRef {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl From<&str> for RequestSourceRef {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for RequestSourceRef {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<PreambleSource<'_>> for RequestSourceRef {
    fn from(source: PreambleSource<'_>) -> Self {
        Self::preamble(source)
    }
}

/// The preamble element a `preamble:` request source names: one system block
/// or tool definition.
///
/// Its text form, which [`RequestSourceRef::preamble`] writes and
/// [`RequestSourceRef::as_preamble`] reads, is `preamble:` followed by the
/// form each variant gives. A name in [`PreambleSource::Block`],
/// [`PreambleSource::Builtin`] or the `tool` of [`PreambleSource::Script`]
/// contains no `:`, so that the text reads back as the same variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PreambleSource<'a> {
    /// System block `index` of the configured system prompt:
    /// `preamble:system:<index>`.
    System(usize),
    /// A system block the harness adds under a name of its own:
    /// `preamble:<name>`, such as `preamble:optional-tools`.
    Block(&'a str),
    /// A registered tool's definition: `preamble:tool:<name>`.
    Tool(&'a str),
    /// A tool a parent session gives a child session:
    /// `preamble:child-tool:<name>`.
    ChildTool(&'a str),
    /// A tool from a client's MCP server: `preamble:client-tool:<name>`.
    ClientTool(&'a str),
    /// A tool the harness defines itself, under a stable name that does not
    /// change with the tool's name: `preamble:verona:<name>`, such as
    /// `preamble:verona:tool_search`.
    Builtin(&'a str),
    /// A script tool and the fingerprint of the tool stubs it was built
    /// with: `preamble:verona:scripts:<tool>:<stubs>`.
    Script {
        /// The script tool's name.
        tool: &'a str,
        /// The stubs' fingerprint.
        stubs: &'a str,
    },
}

impl<'a> PreambleSource<'a> {
    const PREFIX: &'static str = "preamble:";
    const SCRIPTS: &'static str = "verona:scripts:";

    fn parse(text: &'a str) -> Option<Self> {
        let rest = text.strip_prefix(Self::PREFIX)?;
        if let Some(script) = rest.strip_prefix(Self::SCRIPTS) {
            let (tool, stubs) = script.split_once(':')?;
            return Some(Self::Script { tool, stubs });
        }
        let Some((kind, name)) = rest.split_once(':') else {
            return Some(Self::Block(rest));
        };
        match kind {
            // Only the digits `Display` writes, so that the text reads back
            // exactly: no sign and no leading zero. Anything else is unknown.
            "system" if name == "0" || (!name.starts_with('0') && is_digits(name)) => {
                name.parse().ok().map(Self::System)
            }
            "tool" => Some(Self::Tool(name)),
            "child-tool" => Some(Self::ChildTool(name)),
            "client-tool" => Some(Self::ClientTool(name)),
            "verona" => Some(Self::Builtin(name)),
            _ => None,
        }
    }
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

impl fmt::Display for PreambleSource<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let prefix = Self::PREFIX;
        match self {
            Self::System(index) => write!(f, "{prefix}system:{index}"),
            Self::Block(name) => write!(f, "{prefix}{name}"),
            Self::Tool(name) => write!(f, "{prefix}tool:{name}"),
            Self::ChildTool(name) => write!(f, "{prefix}child-tool:{name}"),
            Self::ClientTool(name) => write!(f, "{prefix}client-tool:{name}"),
            Self::Builtin(name) => write!(f, "{prefix}verona:{name}"),
            Self::Script { tool, stubs } => write!(f, "{prefix}{}{tool}:{stubs}", Self::SCRIPTS),
        }
    }
}

/// Everything needed to prepare one model invocation, in provider-neutral form.
///
/// ```
/// use verona_content::item::{Item, Role};
/// use verona_provider::request::{CanonicalRequest, RequestItem, SystemBlock};
///
/// let mut request = CanonicalRequest::new("claude-opus-5-5");
/// request.preamble.system.push(SystemBlock::new("sys-1", "You are terse."));
/// request.items.push(RequestItem::new("entry-1", Item::text(Role::User, "Hi.")));
/// assert!(request.validate().is_ok());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalRequest {
    /// The model to invoke.
    pub model: ModelId,
    /// System instructions and tool definitions, fixed for an epoch.
    pub preamble: Preamble,
    /// The sequence, in order.
    pub items: Vec<RequestItem>,
    /// Reasoning controls. `None` leaves the provider's defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningControls>,
    /// Limits on the response.
    #[serde(default)]
    pub output: OutputLimits,
    /// Whether and which tool the model must call.
    #[serde(default)]
    pub tool_choice: ToolChoice,
    /// Whether the model may call several tools in one turn. `None` leaves
    /// the provider's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
    /// The final response schema requested from a capable provider (#259).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    /// Provider-specific request fields, by namespace. An adapter that
    /// speaks Anthropic Messages reads the `"anthropic"` entry whatever its
    /// id, so Bedrock and Vertex AI (for Claude models) read the same entry
    /// as the Anthropic adapter. An adapter that speaks any other dialect
    /// reads the entry under its own [`AdapterInfo::id`].
    /// [`WireDialect::extras_key`] names the key for an adapter and model.
    /// Each adapter reads only its own entry and records or rejects anything
    /// it could not apply.
    ///
    /// [`AdapterInfo::id`]: crate::adapter::AdapterInfo::id
    /// [`WireDialect::extras_key`]: crate::adapter::WireDialect::extras_key
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extras: BTreeMap<BindingNamespace, Map<String, Value>>,
}

impl CanonicalRequest {
    /// An empty request for `model`, with provider defaults for everything
    /// else.
    #[must_use]
    pub fn new(model: impl Into<ModelId>) -> Self {
        Self {
            model: model.into(),
            preamble: Preamble::default(),
            items: Vec::new(),
            reasoning: None,
            output: OutputLimits::default(),
            tool_choice: ToolChoice::default(),
            parallel_tool_calls: None,
            output_schema: None,
            extras: BTreeMap::new(),
        }
    }

    /// Every source reference in the request, in request order: system
    /// blocks, then tool definitions, then items.
    pub fn sources(&self) -> impl Iterator<Item = &RequestSourceRef> {
        let system = self.preamble.system.iter().map(|block| &block.source);
        let tools = self.preamble.tools.iter().map(|tool| &tool.source);
        let items = self.items.iter().map(|item| &item.source);
        system.chain(tools).chain(items)
    }

    /// The item with the given source reference.
    #[must_use]
    pub fn item(&self, source: &RequestSourceRef) -> Option<&RequestItem> {
        self.items.iter().find(|item| &item.source == source)
    }

    /// Check the provider-neutral protocol rules.
    ///
    /// The rules: source references are unique; tool names are unique; a
    /// forced tool choice names a declared tool; no item is empty; tool calls
    /// and reasoning appear only in assistant items and tool results only in
    /// user items; and every tool call has exactly one result in a later item,
    /// while every result answers exactly one earlier call. Adjacency rules
    /// (whether a result must follow its call immediately) belong to the
    /// provider and are checked by its adapter.
    ///
    /// # Errors
    ///
    /// Every violation found, in request order.
    pub fn validate(&self) -> Result<(), Vec<ProtocolError>> {
        let mut errors = Vec::new();
        self.check_unique_sources(&mut errors);
        self.check_tools(&mut errors);
        self.check_items(&mut errors);
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    fn check_unique_sources(&self, errors: &mut Vec<ProtocolError>) {
        let mut seen = BTreeSet::new();
        for source in self.sources() {
            if !seen.insert(source) {
                errors.push(ProtocolError::DuplicateSource { at: source.clone() });
            }
        }
    }

    fn check_tools(&self, errors: &mut Vec<ProtocolError>) {
        let mut names = BTreeSet::new();
        for tool in &self.preamble.tools {
            if !names.insert(tool.spec.name()) {
                errors.push(ProtocolError::DuplicateToolName {
                    name: tool.spec.name().to_owned(),
                    at: tool.source.clone(),
                });
            }
        }
        if let ToolChoice::Tool { name } = &self.tool_choice
            && !names.contains(name.as_str())
        {
            errors.push(ProtocolError::UnknownToolChoice { name: name.clone() });
        }
    }

    fn check_items(&self, errors: &mut Vec<ProtocolError>) {
        /// What validation knows about one tool call.
        struct CallState<'a> {
            item: usize,
            source: &'a RequestSourceRef,
            answered: bool,
        }

        let mut calls: HashMap<&ToolCallId, CallState<'_>> = HashMap::new();
        let mut call_order: Vec<&ToolCallId> = Vec::new();

        for (item_index, item) in self.items.iter().enumerate() {
            let source = &item.source;
            if item.item.content.is_empty() {
                errors.push(ProtocolError::EmptyItem { at: source.clone() });
            }
            for (index, block) in item.item.content.iter().enumerate() {
                let allowed = match block {
                    ContentBlock::ToolCall(_)
                    | ContentBlock::Reasoning(_)
                    | ContentBlock::ServerToolCall(_)
                    | ContentBlock::ServerToolResult(_) => item.item.role == Role::Assistant,
                    ContentBlock::ToolResult(_) => item.item.role == Role::User,
                    _ => true,
                };
                if !allowed {
                    errors.push(ProtocolError::MisplacedBlock {
                        at: source.clone(),
                        block: index,
                        kind: block.kind(),
                        role: item.item.role,
                    });
                }
                match block {
                    ContentBlock::ToolCall(call) => {
                        if calls.contains_key(&call.id) {
                            errors.push(ProtocolError::DuplicateToolCall {
                                call_id: call.id.clone(),
                                at: source.clone(),
                            });
                        } else {
                            calls.insert(
                                &call.id,
                                CallState {
                                    item: item_index,
                                    source,
                                    answered: false,
                                },
                            );
                            call_order.push(&call.id);
                        }
                    }
                    ContentBlock::ToolResult(result) => {
                        let call_id = result.call_id.clone();
                        match calls.get_mut(&result.call_id) {
                            // A result must come in a later item than its call.
                            None => errors.push(ProtocolError::OrphanToolResult {
                                call_id,
                                at: source.clone(),
                            }),
                            Some(call) if call.item == item_index => {
                                errors.push(ProtocolError::OrphanToolResult {
                                    call_id,
                                    at: source.clone(),
                                });
                            }
                            Some(call) if call.answered => {
                                errors.push(ProtocolError::DuplicateToolResult {
                                    call_id,
                                    at: source.clone(),
                                });
                            }
                            Some(call) => call.answered = true,
                        }
                    }
                    _ => {}
                }
            }
        }

        for call_id in call_order {
            if let Some(call) = calls.get(call_id)
                && !call.answered
            {
                errors.push(ProtocolError::ToolCallWithoutResult {
                    call_id: call_id.clone(),
                    at: call.source.clone(),
                });
            }
        }
    }
}

/// The part of a request that precedes the sequence, fixed for an epoch
/// (spec section 4.3).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Preamble {
    /// System instruction blocks, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system: Vec<SystemBlock>,
    /// Tools the model may call, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDefinition>,
}

/// One block of system instructions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemBlock {
    /// Where the block came from.
    pub source: RequestSourceRef,
    /// The instructions.
    pub text: String,
    /// A cache breakpoint after this block, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_breakpoint: Option<CacheBreakpoint>,
}

impl SystemBlock {
    /// A system block with no cache breakpoint.
    #[must_use]
    pub fn new(source: impl Into<RequestSourceRef>, text: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            text: text.into(),
            cache_breakpoint: None,
        }
    }
}

/// A tool the model may call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    /// Where the definition came from.
    pub source: RequestSourceRef,
    /// What the tool is.
    pub spec: ToolSpec,
    /// A cache breakpoint after this definition, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_breakpoint: Option<CacheBreakpoint>,
}

impl ToolDefinition {
    /// A tool the harness runs, described by a JSON Schema for its input.
    #[must_use]
    pub fn function(
        source: impl Into<RequestSourceRef>,
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> Self {
        Self {
            source: source.into(),
            spec: ToolSpec::Function {
                name: name.into(),
                description: description.into(),
                input_schema,
            },
            cache_breakpoint: None,
        }
    }
}

/// What a tool is and how to declare it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolSpec {
    /// A tool the harness runs.
    Function {
        /// The name the model calls it by.
        name: String,
        /// What it does, for the model.
        description: String,
        /// A JSON Schema for its input.
        input_schema: Value,
    },
    /// A tool declared in a provider's own format, such as a server tool the
    /// provider runs. Only that provider's adapter sends it.
    Native {
        /// The provider whose format `definition` is in.
        provider: BindingNamespace,
        /// The name the model calls it by.
        name: String,
        /// The provider's tool definition, sent verbatim.
        definition: Value,
    },
}

impl ToolSpec {
    /// The name the model calls the tool by.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Function { name, .. } | Self::Native { name, .. } => name,
        }
    }
}

/// One function loaded by a host search in the sequence (spec 11.1, #256).
/// An adapter may substitute its native representation for the item's manual.
/// Ordinary text and tool outputs never carry this authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolLoad {
    /// The client search that selected this definition.
    pub call_id: ToolCallId,
    /// Qualified registry name.
    pub name: String,
    /// Model-facing description.
    pub description: String,
    /// Schema for the inner arguments to the loaded tool.
    pub input_schema: Value,
}

impl ToolLoad {
    /// Stable source for the host's search declaration,
    /// `preamble:verona:tool_search`. Private tools with the same name keep
    /// their ordinary function semantics.
    pub const SEARCH_SOURCE: PreambleSource<'static> = PreambleSource::Builtin("tool_search");
    /// Model-facing name of the built-in search function.
    pub const SEARCH: &str = "tool_search";

    /// Render the same definition as a manual for adapters without native loads.
    #[must_use]
    pub fn manual(&self) -> Item {
        let definition = serde_json::json!({
            "name": self.name, "description": self.description, "input_schema": self.input_schema
        });
        Item::text(
            Role::User,
            format!(
                "Loaded tool. Use call_tool with this name and an arguments object matching input_schema.\n{definition}"
            ),
        )
    }
}

/// One item of the sequence, with what the adapter needs to know about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestItem {
    /// Where the item came from.
    pub source: RequestSourceRef,
    /// Whether provider-bound blocks in this item may be replayed.
    pub provenance: Provenance,
    /// The role and blocks.
    pub item: Item,
    /// Present only for host-created tool capability loads. The ordinary item
    /// remains the fallback for unsupported providers and models.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_load: Option<ToolLoad>,
    /// A cache breakpoint after this item, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_breakpoint: Option<CacheBreakpoint>,
}

impl RequestItem {
    /// An item in its original entry and epoch, with no cache breakpoint.
    #[must_use]
    pub fn new(source: impl Into<RequestSourceRef>, item: Item) -> Self {
        Self {
            source: source.into(),
            provenance: Provenance::Original,
            item,
            tool_load: None,
            cache_breakpoint: None,
        }
    }

    /// An item that is a copy, or comes from an earlier epoch.
    #[must_use]
    pub fn copy(source: impl Into<RequestSourceRef>, item: Item) -> Self {
        Self {
            provenance: Provenance::Copy,
            ..Self::new(source, item)
        }
    }

    /// This item with a cache breakpoint after it.
    #[must_use]
    pub fn with_cache_breakpoint(mut self, breakpoint: CacheBreakpoint) -> Self {
        self.cache_breakpoint = Some(breakpoint);
        self
    }
}

/// Whether an item's provider-bound content may be replayed (spec 4.5).
///
/// The engine decides this from the entry's `derived_from` and epoch. The
/// adapter then also checks that the target model can read each bound block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provenance {
    /// The item is in its original entry, in the current epoch. Its bound
    /// blocks are replayed to a model that can read them.
    Original,
    /// The item is a copy, or comes from another epoch. Its bound blocks are
    /// omitted and the omission recorded; its text and tool calls remain.
    Copy,
}

/// A prompt-cache breakpoint: cache everything up to and including the
/// element that carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct CacheBreakpoint {
    /// How long the cached prefix should live.
    #[serde(default)]
    pub ttl: CacheTtl,
}

/// How long a cached prefix should live. Adapters map these to the nearest
/// lifetime the provider offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheTtl {
    /// The provider's default lifetime, typically a few minutes.
    #[default]
    Default,
    /// The provider's longer lifetime, typically about an hour, where offered.
    Extended,
}

/// How much and how visibly the model reasons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ReasoningControls {
    /// How much effort to spend. `None` leaves the provider's default.
    /// Adapters map the level to the nearest one the model supports and
    /// record the mapping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<verona_types::ReasoningEffort>,
    /// A token budget for reasoning, for models that take one instead of an
    /// effort level, in the provider's billed tokens. An adapter whose API
    /// takes a narrower number rejects a budget that does not fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<BilledTokens>,
    /// How much of the reasoning to return.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<ReasoningSummary>,
}

/// How much of the model's reasoning to return.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningSummary {
    /// The most detailed form the model offers.
    Auto,
    /// A short summary.
    Concise,
    /// A detailed summary.
    Detailed,
    /// No reasoning text. Opaque reasoning state is still returned.
    Omitted,
}

/// Limits on the response.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct OutputLimits {
    /// The most tokens the model may generate, reasoning included, in the
    /// provider's billed tokens. `None` leaves the adapter's default. An
    /// adapter whose API takes a narrower number rejects a cap that does not
    /// fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<BilledTokens>,
    /// Strings that end the response when generated.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop_sequences: Vec<String>,
}

/// Whether and which tool the model must call.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ToolChoice {
    /// The model decides.
    #[default]
    Auto,
    /// The model must not call a tool.
    None,
    /// The model must call some tool.
    Required,
    /// The model must call the named tool.
    Tool {
        /// The tool's name.
        name: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use verona_content::block::{ReasoningBlock, ToolCallBlock, ToolResultBlock};
    use verona_types::ReasoningEffort;

    fn call(id: &str) -> ContentBlock {
        ToolCallBlock::new(id, "read", json!({})).into()
    }

    fn result(id: &str) -> ContentBlock {
        ToolResultBlock::new(id, vec![ContentBlock::text("ok")]).into()
    }

    fn request(items: Vec<RequestItem>) -> CanonicalRequest {
        let mut request = CanonicalRequest::new("m");
        request.preamble.tools.push(ToolDefinition::function(
            "tool-read",
            "read",
            "Read a file.",
            json!({"type": "object"}),
        ));
        request.items = items;
        request
    }

    fn errors(request: &CanonicalRequest) -> Vec<ProtocolError> {
        request.validate().expect_err("expected protocol errors")
    }

    #[test]
    fn a_complete_tool_round_is_valid() {
        let request = request(vec![
            RequestItem::new("e1", Item::text(Role::User, "read a.rs")),
            RequestItem::new("e2", Item::assistant(vec![call("c1"), call("c2")])),
            RequestItem::new("e3", Item::user(vec![result("c1")])),
            RequestItem::new("e4", Item::user(vec![result("c2")])),
        ]);
        assert_eq!(request.validate(), Ok(()));
    }

    #[test]
    fn a_tool_call_without_a_result_is_rejected() {
        let request = request(vec![
            RequestItem::new("e1", Item::text(Role::User, "read a.rs")),
            RequestItem::new("e2", Item::assistant(vec![call("c1"), call("c2")])),
            RequestItem::new("e3", Item::user(vec![result("c2")])),
        ]);
        assert_eq!(
            errors(&request),
            [ProtocolError::ToolCallWithoutResult {
                call_id: "c1".into(),
                at: "e2".into(),
            }]
        );
    }

    #[test]
    fn an_orphan_result_is_rejected() {
        let request = request(vec![
            RequestItem::new("e1", Item::user(vec![result("c9")])),
            RequestItem::new("e2", Item::assistant(vec![call("c9")])),
        ]);
        assert_eq!(
            errors(&request),
            [
                ProtocolError::OrphanToolResult {
                    call_id: "c9".into(),
                    at: "e1".into(),
                },
                ProtocolError::ToolCallWithoutResult {
                    call_id: "c9".into(),
                    at: "e2".into(),
                },
            ]
        );
    }

    #[test]
    fn duplicates_are_rejected() {
        let mut request = request(vec![
            RequestItem::new("e1", Item::assistant(vec![call("c1")])),
            RequestItem::new("e2", Item::assistant(vec![call("c1")])),
            RequestItem::new("e3", Item::user(vec![result("c1")])),
            RequestItem::new("e3", Item::user(vec![result("c1")])),
        ]);
        request.preamble.tools.push(ToolDefinition::function(
            "tool-read-2",
            "read",
            "Again.",
            json!({}),
        ));
        assert_eq!(
            errors(&request),
            [
                ProtocolError::DuplicateSource { at: "e3".into() },
                ProtocolError::DuplicateToolName {
                    name: "read".into(),
                    at: "tool-read-2".into(),
                },
                ProtocolError::DuplicateToolCall {
                    call_id: "c1".into(),
                    at: "e2".into(),
                },
                ProtocolError::DuplicateToolResult {
                    call_id: "c1".into(),
                    at: "e3".into(),
                },
            ]
        );
    }

    #[test]
    fn blocks_must_suit_their_role() {
        let request = request(vec![
            RequestItem::new("e1", Item::user(vec![call("c1")])),
            RequestItem::new(
                "e2",
                Item::system(vec![ReasoningBlock::default().into(), result("c1")]),
            ),
        ]);
        let errors = errors(&request);
        assert!(errors.contains(&ProtocolError::MisplacedBlock {
            at: "e1".into(),
            block: 0,
            kind: "tool_call",
            role: Role::User,
        }));
        assert!(errors.contains(&ProtocolError::MisplacedBlock {
            at: "e2".into(),
            block: 0,
            kind: "reasoning",
            role: Role::System,
        }));
        assert!(errors.contains(&ProtocolError::MisplacedBlock {
            at: "e2".into(),
            block: 1,
            kind: "tool_result",
            role: Role::System,
        }));
    }

    #[test]
    fn a_result_in_the_same_item_as_its_call_is_an_orphan() {
        let request = request(vec![RequestItem::new(
            "e1",
            Item::assistant(vec![call("c1"), result("c1")]),
        )]);
        let errors = errors(&request);
        assert!(errors.contains(&ProtocolError::OrphanToolResult {
            call_id: "c1".into(),
            at: "e1".into(),
        }));
        assert!(errors.contains(&ProtocolError::ToolCallWithoutResult {
            call_id: "c1".into(),
            at: "e1".into(),
        }));
    }

    #[test]
    fn empty_items_and_unknown_forced_tools_are_rejected() {
        let mut request = request(vec![RequestItem::new("e1", Item::user(vec![]))]);
        request.tool_choice = ToolChoice::Tool {
            name: "write".into(),
        };
        assert_eq!(
            errors(&request),
            [
                ProtocolError::UnknownToolChoice {
                    name: "write".into()
                },
                ProtocolError::EmptyItem { at: "e1".into() },
            ]
        );
    }

    #[test]
    fn recorded_native_tool_and_extras_keep_their_bytes() {
        let old = concat!(
            r#"{"model":"m","preamble":{"tools":[{"source":"search","spec":{"kind":"native","#,
            r#""provider":"anthropic","name":"search","definition":{"type":"web_search"}}}]},"#,
            r#""items":[],"output":{},"tool_choice":{"mode":"auto"},"#,
            r#""extras":{"anthropic":{"temperature":0.25},"azure.r.d":{"other":true}}}"#,
        );
        let request: CanonicalRequest = serde_json::from_str(old).unwrap();
        assert_eq!(serde_json::to_string(&request).unwrap(), old);
    }

    #[test]
    fn requests_round_trip() {
        let mut request = request(vec![
            RequestItem::new("e1", Item::text(Role::User, "hi"))
                .with_cache_breakpoint(CacheBreakpoint::default()),
            RequestItem::copy("e2", Item::text(Role::Assistant, "hello")),
        ]);
        request.preamble.system.push(SystemBlock {
            source: "sys".into(),
            text: "Be brief.".into(),
            cache_breakpoint: Some(CacheBreakpoint {
                ttl: CacheTtl::Extended,
            }),
        });
        request.preamble.tools.push(ToolDefinition {
            source: "tool-search".into(),
            spec: ToolSpec::Native {
                provider: "anthropic".into(),
                name: "web_search".into(),
                definition: json!({"type": "web_search_20250305", "name": "web_search"}),
            },
            cache_breakpoint: None,
        });
        request.reasoning = Some(ReasoningControls {
            effort: Some(ReasoningEffort::Xhigh),
            budget_tokens: None,
            summary: Some(ReasoningSummary::Auto),
        });
        request.output = OutputLimits {
            max_output_tokens: Some(BilledTokens::new(64_000)),
            stop_sequences: vec!["END".into()],
        };
        request.tool_choice = ToolChoice::Required;
        request.parallel_tool_calls = Some(false);
        request.extras.insert(
            "anthropic".into(),
            json!({"metadata": {"user_id": "u"}})
                .as_object()
                .cloned()
                .expect("object"),
        );

        let json = serde_json::to_string(&request).expect("serialize");
        let back: CanonicalRequest = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, request);
        let sources: Vec<_> = back.sources().map(RequestSourceRef::as_str).collect();
        assert_eq!(sources, ["sys", "tool-read", "tool-search", "e1", "e2"]);
        assert_eq!(
            back.item(&"e2".into()).map(|item| item.provenance),
            Some(Provenance::Copy)
        );
    }

    #[test]
    fn token_caps_keep_their_json_and_read_values_written_as_u32() {
        // Before #773 both caps were `u32`, so every recorded value fits.
        let recorded = r#"{"max_output_tokens":4294967295,"stop_sequences":["END"]}"#;
        let output: OutputLimits = serde_json::from_str(recorded).expect("recorded limits");
        assert_eq!(
            output.max_output_tokens,
            Some(BilledTokens::new(u32::MAX.into()))
        );
        assert_eq!(serde_json::to_string(&output).expect("encode"), recorded);

        let recorded = r#"{"effort":"low","budget_tokens":2048}"#;
        let reasoning: ReasoningControls = serde_json::from_str(recorded).expect("recorded");
        assert_eq!(reasoning.budget_tokens, Some(BilledTokens::new(2048)));
        assert_eq!(serde_json::to_string(&reasoning).expect("encode"), recorded);

        // The canonical request holds any count; an adapter whose API takes
        // fewer bits refuses one that does not fit when it lowers.
        let wide: OutputLimits =
            serde_json::from_str(r#"{"max_output_tokens":4294967296}"#).expect("wide cap");
        assert_eq!(
            wide.max_output_tokens.map(BilledTokens::get),
            Some(u64::from(u32::MAX) + 1)
        );
        assert_eq!(
            serde_json::to_string(&OutputLimits::default()).expect("encode"),
            "{}"
        );
    }

    #[test]
    fn effort_levels_are_ordered_and_named_like_providers() {
        assert!(ReasoningEffort::Minimal < ReasoningEffort::Xhigh);
        assert_eq!(
            serde_json::to_value(ReasoningEffort::Xhigh).expect("serialize"),
            "xhigh"
        );
    }

    #[test]
    fn preamble_sources_keep_their_recorded_text() {
        let cases = [
            (PreambleSource::System(0), "preamble:system:0"),
            (PreambleSource::System(12), "preamble:system:12"),
            (
                PreambleSource::Block("optional-tools"),
                "preamble:optional-tools",
            ),
            (PreambleSource::Tool("read"), "preamble:tool:read"),
            (PreambleSource::ChildTool("ask"), "preamble:child-tool:ask"),
            (
                PreambleSource::ClientTool("mcp__ide__open"),
                "preamble:client-tool:mcp__ide__open",
            ),
            (ToolLoad::SEARCH_SOURCE, "preamble:verona:tool_search"),
            (
                PreambleSource::Script {
                    tool: "run_script",
                    stubs: "ab12",
                },
                "preamble:verona:scripts:run_script:ab12",
            ),
        ];
        for (source, text) in cases {
            let reference = RequestSourceRef::preamble(source);
            assert_eq!(reference.as_str(), text);
            assert_eq!(reference.as_preamble(), Some(source));
            assert_eq!(RequestSourceRef::from(text).as_preamble(), Some(source));
        }
    }

    #[test]
    fn other_sources_are_not_preamble_sources() {
        for text in [
            "ent_0123456789abcdef0123456789abcdef",
            "ent_0123456789abcdef0123456789abcdef#2",
            "call",
            "preamble:unknown:x",
            "preamble:system:x",
            "preamble:system:+1",
            "preamble:system:01",
            "preamble:verona:scripts:run_script",
        ] {
            assert_eq!(RequestSourceRef::from(text).as_preamble(), None, "{text}");
        }
    }

    proptest::proptest! {
        #[test]
        fn a_preamble_source_reads_back_only_as_the_text_it_came_from(text in "preamble:[a-z:0-9_+-]{0,24}") {
            let reference = RequestSourceRef::from(text.as_str());
            if let Some(source) = reference.as_preamble() {
                let written = RequestSourceRef::preamble(source);
                proptest::prop_assert_eq!(written.as_str(), text.as_str());
            }
        }

        #[test]
        fn a_preamble_source_round_trips(
            kind in 0..7u8,
            index in proptest::prelude::any::<usize>(),
            name in "[a-z_][a-z0-9_-]{0,12}",
            rest in "[a-z0-9_:-]{0,12}",
        ) {
            let source = match kind {
                0 => PreambleSource::System(index),
                1 => PreambleSource::Block(&name),
                2 => PreambleSource::Tool(&rest),
                3 => PreambleSource::ChildTool(&rest),
                4 => PreambleSource::ClientTool(&rest),
                5 => PreambleSource::Builtin(&name),
                _ => PreambleSource::Script { tool: &name, stubs: &rest },
            };
            let reference = RequestSourceRef::preamble(source);
            proptest::prop_assert_eq!(reference.as_preamble(), Some(source));
        }
    }
}
