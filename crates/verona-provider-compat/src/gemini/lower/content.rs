//! Preserve native part boundaries, call IDs and bound signatures (#158).

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{Value, json};
use verona_catalog::model::MediaInputs;
use verona_content::{
    block::{
        ContentBlock, MediaSource, ReasoningBlock, ServerToolCallBlock, ServerToolResultBlock,
        ToolResultBlock,
    },
    item::Role,
};
use verona_provider::{
    adapter::Change,
    error::LowerError,
    request::{CanonicalRequest, Provenance, RequestItem},
};
use verona_types::{MediaType, ModelId, ToolCallId};

use super::{Evidence, unsupported};
use crate::gemini::{GENERATED_ID, valid_function};
use verona_types::GOOGLE_NAMESPACE;

#[derive(Serialize)]
struct Row {
    role: &'static str,
    parts: Vec<Value>,
}

fn ordinary(
    block: &ContentBlock,
    media: Option<MediaInputs>,
    in_reply: bool,
) -> Result<Value, LowerError> {
    let (source, title) = match block {
        ContentBlock::Text(text) if text.citations.is_empty() => {
            return Ok(json!({"text":text.text}));
        }
        ContentBlock::Image(image) => (&image.source, None),
        ContentBlock::Document(doc)
            if doc.context.is_none()
                && !doc.enable_citations
                && (doc.title.is_none()
                    || (media.is_some() && matches!(doc.source, MediaSource::Base64 { .. }))) =>
        {
            if let MediaSource::Text { text, .. } = &doc.source {
                return Ok(json!({"text":text}));
            }
            (&doc.source, doc.title.as_deref())
        }
        _ => {
            return Err(unsupported(
                "unsupported Gemini content block or annotation",
            ));
        }
    };
    let MediaSource::Base64 { media_type, data } = source else {
        return Err(unsupported("non-inline Gemini media"));
    };
    let pdf = media_type.is(&MediaType::APPLICATION_PDF);
    if let Some(inputs) = media {
        if pdf && !inputs.pdfs {
            return Err(unsupported("Gemini PDF input for this model"));
        }
        if !inputs.images && (matches!(block, ContentBlock::Image(_)) || media_type.is_image()) {
            return Err(unsupported("Gemini image input for this model"));
        }
    }
    let mut part = json!({"inlineData":{"mimeType":media_type,"data":data}});
    if let Some(title) = title {
        // Retained tool files carry a name. Only a cataloged, supported
        // image or PDF in a native function response can carry it here.
        if !in_reply || !(pdf || media_type.is_image()) {
            return Err(unsupported("Gemini document title"));
        }
        part["inlineData"]["displayName"] = json!(title);
    }
    Ok(part)
}

