//! Offline lowering of canonical requests to OpenAI Responses (#155).

use std::sync::{Arc, LazyLock};

use serde_json::{Map, Value, json};
use thiserror::Error;
use verona_catalog::model::Catalog;
use verona_content::block::{
    ContentBlock, DocumentBlock, MediaSource, ReasoningBlock, ServerToolCallBlock,
    ServerToolResultBlock, ToolResultBlock,
};
use verona_content::item::Role;
use verona_provider::adapter::{
    AdapterInfo, Capabilities, Change, LoweredRequest, SourceMap, Transformation,
};
use verona_provider::error::{LowerError, ProtocolError};
use verona_provider::request::{
    CanonicalRequest, Provenance, ReasoningSummary, RequestItem, RequestSourceRef, ToolChoice,
    ToolSpec,
};
use verona_types::{
    BilledTokens, BindingNamespace, MediaType, ModelId, OPENAI_ADAPTER, ProviderId,
    ReasoningEffort, ReasoningItemId,
};

use crate::wire::{Body, message_phase, sdk};
use verona_types::error::ErrorChain;

mod search;

/// Stable identity recorded with frozen Responses bodies.
#[must_use]
pub fn adapter_info() -> AdapterInfo {
    AdapterInfo::new(OPENAI_ADAPTER.clone(), "3")
}

/// A canonical request could not be represented faithfully on the wire.
#[derive(Debug, Error)]
pub enum Rejection {
    /// Violations reported by the canonical protocol validator.
    #[error("invalid canonical request: {0:?}")]
    Protocol(Vec<ProtocolError>),
    /// A block or tool definition could not be represented.
    #[error("invalid {at} (block {block:?}): {reason}")]
    Element {
        /// Canonical source reference.
        at: RequestSourceRef,
        /// Block position, when the source is an item.
        block: Option<usize>,
        /// The unsupported or invalid field.
        reason: &'static str,
    },
    /// A top-level parameter was invalid or conflicted with the frozen request.
    #[error("unsupported Responses setting: {0}")]
    Setting(String),
    /// A token count the request sets does not fit the API's 32-bit field.
    /// The adapter reports it rather than truncate it.
    #[error("{field} is {tokens} tokens, above the API's limit of {}", u32::MAX)]
    TokensOutOfRange {
        /// The field, such as `max_output_tokens`.
        field: &'static str,
        /// The count the request set.
        tokens: BilledTokens,
    },
    /// JSON could not be encoded.
    #[error(transparent)]
    Encode(#[from] serde_json::Error),
}

impl From<Rejection> for LowerError {
    fn from(value: Rejection) -> Self {
        match value {
            Rejection::Protocol(errors) => Self::Protocol(errors),
            Rejection::Encode(error) => Self::Encode {
                message: error.to_string(),
            },
            other => Self::Unsupported {
                what: other.to_string(),
            },
        }
    }
}

struct Sources {
    provider: BindingNamespace,
    capabilities: Capabilities,
    map: SourceMap,
    changes: Vec<Transformation>,
}

impl Sources {
    fn check_image(&self, at: &RequestSourceRef, n: usize) -> Result<(), Rejection> {
        if self.capabilities.images {
            return Ok(());
        }
        Err(invalid(
            at,
            Some(n),
            "target model does not support image input",
        ))
    }

