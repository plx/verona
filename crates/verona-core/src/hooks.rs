//! Journal-backed host lifecycle hooks on the ordinary agent loop (#261).

mod events;
mod runner;

use std::{borrow::Cow, collections::BTreeMap, sync::Arc};

use verona_content::block::ToolCallBlock;
use verona_hooks::{Event, Point, Registry, Stop};
use verona_model::{
    apply::Payload,
    id::{InvocationId, Seq},
    refs::{ActorRef, EventRef},
    session::{SealReason, SessionSealed},
};

use crate::{
    r#loop::{AgentLoop, LoopError, LoopStop},
    session::EventDraft,
};

#[derive(Debug)]
pub(crate) struct Hooks {
    fresh: bool,
    registry: Option<Arc<Registry>>,
    cursor: Seq,
}

impl Hooks {
    pub(crate) const fn new(fresh: bool) -> Self {
        Self {
            fresh,
            registry: None,
            cursor: Seq::ZERO,
        }
    }

    fn observes(&self, point: Point) -> bool {
        self.registry
            .as_ref()
            .is_some_and(|r| r.matching(point).next().is_some())
    }
}

impl AgentLoop {
    /// Install host-provided hooks once, before submitting the first input.
    /// Each new session emits a start event. Attaching to an existing epoch
    /// observes only future activity. Replaying a journal runs no handlers.
    ///
    /// # Errors
    /// Fails on repeated installation, a sealed session or a journal error.
    pub async fn install_hooks(&mut self, registry: Registry) -> Result<(), LoopError> {
        if self.hooks.registry.is_some() || self.session.state().session.is_sealed() {
            return Err(LoopError::HookLifecycle(
                "hooks already installed or session sealed",
            ));
        }
        self.hooks.cursor = self.session.head();
        self.hooks.registry = Some(Arc::new(registry));
        if self.hooks.fresh {
            let source = self.session.state().session.created_by;
            self.notify(source, &mut Event::SessionStart).await?;
        }
        Ok(())
    }

    /// Orderly, terminal end of the session. Unlike a turn stop or dropping
    /// a client, this runs end handlers and then seals the journal. Repeating
    /// it on a sealed session has no effect. A failed handler is recorded and
    /// cannot veto termination.
    ///
    /// # Errors
    /// Rejects active invocations or outstanding operations and fails if the journal cannot record
    /// the lifecycle or the final seal.
    pub async fn end_session(&mut self) -> Result<(), LoopError> {
        if self.session.state().session.is_sealed() {
            return Ok(());
        }
        if self
            .session
            .state()
            .invocations
            .records()
            .any(|i| crate::r#loop::is_active(i.status))
        {
            return Err(LoopError::HookLifecycle("an invocation is still active"));
        }
        if self
            .session
            .state()
            .operations
            .outstanding()
            .next()
            .is_some()
        {
            return Err(LoopError::HookLifecycle("operations remain outstanding"));
        }
        self.observe_hook_events().await?;
        self.notify(None, &mut Event::SessionEnd).await?;
        self.session.commit(vec![EventDraft::new(
            self.session.next_id(),
            ActorRef::Harness,
            Payload::SessionSealed(SessionSealed {
                reason: SealReason::Ended,
                continued_as: None,
            }),
        )])?;
        Ok(())
    }

    pub(crate) async fn observe_stop(&mut self, stop: &LoopStop) -> Result<(), LoopError> {
        self.observe_hook_events().await?;
        let reason = match stop {
            LoopStop::EndTurn => Stop::EndTurn,
            LoopStop::Stopped(_) => Stop::Provider,
            LoopStop::Interrupted => Stop::Interrupted,
            LoopStop::IterationLimit => Stop::IterationLimit,
            LoopStop::BudgetLimit(_) => Stop::BudgetLimit,
        };
        self.notify(None, &mut Event::Stop { reason }).await?;
        Ok(())
    }

    pub(crate) async fn before_tool_hooks(
        &mut self,
        calls: &mut Cow<'_, [ToolCallBlock]>,
        invocation_id: InvocationId,
        cause: EventRef,
        refusals: &mut BTreeMap<usize, String>,
    ) -> Result<(), LoopError> {
        if !self.hooks.observes(Point::BeforeTool) {
            return Ok(());
        }
        for i in 0..calls.len() {
            if self.steering.interrupted() {
                break;
            }
            let mut event = Event::BeforeTool {
                invocation_id,
                call: calls[i].clone(),
            };
            if let Some(reason) = self.notify(Some(cause), &mut event).await? {
                refusals.entry(i).or_insert(reason);
            }
            if let Event::BeforeTool { call, .. } = event
                && call.arguments != calls[i].arguments
            {
                calls.to_mut()[i].arguments = call.arguments;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
