//! Search the immutable deferred inventory and bind its two host tools (#256, #1328).
//!
//! Searches select within the recorded epoch. They neither contact a source nor
//! invoke a target. Only the scheduler can commit a load and authorize a call.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use verona_provider::request::{Preamble, PreambleSource, ToolDefinition, ToolLoad};
use verona_tools::{
    context::ToolContext,
    meta::ToolMeta,
    registry::{RegistryError, ToolOrigin, ToolRegistry},
    result::{ToolError, ToolResult},
    tool::Tool,
};
use verona_types::BuiltinTool;

use crate::tool_catalog::DeferredTools;

const DISPATCH_SOURCE: PreambleSource<'static> =
    PreambleSource::Builtin(BuiltinTool::CallTool.name());
/// The two host tools. A session needs both to load a deferred tool on any model.
pub const NAMES: [&str; 2] = [BuiltinTool::ToolSearch.name(), BuiltinTool::CallTool.name()];
/// Counted in characters, as the input schema's `maxLength` counts them.
const QUERY_CHARS: usize = 256;
const MATCHES: usize = 3;
const DEFINITION_BYTES: usize = 64 * 1024;

/// True only for Verona's built-in function, never a private tool with the
/// same name. An old epoch that predates search keeps its original surface.
#[must_use]
pub fn installed(preamble: &Preamble, name: &str) -> bool {
    let source = match BuiltinTool::from_name(name) {
        Some(BuiltinTool::ToolSearch) => ToolLoad::SEARCH_SOURCE,
        Some(BuiltinTool::CallTool) => DISPATCH_SOURCE,
        _ => return false,
    };
    preamble
        .tools
        .iter()
        .any(|d| d.spec.name() == name && d.source.as_preamble() == Some(source))
}

/// Advertise the pair before applying child restrictions. The definitions are
/// independent of the size and contents of the inventory.
pub fn declare(preamble: &mut Preamble, tools: &ToolRegistry) {
    if !preamble
        .system
        .iter()
        .any(|block| block.source.as_preamble() == Some(DeferredTools::INDEX_SOURCE))
        || NAMES.iter().any(|name| {
            tools.contains(name) || preamble.tools.iter().any(|d| d.spec.name() == *name)
        })
    {
        return;
    }
    for (source, tool) in bindings(DeferredTools::default()) {
        preamble.tools.push(ToolDefinition::function(
            source,
            tool.name(),
            tool.description(),
            tool.input_schema(),
        ));
    }
}

/// Append complete discovery cues for eligible, bound modes (#1593).
/// The host selects the inventory after applying child restrictions.
/// Keep a complete query when its description would exceed the budget.
pub fn mode_cues<'a>(preamble: &mut Preamble, modes: impl IntoIterator<Item = (&'a str, &'a str)>) {
    const CUE_BYTES: usize = 1024;
    if !installed(preamble, BuiltinTool::ToolSearch.name()) {
        return;
    }
    let Some(index) = preamble
        .system
        .iter_mut()
        .find(|block| block.source.as_preamble() == Some(DeferredTools::INDEX_SOURCE))
    else {
        return;
    };
    let mut remaining = CUE_BYTES;
    for (name, description) in modes {
        let cue = format!("\nSearch for {name}");
        let Some(space) = remaining.checked_sub(cue.len()) else {
            continue;
        };
        index.text.push_str(&cue);
        remaining = space;
        // Prefer a usable exact query over dropping a mode because its
        // description is long. Never cut a description mid-sentence.
        if !description.is_empty() && description.len() + 2 <= remaining {
            index.text.push_str(": ");
            index.text.push_str(description);
            remaining -= description.len() + 2;
        }
    }
}

