//! Resolve fallback dispatch before authorization and commit scoped loads (#256).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use verona_context::tool_search::{self, Target};
use verona_model::{capability, id::ObjectRef};
use verona_provider::request::ToolLoad;
use verona_types::BuiltinTool;

use super::arguments::{ArgumentCheck, Presented};
use super::{AgentLoop, LoopError, Refusal, ToolCallBlock, ToolResult, Value};
use crate::{capabilities::Document, controls::read_object};

impl AgentLoop {
    pub(super) fn activation(&self, call: &ToolCallBlock) -> bool {
        self.native_skill(call)
            || (call.name.as_str() == BuiltinTool::ToolSearch.name()
                && tool_search::installed(
                    &self.setup.preamble.base,
                    BuiltinTool::ToolSearch.name(),
                ))
    }

    /// Derive authority from the selected path. A restart, a fold and a rewind
    /// all use the same rule. An ordinary skill or manual grants no callable name.
    pub(super) fn active_tools(&self) -> Result<BTreeSet<String>, LoopError> {
        let mut names = BTreeSet::new();
        let catalog = self.setup.preamble.deferred_tools();
        if !catalog.is_empty()
            && let Some(path) = self.session.state().context.head()
        {
            for reference in capability::active(path) {
                if let Document::Tool(load) = read_object(&self.session, reference)?
                    && self.setup.preamble.matches_load(&load)
                    && self
                        .setup
                        .preamble
                        .bound_load(&load, reference)
                        .map_err(crate::session::SessionError::Encode)?
                {
                    names.insert(load.name);
                }
            }
        }
        Ok(names)
    }

    /// Resolve direct mode names and deferred targets of `call_tool` against
    /// the generating request. The target, its arguments and origin pass
    /// through the ordinary scheduler, including approvals, cancellation and
    /// accounting. All calls in a batch see the same pre-search context.
    ///
    /// A `call_tool` call's own arguments are checked against the schema
    /// `presented` for it, with repair for legacy targets, before
    /// its target is read (#912, #1582).
    /// Returns what that check repaired or skipped, by call index, and adds
    /// each call it cannot resolve to `refusals`.
    pub(super) fn resolve_dispatch(
        &self,
        presented: &Presented,
        calls: &mut Cow<'_, [ToolCallBlock]>,
        refusals: &mut BTreeMap<usize, Refusal>,
    ) -> Result<BTreeMap<usize, ArgumentCheck>, LoopError> {
        let dispatch =
            tool_search::installed(&self.setup.preamble.base, BuiltinTool::CallTool.name());
        let catalog = self.setup.preamble.deferred_tools();
        let mut envelopes = BTreeMap::new();
        let mut active = None;
        for index in 0..calls.len() {
            if (dispatch || presented.dispatch)
                && calls[index].name.as_str() == BuiltinTool::CallTool.name()
            {
                if let Err(refusal) =
                    self.check_envelope(presented, dispatch, index, calls, &mut envelopes)
                {
                    refusals.insert(index, refusal);
                    continue;
                }
                if !dispatch {
                    continue;
                }
                // Without a presented schema, the envelope's shape is still
                // checked here.
                let Ok(target) = serde_json::from_value::<Target>(calls[index].arguments.clone())
                else {
                    refusals.insert(
                        index,
                        Refusal::other("expected a loaded tool name and an arguments object"),
                    );
                    continue;
                };
                let name = match presented.resolve_mode(&target.name) {
                    Ok(name) => name,
                    Err(reason) => {
                        refusals.insert(index, reason);
                        continue;
                    }
                };
                if catalog.get(name).is_none() {
                    refusals.insert(
                        index,
                        Refusal::other("call_tool requires a deferred tool in this epoch"),
                    );
                    continue;
                }
                let call = &mut calls.to_mut()[index];
                call.name = name.into();
                call.arguments = Value::Object(target.arguments);
            } else {
                let wire = calls[index].name.as_str();
                match presented.resolve_mode(wire) {
                    Ok(name) if name != wire => {
                        let logical = name.into();
                        calls.to_mut()[index].name = logical;
                    }
                    Ok(_) => {}
                    Err(reason) => {
                        refusals.insert(index, reason);
                        continue;
                    }
                }
            }
            let name = calls[index].name.as_str();
            let Some(definition) = catalog.get(name) else {
                continue;
            };
            if active.is_none() {
                active = Some(self.active_tools()?);
            }
            if !active.as_ref().is_some_and(|names| names.contains(name)) {
                refusals.insert(
                    index,
                    Refusal::other("the tool is deferred and has not been loaded"),
                );
            } else if !self.still_offered(definition) {
                refusals.insert(
                    index,
                    Refusal::other("the loaded tool changed since the epoch began"),
                );
            }
        }
        Ok(envelopes)
    }

    /// Only names returned by the installed search can select a frozen
    /// declaration. No remote schema is read from the search result.
    pub(super) fn tool_loads(
        &self,
        call: &ToolCallBlock,
        result: &ToolResult,
        loaded: &mut BTreeSet<String>,
    ) -> Result<Vec<ObjectRef>, LoopError> {
        let mut loads = Vec::new();
        let catalog = self.setup.preamble.deferred_tools();
        for value in result
            .structured
            .as_ref()
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(tool) = value.as_str().and_then(|name| catalog.get(name))
                && loaded.insert(tool.name.to_string())
            {
                let load = ToolLoad {
                    call_id: call.id.clone(),
                    name: tool.name.to_string(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                };
                loads.push(
                    self.session
                        .put_json(&self.setup.preamble.recorded_load(&load))?,
                );
            }
        }
        Ok(loads)
    }
}
