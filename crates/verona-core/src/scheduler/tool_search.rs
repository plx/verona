//! Resolve fallback dispatch before authorization and commit scoped loads (#256).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use verona_context::tool_search::{self, DISPATCH, Target};
use verona_model::{capability, id::ObjectRef};
use verona_provider::request::ToolLoad;

use super::{AgentLoop, LoopError, ToolCallBlock, ToolResult, Value};
use crate::{capabilities::Document, controls::read_object};

impl AgentLoop {
    pub(super) fn activation(&self, call: &ToolCallBlock) -> bool {
        self.native_skill(call)
            || (call.name == ToolLoad::SEARCH
                && tool_search::installed(&self.setup.preamble.base, ToolLoad::SEARCH))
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
                    && let Some(tool) = catalog.get(&load.name)
                    && tool.input_schema == load.input_schema
                    && tool.description == load.description
                {
                    names.insert(load.name);
                }
            }
        }
        Ok(names)
    }

    /// Resolve only *deferred* names. The target, its arguments and origin pass
    /// through the ordinary scheduler, including approvals, cancellation and
    /// accounting. All calls in a batch see the same pre-search context.
    pub(super) fn resolve_dispatch(
        &self,
        calls: &mut Cow<'_, [ToolCallBlock]>,
    ) -> Result<BTreeMap<usize, String>, LoopError> {
        let dispatch = tool_search::installed(&self.setup.preamble.base, DISPATCH);
        let catalog = self.setup.preamble.deferred_tools();
        let mut errors = BTreeMap::new();
        let mut active = None;
        for index in 0..calls.len() {
            if dispatch && calls[index].name == DISPATCH {
                let Ok(target) = serde_json::from_value::<Target>(calls[index].arguments.clone())
                else {
                    errors.insert(
                        index,
                        "expected a loaded tool name and an arguments object".into(),
                    );
                    continue;
                };
                if catalog.get(&target.name).is_none() {
                    errors.insert(
                        index,
                        "call_tool requires a deferred tool in this epoch".into(),
                    );
                    continue;
                }
                let call = &mut calls.to_mut()[index];
                call.name = target.name;
                call.arguments = Value::Object(target.arguments);
            }
            let name = &calls[index].name;
            let Some(definition) = catalog.get(name) else {
                continue;
            };
            if active.is_none() {
                active = Some(self.active_tools()?);
            }
            if !active.as_ref().is_some_and(|names| names.contains(name)) {
                errors.insert(index, "the tool is deferred and has not been loaded".into());
            } else if !self
                .setup
                .tools
                .get(name)
                .is_some_and(|live| live.definition() == definition)
            {
                errors.insert(
                    index,
                    "the loaded tool changed since the epoch began".into(),
                );
            }
        }
        Ok(errors)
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
                && loaded.insert(tool.name.clone())
            {
                loads.push(self.session.put_json(&ToolLoad {
                    call_id: call.id.clone(),
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                })?);
            }
        }
        Ok(loads)
    }
}
