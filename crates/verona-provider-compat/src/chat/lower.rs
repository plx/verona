//! Lower the canonical request and account for every selected source (#157).

use serde_json::{Value, json};
use std::collections::BTreeSet;
use verona_content::block::{
    ContentBlock, ServerToolCallBlock, ServerToolResultBlock, ToolResultBlock,
};
use verona_provider::{
    adapter::{AdapterInfo, Change, LoweredRequest, SourceMap, Transformation, WireDialect},
    error::LowerError,
    request::{CanonicalRequest, RequestItem, RequestSourceRef, ToolChoice, ToolSpec},
};
use verona_types::{BilledTokens, BindingNamespace, ToolCallId};

fn unsupported(what: impl Into<String>) -> LowerError {
    LowerError::Unsupported { what: what.into() }
}

/// Why `block` is not sent, if this format has no place for it. `own` is the
/// target provider. A server tool block of its own stays an error, because no
/// Chat Completions response decodes to one.
fn omission(block: &ContentBlock, own: &BindingNamespace) -> Option<Change> {
    match block {
        b if b.is_provider_bound() => Some(Change::OmittedBound),
        ContentBlock::Reasoning(_) => Some(Change::Omitted {
            reason: "no portable Chat Completions reasoning history".into(),
        }),
        ContentBlock::ServerToolCall(ServerToolCallBlock { provider, .. })
        | ContentBlock::ServerToolResult(ServerToolResultBlock { provider, .. })
            if provider != own =>
        {
            Some(Change::other_provider(provider, block.kind()))
        }
        _ => None,
    }
}

#[derive(Default)]
struct Messages {
    rows: Vec<Value>,
    map: SourceMap,
    changes: Vec<Transformation>,
    pending: BTreeSet<ToolCallId>,
}

impl Messages {
    fn change(&mut self, source: &RequestSourceRef, block: Option<usize>, change: Change) {
        self.changes.push(Transformation {
            source: source.clone(),
            block,
            change,
        });
    }

    fn cache(&mut self, source: &RequestSourceRef, marked: bool) {
        if marked {
            self.change(
                source,
                None,
                Change::CacheBreakpointDropped {
                    reason: "Chat Completions has no portable cache breakpoints".into(),
                },
            );
        }
    }

    fn result(
        &mut self,
        source: &RequestSourceRef,
        block: usize,
        result: &ToolResultBlock,
    ) -> Result<(), LowerError> {
        if !self.pending.remove(&result.call_id) {
            return Err(unsupported("tool result outside its assistant turn"));
        }
        let mut parts = Vec::new();
        if result.is_error {
            parts.push("Tool execution failed.");
        }
        for child in &result.content {
            if let ContentBlock::Text(t) = child {
                parts.push(&t.text);
            } else {
                return Err(unsupported("non-text Chat Completions tool result"));
            }
        }
        if result.is_error
            || parts.len() > 1
            || result
                .content
                .iter()
                .any(|c| matches!(c,ContentBlock::Text(t) if !t.citations.is_empty()))
        {
            self.change(
                source,
                Some(block),
                Change::Converted {
                    reason: "rendered tool result as plain text with any error flag".into(),
                },
            );
        }
        self.map.push(
            format!("/messages/{}", self.rows.len()),
            source.clone(),
            Some(block),
        );
        self.rows
            .push(json!({"role":"tool","tool_call_id":result.call_id,"content":parts.join("\n")}));
        Ok(())
    }

    fn item(&mut self, item: &RequestItem, own: &BindingNamespace) -> Result<(), LowerError> {
        let source = &item.source;
        self.cache(source, item.cache_breakpoint.is_some());
        let mut text = Vec::new();
        let mut calls = Vec::new();
        for (i, block) in item.item.content.iter().enumerate() {
            if let Some(omission) = omission(block, own) {
                self.change(source, Some(i), omission);
                continue;
            }
            match block {
                ContentBlock::ToolResult(result) => self.result(source, i, result)?,
                ContentBlock::Text(t) => {
                    if !self.pending.is_empty() && calls.is_empty() {
                        return Err(unsupported(
                            "message interrupts a Chat Completions tool round",
                        ));
                    }
                    if !t.citations.is_empty() || !calls.is_empty() {
                        self.change(
                            source,
                            Some(i),
                            Change::Converted {
                                reason: "rendered plain text separately from calls and citation metadata".into(),
                            },
                        );
                    }
                    text.push((i, &t.text));
                }
                ContentBlock::ToolCall(call) => {
                    if !self.pending.is_empty() && calls.is_empty() {
                        return Err(unsupported(
                            "assistant interrupts a Chat Completions tool round",
                        ));
                    }
                    if call.caller.is_some()
                        || call.toolset.is_some()
                        || call.id.as_str().trim().is_empty()
                        || call.name.as_str().trim().is_empty()
                    {
                        return Err(unsupported("invalid or provider-specific function call"));
                    }
                    self.pending.insert(call.id.clone());
                    self.map.push(
                        format!("/messages/{}/tool_calls/{}", self.rows.len(), calls.len()),
                        source.clone(),
                        Some(i),
                    );
                    let arguments = match &call.arguments {
                        Value::String(raw) => raw.clone(),
                        value => value.to_string(),
                    };
                    calls.push(json!({
                        "id": call.id,
                        "type": "function",
                        "function": {"name": call.name, "arguments": arguments}
                    }));
                }
                _ => {
                    return Err(unsupported(format!(
                        "Chat Completions content block {}",
                        block.kind()
                    )));
                }
            }
        }
        if text.is_empty() && calls.is_empty() {
            return Ok(());
        }
        let mut row = json!({"role":item.item.role.as_str()});
        let pointer = format!("/messages/{}/content", self.rows.len());
        match text.as_slice() {
            [] => row["content"] = Value::Null,
            [(i, t)] => {
                self.map.push(pointer, source.clone(), Some(*i));
                row["content"] = json!(t);
            }
            _ => {
                let mut parts = Vec::new();
                for (i, t) in text {
                    self.map.push(
                        format!("{pointer}/{}", parts.len()),
                        source.clone(),
                        Some(i),
                    );
                    parts.push(json!({"type":"text","text":t}));
                }
                row["content"] = Value::Array(parts);
            }
        }
        if !calls.is_empty() {
            row["tool_calls"] = Value::Array(calls);
        }
        self.rows.push(row);
        Ok(())
    }
}