    fn changed(&mut self, source: &RequestSourceRef, block: Option<usize>, change: Change) {
        self.changes.push(Transformation {
            source: source.clone(),
            block,
            change,
        });
    }
    fn omitted(&mut self, source: &RequestSourceRef, block: usize, why: &str) {
        self.changed(source, Some(block), Change::Omitted { reason: why.into() });
    }
    fn cache(&mut self, source: &RequestSourceRef, marked: bool) {
        if marked {
            self.changed(
                source,
                None,
                Change::CacheBreakpointDropped {
                    reason: "Explicit cache placement is not mapped by this adapter".into(),
                },
            );
        }
    }
}

fn invalid(source: &RequestSourceRef, block: Option<usize>, reason: &'static str) -> Rejection {
    Rejection::Element {
        at: source.clone(),
        block,
        reason,
    }
}

/// Freeze a complete, stateless streaming request, with JSON pointers back to
/// each canonical source and a record of each omission or conversion.
///
/// # Errors
///
/// Rejects invalid call/result pairings, incompatible content, unsupported
/// control settings and extras that could replace the canonical history.
pub fn lower(request: &CanonicalRequest) -> Result<LoweredRequest, Rejection> {
    let catalog = bundled_catalog().map_err(Rejection::Setting)?;
    lower_with_catalog(request, &catalog)
}

pub(crate) fn bundled_catalog() -> Result<Arc<Catalog>, String> {
    static BUNDLED: LazyLock<Result<Arc<Catalog>, String>> = LazyLock::new(|| {
        verona_catalog::snapshot::bundled()
            .map(Arc::new)
            .map_err(|error| ErrorChain::new(&error).to_string())
    });
    BUNDLED.clone()
}

// The original Responses wire profile. Deployments using lower_for check
// their own media settings before passing content to the shared lowerer.
fn responses_profile(reasoning: bool) -> Capabilities {
    Capabilities {
        reasoning,
        images: true,
        documents: true,
        parallel_tool_calls: true,
        ..Capabilities::default()
    }
}

pub(crate) fn model_capabilities(catalog: &Catalog, model: &ModelId) -> Capabilities {
    let Some(entry) = catalog.get(ProviderId::OPENAI, model) else {
        return responses_profile(true);
    };
    let inputs = entry.media_inputs();
    Capabilities {
        images: inputs.images,
        documents: inputs.pdfs,
        ..responses_profile(entry.features.reasoning)
    }
}

/// Lower using the supplied per-model capability catalog. Unknown model IDs
/// retain the endpoint's existing Responses behavior for custom deployments.
///
/// # Errors
///
/// Rejects invalid requests and attempts to use active reasoning controls,
/// images or inline PDFs that a known model's catalog entry excludes.
pub fn lower_with_catalog(
    request: &CanonicalRequest,
    catalog: &Catalog,
) -> Result<LoweredRequest, Rejection> {
    lower_request(
        request,
        adapter_info(),
        model_capabilities(catalog, &request.model),
    )
}

/// Lower a stateless, streaming Responses request for a named provider (#221).
/// The adapter ID is the namespace for native data, model options and files.
/// Only the built-in OpenAI adapter can negotiate its native search protocol.
///
/// # Errors
/// Rejects incompatible history, unsupported settings and invalid wire data.
pub fn lower_for(
    request: &CanonicalRequest,
    adapter: AdapterInfo,
    supports_reasoning: bool,
) -> Result<LoweredRequest, Rejection> {
    lower_request(request, adapter, responses_profile(supports_reasoning))
}

fn lower_request(
    request: &CanonicalRequest,
    adapter: AdapterInfo,
    capabilities: Capabilities,
) -> Result<LoweredRequest, Rejection> {
    let native = adapter.id == *OPENAI_ADAPTER;
    request.validate().map_err(Rejection::Protocol)?;
    if request.model.as_str().is_empty() {
        return Err(Rejection::Setting("empty model".into()));
    }
    if !request.output.stop_sequences.is_empty() {
        return Err(Rejection::Setting("stop_sequences".into()));
    }
    let mut sources = Sources {
        provider: BindingNamespace::for_adapter(&adapter.id),
        capabilities,
        map: SourceMap::default(),
        changes: Vec::new(),
    };
    let mut body = Body {
        model: request.model.as_str(),
        stream: true,
        store: false,
        include: if capabilities.reasoning {
            &["reasoning.encrypted_content"]
        } else {
            &[]
        },
        instructions: None,
        input: Vec::new(),
        tools: Vec::new(),
        parallel_tool_calls: request.parallel_tool_calls,
        max_output_tokens: max_output_tokens(request)?,
        reasoning: reasoning_controls(request, capabilities.reasoning)?,
        extras: extras(request, &sources.provider)?,
        tool_choice: tool_choice(request)?,
    };
    if let Some(schema) = request.output_schema.as_ref().and_then(|schema| {
        verona_provider::output_schema::grammar(
            schema,
            verona_provider::output_schema::Dialect::Responses,
        )
    }) {
        let text = body
            .extras
            .entry("text")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| Rejection::Setting("text must be an object".into()))?;
        if text.contains_key("format") {
            return Err(Rejection::Setting(
                "text.format conflicts with the output schema".into(),
            ));
        }
        text.insert(
            "format".into(),
            json!({"type":"json_schema","name":"verona_result","strict":true,"schema":schema}),
        );
    }
    for (n, system) in request.preamble.system.iter().enumerate() {
        // The top-level field is a single string. Keep subsequent blocks as
        // separate instruction messages so each source has a distinct pointer.
        let pointer = if n == 0 {
            body.instructions = Some(&system.text);
            "/instructions".into()
        } else {
            let index = body.input.len();
            body.input
                .push(json!({"type":"message","role":"system","content":system.text}));
            format!("/input/{index}")
        };
        sources.map.push(pointer, system.source.clone(), None);
        sources.cache(&system.source, system.cache_breakpoint.is_some());
    }
    let search = if native {
        search::ClientSearch::plan(request)
    } else {
        search::ClientSearch::default()
    };
    lower_tools(
        &request.preamble.tools,
        &mut body.tools,
        &mut sources,
        search.enabled,
    )?;
    for item in &request.items {
        if !search.includes(item) {
            lower_item(item, &request.model, &mut body.input, &mut sources, &search)?;
        }
        sources.cache(&item.source, item.cache_breakpoint.is_some());
    }
    let mut lowered = LoweredRequest::new(
        adapter,
        request.model.clone(),
        serde_json::to_vec(&body)?,
        sources.map,
    );
    lowered.transformations = sources.changes;
    Ok(lowered)
}

