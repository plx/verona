//! Preserve native part boundaries, call IDs and bound signatures (#158).

use std::collections::VecDeque;

use serde::Serialize;
use serde_json::{Value, json};
use verona_content::{
    block::{ContentBlock, MediaSource, ReasoningBlock, ToolResultBlock},
    item::Role,
};
use verona_provider::{
    adapter::Change,
    error::LowerError,
    request::{CanonicalRequest, Provenance, RequestItem},
};

use super::{Evidence, PROVIDER, unsupported};
use crate::gemini::{GENERATED_ID, valid_function};

#[derive(Serialize)]
struct Row {
    role: &'static str,
    parts: Vec<Value>,
}

fn media(source: &MediaSource) -> Result<Value, LowerError> {
    match source {
        MediaSource::Base64 { media_type, data } => {
            Ok(json!({"inlineData":{"mimeType":media_type,"data":data}}))
        }
        MediaSource::Text { text, .. } => Ok(json!({"text":text})),
        _ => Err(unsupported("non-inline Gemini media")),
    }
}

fn ordinary(block: &ContentBlock) -> Result<Value, LowerError> {
    match block {
        ContentBlock::Text(text) if text.citations.is_empty() => Ok(json!({"text":text.text})),
        ContentBlock::Image(image) => media(&image.source),
        ContentBlock::Document(doc)
            if doc.title.is_none() && doc.context.is_none() && !doc.enable_citations =>
        {
            media(&doc.source)
        }
        _ => Err(unsupported(
            "unsupported Gemini content block or annotation",
        )),
    }
}

fn function_response(result: &ToolResultBlock, name: &str) -> Result<Value, LowerError> {
    let mut text = Vec::new();
    let mut files = Vec::new();
    for block in &result.content {
        let part = ordinary(block)?;
        if let Some(value) = part.get("text") {
            text.push(value.clone());
        } else {
            files.push(part);
        }
    }
    let output = match text.as_slice() {
        [] => Value::String(String::new()),
        [only] => only.clone(),
        _ => Value::Array(text),
    };
    let key = if result.is_error { "error" } else { "output" };
    let mut response = json!({"name":name,"response":{(key):output}});
    if !result.call_id.starts_with(GENERATED_ID) {
        response["id"] = json!(result.call_id);
    }
    if !files.is_empty() {
        response["parts"] = Value::Array(files);
    }
    Ok(json!({"functionResponse":response}))
}

#[derive(Default)]
struct History {
    rows: Vec<Row>,
    pending: VecDeque<(String, String)>,
}

impl History {
    fn part(&mut self, block: &ContentBlock, role: Role) -> Result<Value, LowerError> {
        match block {
            ContentBlock::ToolCall(call) => {
                if !valid_function(&call.name)
                    || !call.arguments.is_object()
                    || call.caller.is_some()
                    || call.toolset.is_some()
                {
                    return Err(unsupported("invalid Gemini function call"));
                }
                self.pending.push_back((call.id.clone(), call.name.clone()));
                let mut value = json!({"name":call.name,"args":call.arguments});
                if !call.id.starts_with(GENERATED_ID) {
                    value["id"] = json!(call.id);
                }
                Ok(json!({"functionCall":value}))
            }
            ContentBlock::ToolResult(result) => {
                let Some((_, name)) = self.pending.pop_front_if(|(id, _)| *id == result.call_id)
                else {
                    return Err(unsupported(
                        "Gemini function results must follow call order",
                    ));
                };
                function_response(result, &name)
            }
            _ if role != Role::Assistant && !self.pending.is_empty() => {
                Err(unsupported("expected Gemini function results"))
            }
            _ => ordinary(block),
        }
    }

