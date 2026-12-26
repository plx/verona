//! Session-bound archive search and retrieval for #272.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use verona_model::{
    id::{ProjectId, SessionId},
    refs::EventRef,
};
use verona_provider::request::{Preamble, PreambleSource, ToolDefinition};
use verona_store::{
    layout::ProjectStore,
    search::{ArchiveHandle, ArchiveQuery},
};
use verona_tools::{
    context::ToolContext,
    meta::ToolMeta,
    registry::{RegistryError, ToolOrigin, ToolRegistry},
    result::{ToolError, ToolResult},
    tool::Tool,
};
use verona_types::BuiltinTool;
use verona_types::error::ErrorChain;

const LOAD_SOURCE: PreambleSource<'static> =
    PreambleSource::Builtin(BuiltinTool::ArchiveLoad.name());
const SEARCH_SOURCE: PreambleSource<'static> =
    PreambleSource::Builtin(BuiltinTool::ArchiveSearch.name());

/// The store, recorded project assignment and session granted by the host.
/// Call arguments cannot widen either tool's access.
#[derive(Clone, Debug)]
pub struct ArchiveTools {
    store: Arc<ProjectStore>,
    project: ProjectId,
    session: SessionId,
}

impl ArchiveTools {
    /// The names of the tools that [`Self::install`] adds.
    pub const NAMES: [&'static str; 2] = [
        BuiltinTool::ArchiveSearch.name(),
        BuiltinTool::ArchiveLoad.name(),
    ];

    /// Binds the tools to the session currently running in this project.
    #[must_use]
    pub fn new(store: Arc<ProjectStore>, project: ProjectId, session: SessionId) -> Self {
        Self {
            store,
            project,
            session,
        }
    }

    /// Advertises the tools for a new epoch. On resume, binds only the built-ins
    /// that were advertised in its frozen preamble.
    ///
    /// # Errors
    ///
    /// Returns a registry error if a declared built-in name is already occupied.
    pub fn install(
        &self,
        preamble: &mut Preamble,
        tools: &mut Arc<ToolRegistry>,
        new_epoch: bool,
    ) -> Result<(), RegistryError> {
        let bindings: [(PreambleSource<'static>, Arc<dyn Tool>); 2] = [
            (SEARCH_SOURCE, Arc::new(Search(self.clone()))),
            (LOAD_SOURCE, Arc::new(Load(self.clone()))),
        ];
        let mut registry = Arc::clone(tools);
        let mut definitions = Vec::new();
        for (source, tool) in bindings {
            match preamble.tools.iter().find(|t| t.spec.name() == tool.name()) {
                Some(t) if t.source.as_preamble() == Some(source) => {}
                None if new_epoch => definitions.push(ToolDefinition::function(
                    source,
                    tool.name(),
                    tool.description(),
                    tool.input_schema(),
                )),
                _ => continue, // An absent frozen tool or a host-owned name.
            }
            Arc::make_mut(&mut registry).register(ToolOrigin::Builtin, tool)?;
        }
        preamble.tools.extend(definitions);
        *tools = registry;
        Ok(())
    }

    /// Extracts the source receipt from a successful built-in load, before
    /// the scheduler applies its output limit or appends a new entry.
    #[must_use]
    pub fn loaded_source(
        &self,
        preamble: &Preamble,
        name: &str,
        result: &ToolResult,
    ) -> Option<EventRef> {
        if name != BuiltinTool::ArchiveLoad.name()
            || result.is_error
            || !preamble.tools.iter().any(|t| {
                t.spec.name() == BuiltinTool::ArchiveLoad.name()
                    && t.source.as_preamble() == Some(LOAD_SOURCE)
            })
        {
            return None;
        }
        let handle: ArchiveHandle =
            serde_json::from_value(result.structured.as_ref()?.get("handle")?.clone()).ok()?;
        (handle.event.session_id == self.session).then_some(handle.event)
    }
}

struct Search(ArchiveTools);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
}

