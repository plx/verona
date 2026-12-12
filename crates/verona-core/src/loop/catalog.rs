//! Capture MCP observations independently of the frozen tool dispatch table (#232).

use super::{
    ActorRef, AgentLoop, Arc, EventDraft, LoopSetup, Payload, Session, SessionError, ToolRegistry,
};
use std::collections::BTreeSet;
use verona_model::event::SnapshotRecorded;
use verona_tools::{registry::ToolOrigin, source::SourceUpdate};

pub(super) fn record<'a>(
    session: &mut Session,
    tools: &ToolRegistry,
    origins: impl IntoIterator<Item = &'a ToolOrigin>,
) -> Result<(), SessionError> {
    let mut updates = Vec::new();
    for origin in origins {
        let ToolOrigin::Mcp { server } = origin else {
            continue;
        };
        let Some(snapshot) = tools.source_snapshot(origin) else {
            continue;
        };
        let source = format!("mcp:{server}");
        let snapshot_ref = session.put_json(snapshot)?;
        let previous_ref = session.state().snapshots.get(&source).copied();
        if previous_ref != Some(snapshot_ref) {
            updates.push(EventDraft::new(
                session.next_id(),
                ActorRef::Harness,
                Payload::SnapshotRecorded(SnapshotRecorded {
                    source,
                    snapshot_ref,
                    previous_ref,
                }),
            ));
        }
    }
    if !updates.is_empty() {
        session.commit(updates)?;
    }
    Ok(())
}

// A fresh connection on resume can offer additional names. A model guessing
// such a name must not gain access to an undeclared implementation.
pub(super) fn restrict_to_epoch(setup: &mut LoopSetup) {
    let frozen: BTreeSet<_> = setup
        .preamble
        .base
        .tools
        .iter()
        .map(|t| t.spec.name())
        .chain(
            setup
                .preamble
                .deferred_tools()
                .definitions()
                .iter()
                .map(|t| t.name.as_str()),
        )
        .collect();
    let unavailable: Vec<_> = setup
        .tools
        .iter()
        .filter(|tool| {
            matches!(tool.origin(), ToolOrigin::Mcp { .. }) && !frozen.contains(tool.name())
        })
        .map(|tool| tool.name().to_owned())
        .collect();
    for name in unavailable {
        Arc::make_mut(&mut setup.tools).unregister(&name);
    }
}

impl AgentLoop {
    // Dispatch stays bound to the epoch. A refreshed observation can revoke
    // use of an old load, but can never grant a newly discovered name.
    pub(crate) fn still_offered(&self, tool: &verona_tools::tool::ToolDefinition) -> bool {
        self.catalogs
            .get(&tool.name)
            .is_some_and(|entry| entry.definition() == tool)
    }

    pub(super) async fn refresh_catalogs(&mut self) -> Result<(), SessionError> {
        let pending: Vec<_> = self
            .catalogs
            .pending_snapshots()
            .filter(|origin| matches!(origin, ToolOrigin::Mcp { .. }))
            .cloned()
            .collect();
        if pending.is_empty() {
            return Ok(());
        }
        // Stage the observation independently of both the epoch and the
        // observer. A failed journal commit must not consume notifications.
        let mut tools = (*self.catalogs).clone();
        let mut refreshed = Vec::new();
        for origin in pending {
            let Some(result) = self
                .steering
                .wait(&mut self.session, None, tools.refresh_source(&origin))
                .await
            else {
                break;
            };
            // A failed refresh leaves the previous snapshot intact and dirty
            // for the next pass. Never fabricate an empty inventory on error.
            if matches!(result, Ok(SourceUpdate::Refreshed)) {
                refreshed.push(origin);
            }
        }
        record(&mut self.session, &tools, &refreshed)?;
        self.catalogs = Arc::new(tools);
        Ok(())
    }
}