fn tools(
    input: &CanonicalRequest,
    body: &mut Value,
    messages: &mut Messages,
) -> Result<(), LowerError> {
    let mut tools = Vec::new();
    for tool in &input.preamble.tools {
        let ToolSpec::Function {
            name,
            description,
            input_schema,
        } = &tool.spec
        else {
            return Err(unsupported("native tools in Chat Completions"));
        };
        messages
            .map
            .push(format!("/tools/{}", tools.len()), tool.source.clone(), None);
        messages.cache(&tool.source, tool.cache_breakpoint.is_some());
        tools.push(json!({
            "type": "function",
            "function": {"name": name, "description": description, "parameters": input_schema}
        }));
    }
    if tools.is_empty() {
        if matches!(
            input.tool_choice,
            ToolChoice::Required | ToolChoice::Tool { .. }
        ) {
            return Err(unsupported("required tool choice without tools"));
        }
        return Ok(());
    }
    body["tools"] = Value::Array(tools);
    if let Some(parallel) = input.parallel_tool_calls {
        body["parallel_tool_calls"] = json!(parallel);
    }
    match &input.tool_choice {
        ToolChoice::Auto => {}
        ToolChoice::None => body["tool_choice"] = json!("none"),
        ToolChoice::Required => body["tool_choice"] = json!("required"),
        ToolChoice::Tool { name } => {
            body["tool_choice"] = json!({"type":"function","function":{"name":name}});
        }
    }
    Ok(())
}

pub(super) fn request(
    input: &CanonicalRequest,
    adapter: AdapterInfo,
    local: Option<super::local::LocalServer>,
) -> Result<LoweredRequest, LowerError> {
    input.validate()?;
    if input.model.as_str().trim().is_empty()
        || input.output.max_output_tokens == Some(BilledTokens::ZERO)
    {
        return Err(unsupported("empty model or zero output budget"));
    }
    if input.reasoning.is_some() || input.output_schema.is_some() {
        return Err(unsupported(
            "reasoning controls or native JSON schema in Chat Completions",
        ));
    }
    let mut body =
        json!({"model":input.model.as_str(),"stream":true,"stream_options":{"include_usage":true}});
    if let Some(limit) = input.output.max_output_tokens {
        let field = match local {
            None | Some(super::local::LocalServer::Vllm) => "max_completion_tokens",
            Some(_) => "max_tokens",
        };
        body[field] = json!(limit);
    }
    if !input.output.stop_sequences.is_empty() {
        body["stop"] = json!(input.output.stop_sequences);
    }
    if let Some(extras) = input
        .extras
        .get(&WireDialect::ChatCompletions.extras_key(&adapter.id))
    {
        for (key, value) in extras {
            if !matches!(
                key.as_str(),
                "temperature" | "top_p" | "seed" | "frequency_penalty" | "presence_penalty"
            ) {
                return Err(unsupported(format!(
                    "unsupported Chat Completions parameter {key}"
                )));
            }
            body[key] = value.clone();
        }
    }
    let mut messages = Messages::default();
    for system in &input.preamble.system {
        messages.map.push(
            format!("/messages/{}", messages.rows.len()),
            system.source.clone(),
            None,
        );
        messages.cache(&system.source, system.cache_breakpoint.is_some());
        messages
            .rows
            .push(json!({"role":"system","content":system.text}));
    }
    tools(input, &mut body, &mut messages)?;
    let own = BindingNamespace::for_adapter(&adapter.id);
    for item in &input.items {
        messages.item(item, &own)?;
    }
    if messages.rows.is_empty() || !messages.pending.is_empty() {
        return Err(unsupported("empty or incomplete Chat Completions history"));
    }
    body["messages"] = Value::Array(messages.rows);
    let bytes = serde_json::to_vec(&body).map_err(|e| LowerError::Encode {
        message: e.to_string(),
    })?;
    let mut request = LoweredRequest::new(adapter, input.model.clone(), bytes, messages.map);
    request.transformations = messages.changes;
    Ok(request)
}