fn bindings(catalog: DeferredTools) -> [(PreambleSource<'static>, Arc<dyn Tool>); 2] {
    [
        (ToolLoad::SEARCH_SOURCE, Arc::new(Search(catalog))),
        (DISPATCH_SOURCE, Arc::new(Dispatch)),
    ]
}

/// Bind only the recorded host tools to the final restricted inventory.
///
/// # Errors
/// A host-owned name cannot replace a previously recorded built-in.
pub fn install(
    preamble: &Preamble,
    catalog: &DeferredTools,
    tools: &mut Arc<ToolRegistry>,
) -> Result<(), RegistryError> {
    if installed(preamble, BuiltinTool::ToolSearch.name())
        || installed(preamble, BuiltinTool::CallTool.name())
    {
        for (_, tool) in bindings(catalog.clone()) {
            if installed(preamble, tool.name()) {
                Arc::make_mut(tools).register(ToolOrigin::Builtin, tool)?;
            }
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    query: String,
}

/// The fallback dispatcher accepts exactly a name and a JSON object.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// Qualified name from a loaded definition.
    pub name: String,
    /// The arguments the target's normal validation and permission checks see.
    pub arguments: serde_json::Map<String, Value>,
}

struct Search(DeferredTools);

impl Search {
    fn matches(&self, query: &str) -> Result<Vec<&str>, ToolError> {
        if query.chars().count() > QUERY_CHARS || query.trim().is_empty() {
            return Err(ToolError::invalid_arguments(
                "expected a nonblank query of at most 256 characters",
            ));
        }
        let exact = self.0.get(query.trim());
        let query = query.trim().to_lowercase();
        let words: Vec<_> = query.split_whitespace().collect();
        // Exact names win even when a common term fills the first page.
        let candidates = exact.map_or_else(|| self.0.definitions(), std::slice::from_ref);
        let mut remaining = DEFINITION_BYTES;
        let mut names = Vec::new();
        let mut oversized = false;
        for tool in candidates {
            if exact.is_none() {
                let text = format!("{} {}", tool.name, tool.description).to_lowercase();
                if !words.iter().all(|word| text.contains(word)) {
                    continue;
                }
            }
            let size = serde_json::to_vec(tool)
                .map_err(|e| ToolError::failed(e.to_string()))?
                .len();
            if size > remaining {
                oversized = true;
                continue;
            }
            remaining -= size;
            names.push(tool.name.as_str());
            if names.len() == MATCHES {
                break;
            }
        }
        if names.is_empty() && oversized {
            return Err(ToolError::failed(
                "the matching definition exceeds the 64 KiB load limit",
            ));
        }
        Ok(names)
    }
}

#[async_trait]
impl Tool for Search {
    fn name(&self) -> &'static str {
        BuiltinTool::ToolSearch.name()
    }
    fn description(&self) -> &'static str {
        "Find and load up to three deferred tools for this region. Give a qualified name or keywords in the name and description. Wait for the results before calling a loaded tool."
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"query":{"type":"string","minLength":1,"maxLength":QUERY_CHARS}},"required":["query"],"additionalProperties":false})
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled()?;
        let query: Query = serde_json::from_value(args).map_err(|error| {
            ToolError::invalid_arguments(format!("expected a search query: {error}"))
        })?;
        let names = self.matches(&query.query)?;
        let text = if names.is_empty() {
            "No matching deferred tools.".into()
        } else {
            format!("Loaded tools: {}", names.join(", "))
        };
        Ok(ToolResult::text(text).with_structured(json!(names)))
    }
}

struct Dispatch;