/// The request's output cap for the body, narrowed once to the API's 32-bit
/// field. Zero is refused, and a count that does not fit is a
/// [`Rejection::TokensOutOfRange`], never truncated.
fn max_output_tokens(request: &CanonicalRequest) -> Result<Option<u32>, Rejection> {
    let Some(tokens) = request.output.max_output_tokens else {
        return Ok(None);
    };
    if tokens == BilledTokens::ZERO {
        return Err(Rejection::Setting("zero max_output_tokens".into()));
    }
    #[expect(
        clippy::map_err_ignore,
        reason = "the conversion error says only that the count does not fit, which the rejection says with the count and the field"
    )]
    u32::try_from(tokens.get())
        .map(Some)
        .map_err(|_| Rejection::TokensOutOfRange {
            field: "max_output_tokens",
            tokens,
        })
}

fn reasoning_controls(
    request: &CanonicalRequest,
    supports_reasoning: bool,
) -> Result<Option<Value>, Rejection> {
    if let Some(controls) = &request.reasoning {
        if controls.budget_tokens.is_some() {
            return Err(Rejection::Setting("reasoning.budget_tokens".into()));
        }
        let active = controls
            .effort
            .is_some_and(|effort| effort != ReasoningEffort::None)
            || controls
                .summary
                .is_some_and(|summary| summary != ReasoningSummary::Omitted);
        if active && !supports_reasoning {
            return Err(Rejection::Setting(format!(
                "model {} does not support reasoning",
                request.model.as_str()
            )));
        }
        let mut reasoning = Map::new();
        if let Some(effort) = controls.effort {
            reasoning.insert("effort".into(), json!(effort));
        }
        if let Some(summary) = controls.summary
            && summary != ReasoningSummary::Omitted
        {
            reasoning.insert("summary".into(), json!(summary));
        }
        if supports_reasoning && !reasoning.is_empty() {
            return Ok(Some(Value::Object(reasoning)));
        }
    }
    Ok(None)
}