    fn push(&mut self, role: Role, part: Value) -> String {
        let name = if role == Role::Assistant {
            "model"
        } else {
            "user"
        };
        if self.rows.last().is_none_or(|row| row.role != name) {
            self.rows.push(Row {
                role: name,
                parts: Vec::new(),
            });
        }
        let row = self.rows.len() - 1;
        let parts = &mut self.rows[row].parts;
        let pointer = format!("/contents/{row}/parts/{}", parts.len());
        parts.push(part);
        pointer
    }

    // Gemini can sign a *visible* text or function-call part. The sibling
    // reasoning block is bound separately so a copy retains the visible
    // content, with no signature attached to a new request prefix.
    fn reasoning(
        &mut self,
        block: &ReasoningBlock,
        previous: Option<&str>,
    ) -> Result<String, LowerError> {
        let native = block
            .native
            .as_ref()
            .filter(|n| n.provider == PROVIDER)
            .ok_or_else(|| unsupported("unknown Gemini thought metadata"))?;
        let kind = native.value["kind"].as_str().unwrap_or_default();
        if kind == "thought" {
            let mut part = json!({"thought":true,"text":block.text});
            if let Some(signature) = &block.signature {
                part["thoughtSignature"] = signature.clone().into();
            }
            return Ok(self.push(Role::Assistant, part));
        }
        let signature = block
            .signature
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| unsupported("missing bound Gemini signature"))?;
        if kind == "empty" {
            return Ok(self.push(
                Role::Assistant,
                json!({"text":"","thoughtSignature":signature}),
            ));
        }
        let pointer = previous.ok_or_else(|| unsupported("detached Gemini signature"))?;
        let Some(part) = self.rows.last_mut().and_then(|row| row.parts.last_mut()) else {
            return Err(unsupported("missing signed Gemini part"));
        };
        let valid = match kind {
            "text" => part["text"].is_string(),
            "functionCall" => {
                part["functionCall"].is_object() && native.value["id"] == part["functionCall"]["id"]
            }
            _ => false,
        };
        if !valid || part.get("thoughtSignature").is_some() {
            return Err(unsupported("mismatched Gemini signature"));
        }
        part["thoughtSignature"] = signature.into();
        Ok(format!("{pointer}/thoughtSignature"))
    }

    fn item(
        &mut self,
        item: &RequestItem,
        model: &str,
        evidence: &mut Evidence,
    ) -> Result<(), LowerError> {
        let source = &item.source;
        let role = item.item.role;
        evidence.cache(source, item.cache_breakpoint.is_some());
        if role == Role::System {
            evidence.note(
                source,
                None,
                Change::Converted {
                    reason: "inline system notice sent in its original position as user content"
                        .into(),
                },
            );
        }
        let mut previous = None;
        for (index, block) in item.item.content.iter().enumerate() {
            let at = Some(index);
            if block.binding().is_some_and(|binding| {
                item.provenance != Provenance::Original || !binding.readable_by(PROVIDER, model)
            }) {
                evidence.note(source, at, Change::OmittedBound);
                previous = None;
                continue;
            }
            let pointer = if let ContentBlock::Reasoning(thought) = block {
                if thought.binding.is_none() {
                    evidence.note(
                        source,
                        at,
                        Change::Omitted {
                            reason: "unbound reasoning cannot be replayed to Gemini".into(),
                        },
                    );
                    previous = None;
                    continue;
                }
                self.reasoning(thought, previous.take().as_deref())?
            } else {
                let part = self.part(block, role)?;
                let pointer = self.push(role, part);
                previous = Some(pointer.clone());
                pointer
            };
            evidence.map.push(pointer, source.clone(), at);
        }
        Ok(())
    }
}

pub(super) fn contents(
    request: &CanonicalRequest,
    evidence: &mut Evidence,
) -> Result<Value, LowerError> {
    let mut history = History::default();
    for item in &request.items {
        history.item(item, request.model.as_str(), evidence)?;
    }
    if history.rows.is_empty() || !history.pending.is_empty() {
        return Err(unsupported("empty or incomplete Gemini conversation"));
    }
    Ok(json!(history.rows))
}
