//! Client tool bindings scoped to one session, never to sibling or child sessions (#296).
use super::{
    ClientCommand, Engine, ErrorInfo, Rejection, Session, SessionHandle, invalid, storage,
};
use crate::{controls::read_object, prepare::RequestPreamble};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use verona_provider::request::{PreambleSource, ToolDefinition};
use verona_tools::{
    registry::{ToolOrigin, ToolRegistry},
    source::{MCP_INLINE_LIMIT, SourceTrust, ToolSource},
};
use verona_types::{ToolName, ToolNamespace};

/// The MCP tools that a client adds to one session.
#[derive(Debug)]
pub(super) struct ClientTools {
    /// The tools of the engine and of the client.
    pub(super) tools: Arc<ToolRegistry>,
    /// The client's servers.
    origins: Vec<ToolOrigin>,
}

impl ClientTools {
    /// Adds the client's tools to the preamble of the host, which can depend on
    /// the model of the session (#1329).
    pub(super) fn declare(&self, preamble: &mut RequestPreamble) {
        let mut deferred = BTreeSet::new();
        for origin in &self.origins {
            for (index, entry) in self
                .tools
                .iter()
                .filter(|entry| entry.origin() == origin)
                .enumerate()
            {
                if index >= MCP_INLINE_LIMIT {
                    deferred.insert(entry.name().to_owned());
                    continue;
                }
                let tool = entry.definition();
                if let Some(id) = tool.mcp_description_id {
                    preamble.mcp_descriptions.insert(tool.name.to_string(), id);
                }
                preamble.base.tools.push(ToolDefinition::function(
                    PreambleSource::ClientTool(tool.name.as_str()),
                    tool.name.clone(),
                    tool.description.clone(),
                    tool.input_schema.clone(),
                ));
            }
        }
        if !self.origins.is_empty() {
            preamble.defer_client_tools(&self.tools, deferred);
        }
    }
}

impl Engine {
    /// Whether the host has reserved this MCP namespace, even if its catalogue is empty.
    #[must_use]
    pub fn has_mcp_server(&self, server: &ToolNamespace) -> bool {
        let origin = ToolOrigin::mcp(server.clone());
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
        sources: BTreeMap<ToolNamespace, Arc<dyn ToolSource>>,
    ) -> Result<SessionHandle, Rejection> {
        let mut tools = Arc::clone(&self.builder.setup.tools);
        let registry = Arc::make_mut(&mut tools);
        let mut origins = Vec::new();
        for (name, source) in sources {
            let origin = ToolOrigin::mcp(name);
            #[expect(
                clippy::map_err_ignore,
                reason = "the error can hold text of the server, such as the name of a tool, and the reply goes to the client"
            )]
            registry
                .attach_source(origin.clone(), SourceTrust::Untrusted, source)
                .await
                .map_err(|_| {
                    Rejection::new(
                        command.id.clone(),
                        command.command.session(),
                        invalid("could not register client MCP tools"),
                    )
                })?;
            origins.push(origin);
        }
        self.open_with(command, Some(ClientTools { tools, origins }))
            .await
    }
}

// Check before recovery appends anything. A client cannot add an unadvertised
// implementation or replace a configured tool when resuming a frozen epoch.
pub(super) fn validate_epoch(
    session: &Session,
    client: Option<&ClientTools>,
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
    let mut preamble = RequestPreamble::default();
    if let Some(client) = client {
        client.declare(&mut preamble);
    }
    let supplied = preamble.base.tools.iter().filter(is_client);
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
    if let Some(client) = client {
        if supplied.clone().any(|tool| {
            let name = tool.spec.name();
            recorded.mcp_description_id(name) != preamble.mcp_description_id(name)
        }) {
            return Err(invalid(
                "client MCP descriptions must match the saved session",
            ));
        }
        let servers: BTreeSet<_> = supplied
            .filter_map(|tool| client.tools.get(tool.spec.name()))
            .filter_map(|entry| match entry.origin() {
                ToolOrigin::Mcp { server } => Some(server.as_str()),
                ToolOrigin::Builtin | ToolOrigin::Extension { .. } => None,
            })
            .collect();
        // Check every saved name with this prefix, including an old local
        // spelling the current registry would reject.
        let belongs = |tool: &&verona_tools::tool::ToolDefinition| {
            matches!(
                ToolName::split_mcp(tool.name.as_str()),
                Some((server, Some(_))) if servers.contains(server)
            )
        };
        if !recorded
            .deferred_tools()
            .definitions()
            .iter()
            .filter(belongs)
            .eq(preamble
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