fn tool_choice(request: &CanonicalRequest) -> Result<Option<Value>, Rejection> {
    let choice = match &request.tool_choice {
        ToolChoice::Auto => return Ok(None),
        ToolChoice::None => json!("none"),
        ToolChoice::Required if request.preamble.tools.is_empty() => {
            return Err(Rejection::Setting(
                "required tool choice without tools".into(),
            ));
        }
        ToolChoice::Required => json!("required"),
        ToolChoice::Tool { name } => {
            let tool = request
                .preamble
                .tools
                .iter()
                .find(|t| t.spec.name() == name)
                .ok_or_else(|| Rejection::Setting(format!("unknown tool {name}")))?;
            match &tool.spec {
                ToolSpec::Function { .. } => json!({"type":"function","name":name}),
                ToolSpec::Native { definition, .. } => {
                    let selector = json!({"type":definition["type"]});
                    #[expect(
                        clippy::map_err_ignore,
                        reason = "serde's error lists the SDK's names for the types, and the rejection says what is wrong"
                    )]
                    serde_json::from_value::<sdk::ToolChoiceTypes>(selector.clone()).map_err(
                        |_| {
                            invalid(
                                &tool.source,
                                None,
                                "this native tool cannot be forced by type alone",
                            )
                        },
                    )?;
                    selector
                }
            }
        }
    };
    Ok(Some(choice))
}

fn lower_tools(
    tools: &[verona_provider::request::ToolDefinition],
    out: &mut Vec<Value>,
    sources: &mut Sources,
    client_search: bool,
) -> Result<(), Rejection> {
    for tool in tools {
        let wire = match &tool.spec {
            ToolSpec::Function {
                name,
                description,
                input_schema,
            } => {
                if name.is_empty() || !input_schema.is_object() {
                    return Err(invalid(
                        &tool.source,
                        None,
                        "function needs a name and an object schema",
                    ));
                }
                if client_search
                    && tool.source.as_preamble()
                        == Some(verona_provider::request::ToolLoad::SEARCH_SOURCE)
                {
                    json!({"type":"tool_search","execution":"client","description":description,"parameters":input_schema})
                } else {
                    serde_json::to_value(sdk::Tool::Function(sdk::FunctionTool {
                        name: name.clone(),
                        description: Some(description.clone()),
                        parameters: Some(input_schema.clone()),
                        strict: Some(false),
                        ..Default::default()
                    }))?
                }
            }
            ToolSpec::Native {
                provider,
                definition,
                ..
            } if provider == &sources.provider && definition["type"].is_string() => {
                definition.clone()
            }
            ToolSpec::Native { .. } => {
                return Err(invalid(
                    &tool.source,
                    None,
                    "not a native tool definition for this provider",
                ));
            }
        };
        sources
            .map
            .push(format!("/tools/{}", out.len()), tool.source.clone(), None);
        out.push(wire);
        sources.cache(&tool.source, tool.cache_breakpoint.is_some());
    }
    Ok(())
}