fn function_response(
    result: &ToolResultBlock,
    name: &str,
    media: Option<MediaInputs>,
) -> Result<Value, LowerError> {
    let mut text = Vec::new();
    let mut files = Vec::new();
    for block in &result.content {
        let part = ordinary(block, media, true)?;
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
    if !result.call_id.as_str().starts_with(GENERATED_ID) {
        response["id"] = json!(result.call_id);
    }
    if !files.is_empty() {
        response["parts"] = Value::Array(files);
    }
    Ok(json!({"functionResponse":response}))
}

#[derive(Default)]
struct History {
    media: Option<MediaInputs>,
    rows: Vec<Row>,
    // Settlement order may differ from the signed assistant's call order.
    // Each call reserves one slot in the next user row, including when
    // Google omitted an ID and the adapter assigned one locally.
    pending: BTreeMap<ToolCallId, (usize, String)>,
    replies: Vec<Value>,
}

impl History {
    fn part(&mut self, block: &ContentBlock, role: Role) -> Result<Value, LowerError> {
        match block {
            ContentBlock::ToolCall(call) => {
                if !valid_function(call.name.as_str())
                    || call.id.as_str().trim().is_empty()
                    || !call.arguments.is_object()
                    || call.caller.is_some()
                    || call.toolset.is_some()
                {
                    return Err(unsupported("invalid Gemini function call"));
                }
                self.pending
                    .insert(call.id.clone(), (self.replies.len(), call.name.to_string()));
                self.replies.push(Value::Null);
                Ok(crate::gemini::function_call(call))
            }
            _ if role != Role::Assistant && !self.pending.is_empty() => {
                Err(unsupported("expected Gemini function results"))
            }
            ContentBlock::Text(text) => Ok(json!({"text":text.text})),
            _ => ordinary(block, self.media, false),
        }
    }

    fn reply(&mut self, result: &ToolResultBlock) -> Result<(String, bool), LowerError> {
        let received = self.replies.len() - self.pending.len();
        let (index, name) = self
            .pending
            .remove(&result.call_id)
            .ok_or_else(|| unsupported("unexpected Gemini function result"))?;
        self.replies[index] = function_response(result, &name, self.media)?;
        let row = self.rows.len();
        if self.pending.is_empty() {
            self.rows.push(Row {
                role: "user",
                parts: std::mem::take(&mut self.replies),
            });
        }
        Ok((format!("/contents/{row}/parts/{index}"), received != index))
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
            .filter(|n| n.provider == *GOOGLE_NAMESPACE)
            .ok_or_else(|| unsupported("unknown Gemini thought metadata"))?;
        let kind = native.value["kind"].as_str().unwrap_or_default();
        if kind == "thought" {
            let mut part = json!({"thought":true,"text":block.text});
            if let Some(signature) = &block.signature {
                if signature.is_empty() || native.value != crate::gemini::signed_part(part.clone())
                {
                    return Err(unsupported("mismatched Gemini thought signature"));
                }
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
        if native.value != crate::gemini::signed_part(part.clone())
            || part.get("thoughtSignature").is_some()
        {
            return Err(unsupported("mismatched Gemini signature"));
        }
        part["thoughtSignature"] = signature.into();
        Ok(format!("{pointer}/thoughtSignature"))
    }

    fn item(
        &mut self,
        item: &RequestItem,
        model: &ModelId,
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
                item.provenance != Provenance::Original
                    || !binding.readable_by(&GOOGLE_NAMESPACE, model)
            }) {
                evidence.note(source, at, Change::OmittedBound);
                previous = None;
                continue;
            }
            // The decoder makes no server tool block, so one of Google's own
            // is refused below.
            if let ContentBlock::ServerToolCall(ServerToolCallBlock { provider, .. })
            | ContentBlock::ServerToolResult(ServerToolResultBlock { provider, .. }) = block
                && *provider != *GOOGLE_NAMESPACE
            {
                let omission = Change::other_provider(provider, block.kind());
                evidence.note(source, at, omission);
                previous = None;
                continue;
            }
            if let ContentBlock::ToolResult(result) = block {
                let (pointer, reordered) = self.reply(result)?;
                if reordered {
                    evidence.note(
                        source,
                        at,
                        Change::Converted {
                            reason: "paired Gemini function result in model call order".into(),
                        },
                    );
                }
                evidence.map.push(pointer, source.clone(), at);
                previous = None;
                continue;
            }
            if self.pending.len() != self.replies.len() {
                return Err(unsupported("interleaved Gemini function results"));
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
                if let ContentBlock::Text(text) = block
                    && !text.citations.is_empty()
                {
                    evidence.note(
                        source,
                        at,
                        Change::Omitted {
                            reason: "citations with no Gemini form; the text was sent \
                                     without them"
                                .into(),
                        },
                    );
                }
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
    media: Option<MediaInputs>,
) -> Result<Value, LowerError> {
    let mut history = History {
        media,
        ..History::default()
    };
    for item in &request.items {
        history.item(item, &request.model, evidence)?;
    }
    if history.rows.is_empty() || !history.pending.is_empty() {
        return Err(unsupported("empty or incomplete Gemini conversation"));
    }
    Ok(json!(history.rows))
}
