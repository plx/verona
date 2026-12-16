//! Project-specific journal reads and terminal outcomes for the ACP launcher (#287, #701).
use super::{Engine, ErrorInfo, ErrorKind, Host, SessionHandle, Subscribe, Subscription};
use async_trait::async_trait;
use std::{path::Path, time::Duration};
use verona_acp::{McpServers, Position, SessionHost, StopReason};
use verona_core::r#loop::LoopStop;
use verona_credentials::{environment::SecretEnvironment, resolve::CredentialsConfig};
use verona_model::{
    id::{InvocationId, Seq},
    pressure::PressureTier,
    refs::SourceRef,
};
use verona_provider::event::StopReason as ProviderStop;
use verona_types::error::ErrorChain;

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
            .map_err(|e| ErrorInfo::new(ErrorKind::InvalidCommand, format!("{e:#}")))?;
        let engine = self.engine()?;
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

    fn position(&self, session: &SessionHandle) -> Result<Position, ErrorInfo> {
        let state = session
            .reader()
            .state()
            .map_err(|err| ErrorInfo::new(ErrorKind::Storage, ErrorChain::new(&err).to_string()))?;
        Ok(Position {
            after: state.applied_through_seq.unwrap_or_default(),
            revision: state.head_revision_id,
        })
    }
    fn history(&self, request: Subscribe) -> Result<Subscription<SessionHandle>, ErrorInfo> {
        Engine::replay(&self.project, request)
    }

    fn internal_output(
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
        let state = session
            .reader()
            .state_at(through)
            .map_err(|err| ErrorInfo::new(ErrorKind::Storage, ErrorChain::new(&err).to_string()))?;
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
