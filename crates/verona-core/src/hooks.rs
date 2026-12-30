//! Journal-backed host lifecycle hooks on the ordinary agent loop (#261).

mod events;
mod failure;
mod runner;

use std::{borrow::Cow, collections::BTreeMap, sync::Arc};

use failure::Failures;
use runner::Directive;
use verona_content::block::ToolCallBlock;
use verona_hooks::{Event, HandlerName, Point, Registry, Stop};
use verona_model::{
    apply::Payload,
    id::{InvocationId, OperationId, Seq},
    operation::{OperationSettled, OperationState},
    refs::{ActorRef, EventRef},
    session::{SealReason, SessionSealed},
};

use crate::{
    r#loop::{AgentLoop, LoopError, LoopStop},
    session::EventDraft,
};

const HOOK_ACTOR_PREFIX: &str = "hook:";

fn hook_actor(handler: &HandlerName) -> ActorRef {
    ActorRef::External {
        name: format!("{HOOK_ACTOR_PREFIX}{handler}"),
    }
}

fn actor_handler(actor: &ActorRef) -> Option<HandlerName> {
    let ActorRef::External { name } = actor else {
        return None;
    };
    // External names are open. A blank suffix cannot name a registration.
    HandlerName::new(name.strip_prefix(HOOK_ACTOR_PREFIX)?).ok()
}

#[derive(Debug)]
pub(crate) struct Hooks {
    fresh: bool,
    registry: Option<Arc<Registry>>,
    cursor: Seq,
    failures: Failures,
}

/// Only tentative turn endings can resume. Keep the allowance within
/// one run, including any tool calls and output repairs it performs.
#[derive(Default)]
pub(crate) struct Stops {
    forced: u32,
    delivered: bool,
}