#[async_trait]
impl Tool for Search {
    fn name(&self) -> &'static str {
        BuiltinTool::ArchiveSearch.name()
    }
    fn description(&self) -> &'static str {
        "Search visible archived text in this session, including closed scopes, for a literal phrase. Returns at most ten compact hits with handles for archive_load."
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"query":{"type":"string","minLength":1,"maxLength":512}},
               "required":["query"],"additionalProperties":false})
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled()?;
        let args: SearchArgs = serde_json::from_value(args)
            .map_err(|e| ToolError::invalid_arguments(e.to_string()))?;
        if args.query.trim().is_empty() || args.query.chars().count() > 512 {
            return Err(ToolError::invalid_arguments(
                "query must contain 1 to 512 characters",
            ));
        }
        let archive = self.0.clone();
        let found = tokio::task::spawn_blocking(move || {
            archive.store.search(&ArchiveQuery {
                text: &args.query,
                project: Some(&archive.project),
                session: Some(archive.session),
                scope: None,
                limit: 10,
            })
        })
        .await
        .map_err(|e| ToolError::failed(e.to_string()))?
        .map_err(|e| ToolError::failed(ErrorChain::new(&e).to_string()))?;
        let hits: Vec<_> = found.hits.iter().map(|hit| json!({
            "handle":hit.handle(), "snippet":hit.snippet.chars().take(240).collect::<String>()
        })).collect();
        Ok(ToolResult::new(vec![])
            .with_structured(json!({"hits":hits,"incomplete_events":found.incomplete_events})))
    }
}

struct Load(ArchiveTools);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoadArgs {
    handle: ArchiveHandle,
    #[serde(default)]
    offset: u64,
}

#[async_trait]
impl Tool for Load {
    fn name(&self) -> &'static str {
        BuiltinTool::ArchiveLoad.name()
    }
    fn description(&self) -> &'static str {
        "Load a page of archived text as a fresh tool result linked to its source. Supply a handle from archive_search. Start at offset zero and pass back next_offset to continue."
    }
    fn input_schema(&self) -> Value {
        load_schema()
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled()?;
        let archive = self.0.clone();
        let args = load_args(args)?;
        tokio::task::spawn_blocking(move || {
            let page = archive
                .store
                .archive_page(&archive.project, archive.session, &args.handle, args.offset)
                .map_err(|e| ToolError::failed(ErrorChain::new(&e).to_string()))?
                .ok_or_else(|| {
                    ToolError::invalid_arguments("unknown archive handle in this session")
                })?;
            Ok(ToolResult::new(vec![]).with_structured(json!({"handle":args.handle,"page":page})))
        })
        .await
        .map_err(|e| ToolError::failed(e.to_string()))?
    }
}

/// The input schema of `archive_load`. Tool definitions are frozen into
/// session preambles, so it must not change. It leaves `kind` a plain
/// string: [`load_args`] checks it.
fn load_schema() -> Value {
    let id = json!({"type":"string"});
    json!({"type":"object","properties":{"handle":{"type":"object","properties":{
        "event":{"type":"object","properties":{"session_id":id,"event_id":id},"required":["session_id","event_id"]},
        "kind":{"type":"string"},"record_id":id},"required":["event","kind","record_id"],"additionalProperties":false},
        "offset":{"type":"integer","minimum":0}},"required":["handle"],"additionalProperties":false})
}

/// Reads the model's `archive_load` arguments. A handle whose kind is not an
/// [`ArchiveRecordKind`](verona_store::search::ArchiveRecordKind) fails here,
/// and the message lists the kinds.
fn load_args(args: Value) -> Result<LoadArgs, ToolError> {
    serde_json::from_value(args).map_err(|e| ToolError::invalid_arguments(e.to_string()))
}

#[cfg(test)]
mod tests {
    use verona_store::search::ArchiveRecordKind;

    use super::*;

    fn handle(kind: &str) -> Value {
        json!({
            "event": {
                "session_id": "ses_0000000000000000000000000000000a",
                "event_id": "evt_0000000000000000000000000000000b",
            },
            "kind": kind,
            "record_id": "note_1",
        })
    }

    #[test]
    fn a_handle_names_one_of_the_archive_record_kinds() {
        for kind in ArchiveRecordKind::ALL {
            let args = load_args(json!({"handle": handle(kind.as_str())})).expect("known kind");
            assert_eq!(args.handle.kind, kind);
            assert_eq!(args.offset, 0);
        }

        let err = load_args(json!({"handle": handle("notes"), "offset": 3}))
            .err()
            .expect("unknown kind");
        let ToolError::InvalidArguments { message } = err else {
            panic!("expected invalid arguments, got {err:?}");
        };
        assert!(message.contains("`notes`"), "{message}");
        for kind in ArchiveRecordKind::ALL {
            assert!(message.contains(&format!("`{kind}`")), "{message}");
        }
    }

    #[test]
    fn the_load_schema_is_frozen() {
        assert_eq!(
            load_schema().to_string(),
            r#"{"additionalProperties":false,"properties":{"handle":{"additionalProperties":false,"properties":{"event":{"properties":{"event_id":{"type":"string"},"session_id":{"type":"string"}},"required":["session_id","event_id"],"type":"object"},"kind":{"type":"string"},"record_id":{"type":"string"}},"required":["event","kind","record_id"],"type":"object"},"offset":{"minimum":0,"type":"integer"}},"required":["handle"],"type":"object"}"#
        );
    }
}
