//! Observe only events committed since host registration, never replay (#261).

use std::collections::BTreeSet;
use verona_hooks::{Event, Point, Request};
use verona_model::{
    apply::{AnyEvent, Payload},
    event::{EventKind, JournalEvent},
    id::{ObjectRef, OperationId, Seq},
    operation::OperationState,
    refs::ActorRef,
};

use crate::{
    controls::read_object,
    r#loop::{AgentLoop, LoopError},
    session::SessionError,
};

impl AgentLoop {
    /// A host may reconnect after recording a handler's outcome but before
    /// committing the terminal seal. Do not repeat a completed end handler.
    pub(super) fn previous_end_handlers(&self) -> Result<BTreeSet<String>, LoopError> {
        let mut previous = BTreeSet::new();
        if !self.hooks.observes(Point::SessionEnd) {
            return Ok(previous);
        }
        let rows = self
            .session
            .env()
            .journal
            .read_events(&self.session.id(), Seq::ZERO)
            .map_err(SessionError::Journal)?;
        for row in rows {
            if row.seq > self.session.head()
                || row.kind != EventKind::OperationRequested
                || !matches!(&row.actor, ActorRef::External { name } if name.starts_with("hook:"))
            {
                continue;
            }
            let seq = row.seq;
            let event =
                AnyEvent::from_raw(row).map_err(|source| SessionError::Decode { seq, source })?;
            if let JournalEvent::Known(envelope) = event
                && let Payload::OperationRequested(op) = envelope.data
                && self
                    .session
                    .state()
                    .operations
                    .get(op.id)
                    .is_some_and(|op| op.state.is_settled())
            {
                let request: Request = read_object(&self.session, op.request_ref)?;
                if request.event == Event::SessionEnd {
                    previous.insert(request.handler);
                }
            }
        }
        Ok(previous)
    }

    /// Drain a fixed journal prefix. Handler operations cannot recursively
    /// invoke hooks, and handler context has an external, non-user actor.
    pub(crate) async fn observe_hook_events(&mut self) -> Result<(), LoopError> {
        if self.hooks.registry.is_none() || self.hooks.cursor == self.session.head() {
            return Ok(());
        }
        let through = self.session.head();
        let rows = self
            .session
            .env()
            .journal
            .read_events(&self.session.id(), self.hooks.cursor)
            .map_err(SessionError::Journal)?;
        for row in rows.into_iter().take_while(|row| row.seq <= through) {
            let seq = row.seq;
            let event =
                AnyEvent::from_raw(row).map_err(|source| SessionError::Decode { seq, source })?;
            if let JournalEvent::Known(envelope) = event {
                let source = Some(self.session.event_ref(envelope.id));
                for mut event in self.observations(envelope.data)? {
                    self.notify(source, &mut event).await?;
                }
            }
            self.hooks.cursor = seq;
        }
        Ok(())
    }

    fn observations(&self, data: Payload) -> Result<Vec<Event>, LoopError> {
        let mut events = Vec::new();
        match data {
            Payload::MessageReceived(message)
                if message.from == ActorRef::User && self.hooks.observes(Point::UserMessage) =>
            {
                events.push(Event::UserMessage {
                    message_id: message.message_id,
                    item: read_object(&self.session, message.content_ref)?,
                });
            }
            Payload::ContextTransitionCommitted(transition) => {
                // A single unwind can close several nested attempts and a
                // retry can open a new attempt in that same transition.
                if self.hooks.observes(Point::ScopeClose) {
                    for closed in transition.closed {
                        let attempt = self
                            .session
                            .state()
                            .attempts
                            .get(closed.attempt_id)
                            .ok_or(LoopError::HookLifecycle("missing closed attempt"))?;
                        events.push(Event::ScopeClose {
                            scope_id: attempt.scope_id,
                            attempt_id: attempt.id,
                        });
                    }
                }
                if self.hooks.observes(Point::ScopeEnter) {
                    events.extend(
                        transition
                            .opened
                            .into_iter()
                            .map(|attempt| Event::ScopeEnter {
                                scope_id: attempt.scope_id,
                                attempt_id: attempt.id,
                            }),
                    );
                }
            }
            Payload::OperationCompleted(settled) => {
                events.extend(self.after_tool(
                    settled.operation_id,
                    OperationState::Completed,
                    settled.result_ref,
                )?);
            }
            Payload::OperationFailed(settled) => {
                events.extend(self.after_tool(
                    settled.operation_id,
                    OperationState::Failed,
                    settled.result_ref,
                )?);
            }
            Payload::OperationCancelled(settled) => {
                events.extend(self.after_tool(
                    settled.operation_id,
                    OperationState::Cancelled,
                    settled.result_ref,
                )?);
            }
            Payload::OperationOutcomeUnknown(unknown) => {
                events.extend(self.after_tool(
                    unknown.operation_id,
                    OperationState::Unknown,
                    None,
                )?);
            }
            _ => {}
        }
        Ok(events)
    }

    fn after_tool(
        &self,
        operation_id: OperationId,
        state: OperationState,
        result_ref: Option<ObjectRef>,
    ) -> Result<Option<Event>, LoopError> {
        if !self.hooks.observes(Point::AfterTool) {
            return Ok(None);
        }
        let Some(op) = self.session.state().operations.get(operation_id) else {
            return Ok(None);
        };
        // Only model calls have an originating invocation. Checks, hooks
        // and client questions are independent host operations.
        let Some(invocation_id) = op.origin_invocation_id else {
            return Ok(None);
        };
        Ok(Some(Event::AfterTool {
            invocation_id,
            operation_id,
            call: read_object(&self.session, op.request_ref)?,
            state,
            result: result_ref
                .map(|id| read_object(&self.session, id))
                .transpose()?,
        }))
    }
}