fn extras(
    request: &CanonicalRequest,
    provider: &BindingNamespace,
) -> Result<Map<String, Value>, Rejection> {
    let Some(fields) = request.extras.get(provider) else {
        return Ok(Map::new());
    };
    for key in fields.keys() {
        if !matches!(
            key.as_str(),
            "temperature"
                | "top_p"
                | "top_logprobs"
                | "text"
                | "metadata"
                | "service_tier"
                | "prompt_cache_key"
                | "prompt_cache_retention"
                | "safety_identifier"
        ) {
            return Err(Rejection::Setting(key.clone()));
        }
    }
    // Validate the pinned SDK's field types independently of opaque native
    // input items, whose unknown fields must survive a request round trip.
    for (key, value) in fields {
        let sample = json!({"input": "", (key.as_str()): value});
        #[expect(
            clippy::map_err_ignore,
            reason = "the SDK's error quotes the value, and a client of the engine reads this text (#1440)"
        )]
        serde_json::from_value::<sdk::CreateResponse>(sample)
            .map_err(|_| Rejection::Setting(format!("the value of {key} is not valid")))?;
    }
    Ok(fields.clone())
}

/// Neighboring content parts of one item, which go out as one message.
#[derive(Default)]
struct Message<'a> {
    /// The `phase` that all of the parts share.
    phase: Option<&'a str>,
    /// Each part with its block position.
    parts: Vec<(usize, Value)>,
}

fn flush_message(
    input: &mut Vec<Value>,
    sources: &mut Sources,
    item: &RequestItem,
    message: &mut Message<'_>,
) {
    let Message { phase, parts } = std::mem::take(message);
    if parts.is_empty() {
        return;
    }
    let index = input.len();
    let mut content = Vec::with_capacity(parts.len());
    for (position, part) in parts {
        sources.map.push(
            format!("/input/{index}/content/{}", content.len()),
            item.source.clone(),
            Some(position),
        );
        content.push(part);
    }
    sources
        .map
        .push(format!("/input/{index}"), item.source.clone(), None);
    let mut wire = json!({"type":"message","role":item.item.role.as_str(),"content":content});
    if let Some(phase) = phase {
        wire["phase"] = json!(phase);
    }
    input.push(wire);
}

fn lower_item(
    item: &RequestItem,
    model: &ModelId,
    input: &mut Vec<Value>,
    sources: &mut Sources,
    search: &search::ClientSearch<'_>,
) -> Result<(), Rejection> {
    let mut message = Message::default();
    for (n, block) in item.item.content.iter().enumerate() {
        let at = &item.source;
        let original = item.provenance == Provenance::Original;
        if block
            .binding()
            .is_some_and(|b| !original || !b.readable_by(&sources.provider, model))
        {
            sources.changed(at, Some(n), Change::OmittedBound);
            continue;
        }
        let wire = match block {
            ContentBlock::Text(_) | ContentBlock::Image(_) | ContentBlock::Document(_) => {
                let part = message_part(block, item, n, sources)?;
                // The API labels a whole message, so text with another phase,
                // or with none, starts a new one (#1268).
                let phase = message_phase(item.item.role, block, &sources.provider);
                if phase != message.phase {
                    flush_message(input, sources, item, &mut message);
                    message.phase = phase;
                }
                message.parts.push((n, part));
                continue;
            }
            ContentBlock::ToolCall(call) if search.searched(&call.id) => {
                json!({"type":"tool_search_call","execution":"client","call_id":call.id,"status":"completed","arguments":call.arguments})
            }
            ContentBlock::ToolCall(call) => {
                if call.caller.is_some() {
                    return Err(invalid(
                        at,
                        Some(n),
                        "unsupported server caller on function call",
                    ));
                }
                let arguments = call
                    .arguments
                    .as_str()
                    .map_or_else(|| call.arguments.to_string(), str::to_owned);
                serde_json::to_value(sdk::Item::FunctionCall(sdk::FunctionToolCall {
                    arguments,
                    call_id: call.id.to_string(),
                    name: call.name.to_string(),
                    namespace: call.toolset.clone(),
                    ..Default::default()
                }))?
            }
            ContentBlock::ToolResult(result) if search.searched(&result.call_id) => {
                flush_message(input, sources, item, &mut message);
                search.output(&result.call_id, input.len(), sources)
            }
            ContentBlock::ToolResult(result) => function_output(result, item, n, sources)?,
            ContentBlock::Reasoning(reasoning) => {
                if !sources.capabilities.reasoning {
                    sources.omitted(at, n, "target model does not support reasoning");
                    continue;
                }
                if !original || reasoning.binding.is_none() || reasoning.encrypted.is_none() {
                    sources.omitted(
                        at,
                        n,
                        "stateless replay requires original, provider-bound encrypted reasoning",
                    );
                    continue;
                }
                reasoning_item(reasoning, at, n, &sources.provider)?
            }
            ContentBlock::Opaque(opaque) => {
                if opaque.provider != sources.provider {
                    sources.omitted(at, n, "native item belongs to a different provider");
                    continue;
                }
                if !opaque.raw["type"].is_string() {
                    return Err(invalid(at, Some(n), "native item needs a type"));
                }
                opaque.raw.clone()
            }
            ContentBlock::ServerToolCall(ServerToolCallBlock { provider, .. })
            | ContentBlock::ServerToolResult(ServerToolResultBlock { provider, .. }) => {
                if *provider != sources.provider {
                    let omission = Change::other_provider(provider, block.kind());
                    sources.changed(at, Some(n), omission);
                    continue;
                }
                // The decoder keeps this provider's own tools as opaque items.
                return Err(invalid(
                    at,
                    Some(n),
                    "native server tool needs its original Responses item",
                ));
            }
        };
        flush_message(input, sources, item, &mut message);
        sources
            .map
            .push(format!("/input/{}", input.len()), at.clone(), Some(n));
        input.push(wire);
    }
    flush_message(input, sources, item, &mut message);
    Ok(())
}