#[async_trait]
impl Tool for Dispatch {
    fn name(&self) -> &'static str {
        BuiltinTool::CallTool.name()
    }
    fn description(&self) -> &'static str {
        "Call one tool loaded by tool_search when given a manual. Use its qualified name and arguments matching the loaded input schema."
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"name":{"type":"string","minLength":1},"arguments":{"type":"object"}},"required":["name","arguments"],"additionalProperties":false})
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::conservative()
    }
    async fn call(&self, _: &ToolContext, _: Value) -> Result<ToolResult, ToolError> {
        // The host resolves valid dispatches before authorization. A direct
        // registry call must never be able to bypass the scheduler.
        Err(ToolError::failed(
            "call_tool needs an active tool load in the current session",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verona_tools::context::test_operation_id;

    fn catalog(names: &[(&str, usize)]) -> Search {
        described(
            names
                .iter()
                .map(|(name, bytes)| (*name, "x".repeat(*bytes))),
        )
    }

    fn described<'a>(tools: impl IntoIterator<Item = (&'a str, String)>) -> Search {
        let definitions: Vec<_> = tools
            .into_iter()
            .map(|(name, description)| {
                verona_tools::tool::ToolDefinition::new(name, description, json!({"type":"object"}))
            })
            .collect();
        Search(serde_json::from_value(json!(definitions)).unwrap())
    }

    #[test]
    fn query_limit_counts_characters_as_the_input_schema_declares() {
        let cjk = "日程会議".repeat(25);
        assert_eq!((cjk.chars().count(), cjk.len()), (100, 300));
        let search = described([("calendar", format!("Find {cjk} slots."))]);
        assert_eq!(
            search.input_schema(),
            json!({"type":"object","properties":{"query":{"type":"string","minLength":1,"maxLength":256}},"required":["query"],"additionalProperties":false})
        );
        assert_eq!(search.matches(&cjk), Ok(vec!["calendar"]));
        // 512 bytes, but only the 256 characters the schema allows.
        assert_eq!(search.matches(&"é".repeat(256)), Ok(vec![]));
        let refused = Err(ToolError::invalid_arguments(
            "expected a nonblank query of at most 256 characters",
        ));
        assert_eq!(search.matches(&"é".repeat(257)), refused);
        assert_eq!(search.matches(" \n "), refused);
    }

    #[test]
    fn definition_limit_counts_whole_serialized_definitions_without_partial_schemas() {
        let search = catalog(&[
            ("tool_1", 40_000),
            ("tool_2", 40_000),
            ("tool_3", 100),
            ("tool_large", DEFINITION_BYTES),
        ]);
        assert_eq!(search.matches("tool").unwrap(), ["tool_1", "tool_3"]);
        assert!(search.matches("tool_large").is_err());
    }

    #[test]
    fn exact_qualified_names_load_only_that_definition_even_when_beyond_the_match_limit() {
        let search = catalog(&[("tool_1", 1), ("tool_2", 1), ("tool_3", 1), ("Tool", 1)]);
        assert_eq!(search.matches("Tool").unwrap(), ["Tool"]);
        assert_eq!(
            search.matches("tool").unwrap(),
            ["tool_1", "tool_2", "tool_3"]
        );
    }

    #[tokio::test]
    async fn arguments_that_are_no_query_say_what_is_wrong_with_them() {
        for (args, reason) in [
            (json!({}), "missing field `query`"),
            (
                json!({"query": 7}),
                "invalid type: integer `7`, expected a string",
            ),
        ] {
            let error = catalog(&[("tool", 1)])
                .call(&ToolContext::new(test_operation_id(1)), args)
                .await
                .unwrap_err();
            let message = format!("expected a search query: {reason}");
            assert_eq!(error, ToolError::invalid_arguments(message));
        }
    }

    #[tokio::test]
    async fn raw_registry_dispatch_cannot_delegate_and_there_is_no_automatic_binding_on_resume() {
        let mut tools = Arc::new(ToolRegistry::new());
        let mut preamble = Preamble::default();
        preamble
            .system
            .push(verona_provider::request::SystemBlock::new(
                DeferredTools::INDEX_SOURCE,
                DeferredTools::INDEX,
            ));
        install(&preamble, &DeferredTools::default(), &mut tools).unwrap();
        assert!(tools.is_empty());
        declare(&mut preamble, &tools);
        install(&preamble, &DeferredTools::default(), &mut tools).unwrap();
        let result = tools
            .call(
                BuiltinTool::CallTool.name(),
                &ToolContext::new(test_operation_id(1)),
                json!({"name":"tool_search","arguments":{}}),
            )
            .await;
        assert!(result.is_error);
        assert!(install(&preamble, &DeferredTools::default(), &mut tools).is_err());
    }
}
