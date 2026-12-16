//! Client tool bindings scoped to one session, never to sibling or child sessions (#296).
use super::{
    ClientCommand, Engine, ErrorInfo, LoopSetup, Rejection, Session, SessionHandle, invalid,
    storage,
};
use crate::{controls::read_object, prepare::RequestPreamble};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use verona_provider::request::{PreambleSource, ToolDefinition};
use verona_tools::{
    registry::ToolOrigin,
    source::{MCP_INLINE_LIMIT, SourceTrust, ToolSource},
};

impl Engine {
    /// Whether the host has reserved this MCP namespace, even if its catalogue is empty.
    #[must_use]
    pub fn has_mcp_server(&self, server: &str) -> bool {
        let origin = ToolOrigin::mcp(server);
        self.builder
            .setup
            .tools
            .source_origins()
            .any(|entry| *entry == origin)
    }

    /// Open one session with additional, untrusted MCP sources from an editor.
    /// The host approves endpoints before connecting. Only tool definitions
    /// enter the epoch, never the server launch configuration.
    ///
    /// # Errors
    /// Rejects failed or conflicting catalogues, changes to a frozen client
    /// tool set, or an error opening the underlying session.
    pub async fn open_with_client_mcp(
        &self,
        command: ClientCommand,
        sources: BTreeMap<String, Arc<dyn ToolSource>>,
    ) -> Result<SessionHandle, Rejection> {
        let mut setup = self.builder.setup.clone();
        let tools = Arc::make_mut(&mut setup.tools);
        let has_client_sources = !sources.is_empty();
        let mut deferred = BTreeSet::new();
        for (name, source) in sources {
            let origin = ToolOrigin::mcp(name);
            tools
                .attach_source(origin.clone(), SourceTrust::Untrusted, source)
                .await
                .map_err(|_| {
                    Rejection::new(
                        command.id.clone(),
                        command.command.session(),
                        invalid("could not register client MCP tools"),
                    )
                })?;
            for (index, entry) in tools
                .iter()
                .filter(|entry| *entry.origin() == origin)
                .enumerate()
            {
                if index >= MCP_INLINE_LIMIT {
                    deferred.insert(entry.name().to_owned());
                    continue;
                }
                let tool = entry.definition();
                if let Some(id) = &tool.mcp_description_id {
                    setup
                        .preamble
                        .mcp_descriptions
                        .insert(tool.name.clone(), id.clone());
                }
                setup.preamble.base.tools.push(ToolDefinition::function(
                    PreambleSource::ClientTool(&tool.name),
                    tool.name.clone(),
                    tool.description.clone(),
                    tool.input_schema.clone(),
                ));
            }
        }
        if has_client_sources {
            setup.preamble.defer_client_tools(tools, deferred);
        }
        self.open_inner(&command, Some(setup))
            .map_err(|error| Rejection::new(command.id, command.command.session(), error))
    }
}

// Check before recovery appends anything. A client cannot add an unadvertised
// implementation or replace a configured tool when resuming a frozen epoch.
pub(super) fn validate_epoch(
    session: &Session,
    client: Option<&LoopSetup>,
) -> Result<(), ErrorInfo> {
    let Some(epoch) = session.epoch() else {
        return Ok(());
    };
    let recorded = read_object::<RequestPreamble>(session, epoch.preamble_ref).map_err(storage)?;
    let is_client = |tool: &&ToolDefinition| {
        matches!(
            tool.source.as_preamble(),
            Some(PreambleSource::ClientTool(_))
        )
    };
    let supplied = client
        .into_iter()
        .flat_map(|setup| &setup.preamble.base.tools)
        .filter(is_client);
    if !recorded
        .base
        .tools
        .iter()
        .filter(is_client)
        .eq(supplied.clone())
    {
        return Err(invalid("client MCP tools must match the saved session"));
    }
    // Every source with deferred tools has an inline prefix. Check the
    // remaining definitions under those same namespaces, including removals.
    if let Some(setup) = client {
        if supplied.clone().any(|tool| {
            let name = tool.spec.name();
            recorded.mcp_description_id(name) != setup.preamble.mcp_description_id(name)
        }) {
            return Err(invalid(
                "client MCP descriptions must match the saved session",
            ));
        }
        let origins: BTreeSet<_> = supplied
            .filter_map(|tool| setup.tools.get(tool.spec.name()))
            .map(|entry| entry.origin().prefix())
            .collect();
        let belongs = |tool: &&verona_tools::tool::ToolDefinition| {
            origins.iter().any(|prefix| tool.name.starts_with(prefix))
        };
        if !recorded
            .deferred_tools()
            .definitions()
            .iter()
            .filter(belongs)
            .eq(setup
                .preamble
                .deferred_tools()
                .definitions()
                .iter()
                .filter(belongs))
        {
            return Err(invalid("client MCP tools must match the saved session"));
        }
    }
    Ok(())
}