fn reasoning_item(
    reasoning: &ReasoningBlock,
    at: &RequestSourceRef,
    block: usize,
    provider: &BindingNamespace,
) -> Result<Value, Rejection> {
    if let Some(payload) = &reasoning.native {
        let value = &payload.value;
        if &payload.provider != provider
            || value["type"] != "reasoning"
            || value["encrypted_content"].as_str() != reasoning.encrypted.as_deref()
            || value["id"].as_str() != reasoning.item_id.as_ref().map(ReasoningItemId::as_str)
        {
            return Err(invalid(
                at,
                Some(block),
                "native reasoning item does not match its canonical identity",
            ));
        }
        Ok(value.clone())
    } else {
        let summary = reasoning
            .summary
            .iter()
            .map(|s| json!({"type":"summary_text","text":s}))
            .collect::<Vec<_>>();
        let mut wire =
            json!({"type":"reasoning","summary":summary,"encrypted_content":reasoning.encrypted});
        if let Some(id) = &reasoning.item_id {
            wire["id"] = json!(id);
        }
        if !reasoning.text.is_empty() {
            wire["content"] = json!([{"type":"reasoning_text","text":reasoning.text}]);
        }
        Ok(wire)
    }
}

fn function_output(
    result: &ToolResultBlock,
    item: &RequestItem,
    n: usize,
    sources: &mut Sources,
) -> Result<Value, Rejection> {
    let mut output = Vec::new();
    if result.is_error {
        output.push(json!({"type":"input_text","text":"Tool execution failed."}));
        sources.changed(
            &item.source,
            Some(n),
            Change::Converted {
                reason: "represented the tool error flag in output text".into(),
            },
        );
    }
    for block in &result.content {
        output.push(content_part(block, item, n, sources)?);
    }
    // Empty results remain explicit and can still answer the originating call.
    let output = if output.is_empty() {
        json!("")
    } else {
        Value::Array(output)
    };
    Ok(json!({"type":"function_call_output","call_id":result.call_id,"output":output}))
}