impl Hooks {
    pub(crate) fn new(fresh: bool) -> Self {
        Self {
            fresh,
            registry: None,
            cursor: Seq::ZERO,
            failures: Failures::default(),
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
        self.stage_hooks(registry)?;
        self.activate_hooks().await
    }

    // Stage before the engine can accept its first message. Wait until the
    // new session's journal is attached before executing any handler.
    pub(crate) fn stage_hooks(&mut self, registry: Registry) -> Result<(), LoopError> {
        if self.hooks.registry.is_some() || self.session.state().session.is_sealed() {
            return Err(LoopError::HookLifecycle(
                "hooks already installed or session sealed",
            ));
        }
        self.hooks.cursor = self.session.head();
        self.hooks.registry = Some(Arc::new(registry));
        Ok(())
    }

    async fn activate_hooks(&mut self) -> Result<(), LoopError> {
        if self.hooks.fresh && self.hooks.registry.is_some() {
            self.hooks.fresh = false;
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
    /// the lifecycle or the final seal. If a previous end future was dropped,
    /// verify the reported effect before calling [`Self::reconcile_end_handler`].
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
        self.require_settled_operations()?;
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

    fn require_settled_operations(&mut self) -> Result<(), LoopError> {
        let Some(op) = self.session.state().operations.outstanding().next() else {
            return Ok(());
        };
        let operation_id = op.id;
        if let Some(handler) = self.end_handlers()?.remove(&operation_id)
            && matches!(
                op.state,
                OperationState::Running
                    | OperationState::CancellationRequested
                    | OperationState::Unknown
            )
        {
            if let Some(draft) = crate::recovery::operation_outcome(&self.session, op)? {
                self.session.commit(vec![draft])?;
            }
            return Err(LoopError::InterruptedEndHandler {
                operation_id,
                handler,
            });
        }
        Err(LoopError::HookLifecycle("operations remain outstanding"))
    }

    /// Record the verified outcome of an interrupted session-end handler.
    /// Then retry [`Self::end_session`] to finish any remaining handlers.
    /// Never infer a failure or cancellation from a dropped future alone.
    ///
    /// # Errors
    /// Rejects other operations, non-terminal outcomes and repeated settlement.
    /// Fails if the journal cannot be read or the outcome cannot be recorded.
    pub fn reconcile_end_handler(
        &mut self,
        operation_id: OperationId,
        verified: OperationState,
    ) -> Result<(), LoopError> {
        if !self
            .session
            .state()
            .operations
            .get(operation_id)
            .is_some_and(|op| op.state == OperationState::Unknown)
            || !self.end_handlers()?.contains_key(&operation_id)
        {
            return Err(LoopError::HookLifecycle(
                "expected an interrupted end handler",
            ));
        }
        let settled = OperationSettled {
            operation_id,
            result_ref: None,
        };
        let payload = match verified {
            OperationState::Completed => Payload::OperationCompleted(settled),
            OperationState::Failed => Payload::OperationFailed(settled),
            OperationState::Cancelled => Payload::OperationCancelled(settled),
            _ => {
                return Err(LoopError::HookLifecycle(
                    "the end handler outcome must be settled",
                ));
            }
        };
        self.session.commit(vec![EventDraft::new(
            self.session.next_id(),
            ActorRef::Harness,
            payload,
        )])?;
        Ok(())
    }

    pub(crate) async fn observe_stop(
        &mut self,
        stops: &mut Stops,
        stop: &LoopStop,
        source: Option<EventRef>,
        invocations_left: usize,
    ) -> Result<bool, LoopError> {
        if stops.delivered || !self.hooks.observes(Point::Stop) {
            return Ok(false);
        }
        let reason = match stop {
            LoopStop::EndTurn => Stop::EndTurn,
            LoopStop::Stopped(_) => Stop::Provider,
            LoopStop::Interrupted => Stop::Interrupted,
            LoopStop::IterationLimit => Stop::IterationLimit,
            LoopStop::BudgetLimit(_) => Stop::BudgetLimit,
        };
        let remaining = self.hooks.registry.as_ref().map_or(0, |registry| {
            registry.remaining_continuations(stops.forced, invocations_left)
        });
        let mut event = Event::Stop {
            reason,
            continuations: stops.forced,
            remaining,
        };
        let before = self.session.head();
        // A cancelled stop check must not run again after steering retires.
        stops.delivered = true;
        let directive = self.notify(source, &mut event).await?;
        if self.steering.interrupted() {
            return Ok(false);
        }
        if matches!(directive, Directive::ContinueTurn) {
            stops.forced += 1;
        } else if invocations_left == 0
            || !self.session.state().inbox.pending().any(|message| {
                message.received_seq > before && message.received.from == ActorRef::User
            })
        {
            return Ok(false);
        }
        // A user message received during the check can also restart the
        // loop. Ordinary AddContext replies alone still wait for a new run.
        stops.delivered = false;
        Ok(true)
    }

    /// Returns the calls whose arguments a hook replaced, each with the last
    /// hook that changed them.
    pub(crate) async fn before_tool_hooks(
        &mut self,
        calls: &mut Cow<'_, [ToolCallBlock]>,
        invocation_id: InvocationId,
        cause: EventRef,
        eligible: impl Fn(usize) -> bool,
        refusals: &mut BTreeMap<usize, String>,
    ) -> Result<BTreeMap<usize, HandlerName>, LoopError> {
        let mut edited = BTreeMap::new();
        if !self.hooks.observes(Point::BeforeTool) {
            return Ok(edited);
        }
        for i in 0..calls.len() {
            if self.steering.interrupted() {
                break;
            }
            if !eligible(i) {
                continue;
            }
            let mut event = Event::BeforeTool {
                invocation_id,
                call: calls[i].clone(),
            };
            let mut editor = None;
            if let Directive::Refuse(reason) = self
                .notify_editing(Some(cause), &mut event, &mut editor)
                .await?
            {
                refusals.entry(i).or_insert(reason);
            }
            if let Event::BeforeTool { call, .. } = event
                && call.arguments != calls[i].arguments
            {
                calls.to_mut()[i].arguments = call.arguments;
                edited.extend(editor.map(|hook| (i, hook)));
            }
        }
        Ok(edited)
    }
}

#[cfg(test)]
mod tests;
