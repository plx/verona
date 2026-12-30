//! Client-executed Responses tool search over the host's frozen inventory (#256).

use std::collections::{BTreeMap, BTreeSet};

use super::{
    CanonicalRequest, ContentBlock, RequestItem, RequestSourceRef, Sources, ToolChoice, Value, json,
};
use verona_provider::request::ToolLoad;
use verona_types::{BuiltinTool, ToolCallId};

/// Earlier models, private aliases and non-Responses providers use the
/// accompanying manual. GPT-5.4 introduced client tool search on Responses.
fn supported(model: &str) -> bool {
    let Some(version) = model
        .strip_prefix("gpt-")
        .and_then(|id| id.split('-').next())
    else {
        return false;
    };
    let (major, minor) = version.split_once('.').unwrap_or((version, "0"));
    matches!((major.parse::<u16>(), minor.parse::<u16>()), (Ok(a), Ok(b)) if (a,b) >= (5,4))
}

#[derive(Default)]
pub(super) struct ClientSearch<'a> {
    pub(super) enabled: bool,
    outputs: BTreeMap<&'a ToolCallId, Vec<(&'a RequestSourceRef, &'a ToolLoad)>>,
    inline: BTreeSet<&'a RequestSourceRef>,
}

impl<'a> ClientSearch<'a> {
    pub(super) fn plan(request: &'a CanonicalRequest) -> Self {
        let mut plan = Self::default();
        if !supported(request.model.as_str())
            || matches!(&request.tool_choice, ToolChoice::Tool{name} if name == BuiltinTool::ToolSearch.name())
            || !request.preamble.tools.iter().any(|t| {
                t.source.as_preamble() == Some(ToolLoad::SEARCH_SOURCE)
                    && t.spec.name() == BuiltinTool::ToolSearch.name()
            })
        {
            return plan;
        }
        plan.enabled = true;
        let mut pending = BTreeSet::new();
        for item in &request.items {
            for block in &item.item.content {
                match block {
                    ContentBlock::ToolCall(call)
                        if call.name.as_str() == BuiltinTool::ToolSearch.name()
                            && call.arguments.is_object()
                            && call.caller.is_none()
                            && call.toolset.is_none() =>
                    {
                        pending.insert(&call.id);
                    }
                    // A native search output carries definitions and status
                    // only. Keep a failed call and its result as an ordinary
                    // function pair so the model receives the actual error.
                    ContentBlock::ToolResult(result)
                        if !result.is_error && pending.remove(&result.call_id) =>
                    {
                        plan.outputs.insert(&result.call_id, Vec::new());
                    }
                    _ => {}
                }
            }

            // A retained load whose originating call has left the sequence
            // must keep its manual. Never synthesize a dangling search result.
            if let Some(load) = &item.tool_load
                && !load.name.is_empty()
                && load.name.len() <= 64
                && load
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                && let Some(output) = plan.outputs.get_mut(&load.call_id)
            {
                output.push((&item.source, load));
                plan.inline.insert(&item.source);
            }
        }
        plan
    }

    pub(super) fn includes(&self, item: &RequestItem) -> bool {
        self.inline.contains(&item.source)
    }

    pub(super) fn searched(&self, call_id: &ToolCallId) -> bool {
        self.outputs.contains_key(call_id)
    }

    pub(super) fn output(
        &self,
        call_id: &ToolCallId,
        index: usize,
        sources: &mut Sources,
    ) -> Value {
        let tools: Vec<_> = self.outputs[call_id]
            .iter()
            .enumerate()
            .map(|(position, (source, load))| {
                sources.map.push(
                    format!("/input/{index}/tools/{position}"),
                    (*source).clone(),
                    None,
                );
                json!({"type":"function","name":load.name, "description":load.description,
                "parameters":load.input_schema, "strict":false, "defer_loading":true})
            })
            .collect();
        json!({"type":"tool_search_output","execution":"client","call_id":call_id,"status":"completed","tools":tools})
    }
}
