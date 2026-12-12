//! Client tool bindings scoped to one session, never to sibling or child sessions (#296).
use super::{
    ClientCommand, Engine, ErrorInfo, LoopSetup, Rejection, Session, SessionHandle, invalid,
    storage,
};
use crate::{controls::read_object, prepare::RequestPreamble};
use std::{collections::BTreeMap, sync::Arc};
use verona_provider::request::ToolDefinition;
use verona_tools::{
    registry::ToolOrigin,
    source::{SourceTrust, ToolSource},
};

const SOURCE: &str = "preamble:client-tool:";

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
            for entry in tools.iter().filter(|entry| *entry.origin() == origin) {
                let tool = entry.definition();
                setup.preamble.base.tools.push(ToolDefinition::function(
                    format!("{SOURCE}{}", tool.name),
                    tool.name.clone(),
                    tool.description.clone(),
                    tool.input_schema.clone(),
                ));
            }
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
    let supplied = client
        .into_iter()
        .flat_map(|setup| &setup.preamble.base.tools);
    let is_client = |tool: &&ToolDefinition| tool.source.as_str().starts_with(SOURCE);
    if !recorded
        .base
        .tools
        .iter()
        .filter(is_client)
        .eq(supplied.filter(is_client))
    {
        return Err(invalid("client MCP tools must match the saved session"));
    }
    Ok(())
}
