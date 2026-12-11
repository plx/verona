//! Project-specific journal reads and terminal outcomes for the ACP launcher (#287).
use super::{Engine, ErrorInfo, ErrorKind, Host, SessionHandle, Subscribe, Subscription};
use async_trait::async_trait;
use verona_acp::{Position, SessionHost, StopReason};
use verona_core::r#loop::LoopStop;
use verona_provider::event::StopReason as ProviderStop;

#[async_trait]
impl SessionHost for Host {
    fn position(&self, session: &SessionHandle) -> Result<Position, ErrorInfo> {
        let state = session
            .reader()
            .state()
            .map_err(|err| ErrorInfo::new(ErrorKind::Storage, err.to_string()))?;
        Ok(Position {
            after: state.applied_through_seq.unwrap_or_default(),
            revision: state.head_revision_id,
        })
    }
    fn history(&self, request: Subscribe) -> Result<Subscription<SessionHandle>, ErrorInfo> {
        Engine::replay(&self.project, request)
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
