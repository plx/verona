//! Project-specific journal reads and terminal outcomes for the ACP launcher (#287, #701, #793).
use super::{Engine, ErrorInfo, ErrorKind, Host, SessionHandle, Subscribe, Subscription};
use async_trait::async_trait;
use std::{path::Path, time::Duration};
use verona_acp::{McpServers, Position, SessionHost, StopReason};
use verona_core::{
    api::{ApiError, SessionReader},
    r#loop::LoopStop,
};
use verona_credentials::{environment::SecretEnvironment, resolve::CredentialsConfig};
use verona_model::{
    id::{InvocationId, Seq},
    pressure::PressureTier,
    refs::SourceRef,
    state::SessionState,
};
use verona_provider::event::StopReason as ProviderStop;

impl Host {
    fn client_mcp_environment(
        &self,
        cwd: &Path,
        servers: &McpServers,
    ) -> anyhow::Result<SecretEnvironment> {
        let layout = super::StorageLayout::from_env()?;
        let (config, host) = crate::settings::load(cwd, &layout, &self.args.config)?;
        anyhow::ensure!(
            config.workspace_trusted(),
            "client MCP servers require checkout approval with verona trust"
        );
        let allowed = config.execution_settings()?;
        let configured = allowed
            .values()
            .get("mcp")
            .and_then(|mcp| mcp.get("servers"));
        anyhow::ensure!(
            !servers
                .names()
                .any(|name| configured.is_some_and(|entries| entries.get(name).is_some())),
            "client MCP server conflicts with Verona configuration"
        );
        let credentials = host
            .section::<CredentialsConfig>("credentials")
            .map_err(|_| anyhow::anyhow!("invalid host credential settings"))?
            .unwrap_or_default();
        Ok(SecretEnvironment::from_config(&credentials))
    }
}

#[async_trait]
impl SessionHost for Host {
    async fn open_with_mcp(
        &self,
        command: super::ClientCommand,
        cwd: &Path,
        servers: &McpServers,
    ) -> Result<SessionHandle, ErrorInfo> {
        const DEADLINE: Duration = Duration::from_secs(30);
        let secrets = self
            .client_mcp_environment(cwd, servers)
            .map_err(|e| ErrorInfo::new(ErrorKind::InvalidCommand, e.to_string()))?;
        let engine = self.engine().await?;
        if servers.names().any(|name| engine.has_mcp_server(name)) {
            return Err(ErrorInfo::new(
                ErrorKind::InvalidCommand,
                "client MCP server conflicts with a configured server",
            ));
        }
        tokio::time::timeout(DEADLINE, async {
            let sources = servers.connect(cwd, &secrets, DEADLINE).await?;
            engine
                .open_with_client_mcp(command, sources)
                .await
                .map_err(|r| r.error)
        })
        .await
        .map_err(|_| ErrorInfo::new(ErrorKind::Internal, "client MCP startup timed out"))?
    }

    async fn position(&self, session: &SessionHandle) -> Result<Position, ErrorInfo> {
        let state = read_state(session, SessionReader::state).await?;
        Ok(Position {
            after: state.applied_through_seq.unwrap_or_default(),
            revision: state.head_revision_id,
        })
    }
    fn history(&self, request: Subscribe) -> Result<Subscription<SessionHandle>, ErrorInfo> {
        Engine::replay(&self.project, request)
    }

    async fn internal_output(
        &self,
        session: &SessionHandle,
        through: Seq,
        invocation: InvocationId,
        role: &str,
    ) -> Result<bool, ErrorInfo> {
        if role != verona_context::compaction::ROLE {
            return Ok(false);
        }
        // A user can select this role for ordinary conversation too. Only
        // the handoff request cites the hard measurement for its revision.
        // Use the start frontier even if the writer has since rebuilt it.
        let state = read_state(session, move |reader| reader.state_at(through)).await?;
        let record = state
            .invocations
            .get(invocation)
            .ok_or_else(|| ErrorInfo::new(ErrorKind::Storage, "missing prepared invocation"))?;
        Ok(state.pressure.is_some_and(|p| {
            p.tier == PressureTier::Hard && p.revision_id == record.input.context_revision_id
        }) && state.pressure_event.is_some_and(|event| {
            record
                .input
                .included_source_refs
                .contains(&SourceRef::Event { event })
        }))
    }

    async fn accept_prompt(
        &self,
        session: &SessionHandle,
        parts: Vec<verona_protocol::command::InputPart>,
        cancelled: tokio::sync::watch::Receiver<bool>,
    ) -> Result<bool, ErrorInfo> {
        session.send_interruptible_prompt(parts, cancelled).await
    }
    async fn wait_turn(&self, session: &SessionHandle) -> Result<StopReason, ErrorInfo> {
        let outcome = session
            .wait_idle()
            .await?
            .ok_or_else(|| ErrorInfo::new(ErrorKind::InvalidCommand, "no prompt turn is active"))?;
        Ok(match outcome.stop {
            LoopStop::EndTurn => StopReason::EndTurn,
            LoopStop::Interrupted => StopReason::Cancelled,
            LoopStop::IterationLimit | LoopStop::BudgetLimit(_) => StopReason::MaxTurnRequests,
            LoopStop::Stopped(
                ProviderStop::MaxOutputTokens | ProviderStop::ContextWindowExceeded,
            ) => StopReason::MaxTokens,
            LoopStop::Stopped(ProviderStop::Refusal { .. } | ProviderStop::ContentFilter) => {
                StopReason::Refusal
            }
            LoopStop::Stopped(ProviderStop::StopSequence { .. } | ProviderStop::EndTurn) => {
                StopReason::EndTurn
            }
            LoopStop::Stopped(other) => {
                return Err(ErrorInfo::new(
                    ErrorKind::Provider,
                    format!("provider stopped the turn: {other:?}"),
                ));
            }
        })
    }
}

/// Reduces the session's journal on a blocking thread. A long session takes
/// a while, and the ACP connection's tasks share the runtime's workers.
async fn read_state(
    session: &SessionHandle,
    read: impl FnOnce(&SessionReader) -> Result<SessionState, ApiError> + Send + 'static,
) -> Result<SessionState, ErrorInfo> {
    let reader = session.reader();
    match tokio::task::spawn_blocking(move || read(&reader)).await {
        Ok(state) => state.map_err(|err| ErrorInfo::new(ErrorKind::Storage, err.to_string())),
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(error) => Err(ErrorInfo::new(ErrorKind::Internal, error.to_string())),
        },
    }
}