/// A content part of a message. An assistant message holds earlier output,
/// and the API refuses `input_text`, images and files in it (#1260).
fn message_part(
    block: &ContentBlock,
    item: &RequestItem,
    n: usize,
    sources: &mut Sources,
) -> Result<Value, Rejection> {
    let mut part = content_part(block, item, n, sources)?;
    if item.item.role == Role::Assistant {
        if part["type"] != "input_text" {
            return Err(invalid(
                &item.source,
                Some(n),
                "assistant history must be text",
            ));
        }
        part["type"] = json!("output_text");
    }
    Ok(part)
}

fn content_part(
    block: &ContentBlock,
    item: &RequestItem,
    n: usize,
    sources: &mut Sources,
) -> Result<Value, Rejection> {
    let at = &item.source;
    match block {
        ContentBlock::Text(text) => {
            if !text.citations.is_empty() {
                sources.omitted(at, n, "citations; the text was sent without them");
            }
            Ok(json!({"type":"input_text","text":text.text}))
        }
        ContentBlock::Image(image) => {
            sources.check_image(at, n)?;
            let mut part = json!({"type":"input_image","detail":"auto"});
            match &image.source {
                MediaSource::Url { url } => part["image_url"] = json!(url),
                MediaSource::File { provider, file_id } if provider == &sources.provider => {
                    part["file_id"] = json!(file_id);
                }
                MediaSource::Base64 { media_type, data } if media_type.is_image() => {
                    part["image_url"] = json!(format!("data:{media_type};base64,{data}"));
                }
                _ => return Err(invalid(at, Some(n), "unsupported image source")),
            }
            Ok(part)
        }
        ContentBlock::Document(doc) => document(doc, item, n, sources),
        _ => Err(invalid(
            at,
            Some(n),
            "tool outputs can contain only text, images and documents",
        )),
    }
}

/// The file name an untitled inline document gets, from its media type
/// ignoring case and parameters. The API needs a name for inline file data.
fn default_file_name(media_type: &MediaType) -> Option<&'static str> {
    if media_type.is(&MediaType::APPLICATION_PDF) {
        Some("document.pdf")
    } else if media_type.is(&MediaType::TEXT_PLAIN) {
        Some("document.txt")
    } else {
        None
    }
}

fn document(
    doc: &DocumentBlock,
    item: &RequestItem,
    n: usize,
    sources: &mut Sources,
) -> Result<Value, Rejection> {
    if doc.context.is_some() || doc.enable_citations {
        return Err(invalid(
            &item.source,
            Some(n),
            "document context or citation controls unavailable",
        ));
    }
    let mut part = json!({"type":"input_file"});
    match &doc.source {
        MediaSource::Url { url } => part["file_url"] = json!(url),
        MediaSource::File { provider, file_id } if provider == &sources.provider => {
            part["file_id"] = json!(file_id);
        }
        MediaSource::Base64 { media_type, data } => {
            if media_type.is_image() {
                sources.check_image(&item.source, n)?;
            } else if !sources.capabilities.documents && media_type.is(&MediaType::APPLICATION_PDF)
            {
                return Err(invalid(
                    &item.source,
                    Some(n),
                    "target model does not support PDF input",
                ));
            }
            part["file_data"] = json!(format!("data:{media_type};base64,{data}"));
            let name = doc
                .title
                .as_deref()
                .or_else(|| default_file_name(media_type))
                .ok_or_else(|| invalid(&item.source, Some(n), "inline file needs a filename"))?;
            part["filename"] = json!(name);
        }
        MediaSource::Text { text, .. } => {
            sources.changed(
                &item.source,
                Some(n),
                Change::Converted {
                    reason: "lowered an inline text document to text".into(),
                },
            );
            let text = doc
                .title
                .as_ref()
                .map_or_else(|| text.clone(), |title| format!("{title}\n{text}"));
            return Ok(json!({"type":"input_text","text":text}));
        }
        MediaSource::File { .. } => {
            return Err(invalid(
                &item.source,
                Some(n),
                "file is bound to a different provider",
            ));
        }
    }
    Ok(part)
}

#[cfg(test)]
mod tests;
