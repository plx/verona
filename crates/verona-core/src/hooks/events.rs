//! Observe only events committed since host registration, never replay (#261).

use serde_json::Value;
use std::collections::BTreeMap;
use verona_hooks::{Event, HandlerName, Point, Request};
use verona_model::{
    apply::{AnyEvent, Payload},
    event::{EventKind, JournalEvent},
    id::{ObjectRef, OperationId, Seq},
    operation::OperationState,
    refs::ActorRef,
};

use crate::{
    controls::{SettingsError, read_object},
    r#loop::{AgentLoop, LoopError},
    session::{Session, SessionError},
};

// Older readers accepted blank request names and ignored them on mismatch
// with a nonblank actor. Verify the name is the only invalid field without
// accepting this object as a request or changing the recorded bytes.
fn blank_recorded_name(session: &Session, object: ObjectRef, actor: &HandlerName) -> bool {
    let Ok(mut value) = read_object::<Value>(session, object) else {
        return false;
    };
    if value["handler"]
        .as_str()
        .is_none_or(|name| HandlerName::new(name).is_ok())
    {
        return false;
    }
    value["handler"] = Value::String(actor.as_str().to_owned());
    serde_json::from_value::<Request>(value).is_ok()
}

impl AgentLoop {
    /// Match only end requests from this session's own hook runner. A host
    /// may reconnect after starting a handler but before committing the seal.
    pub(super) fn end_handlers(&self) -> Result<BTreeMap<OperationId, HandlerName>, LoopError> {
        let mut handlers = BTreeMap::new();
        let rows = self
            .session
            .env()
            .journal
            .read_events(&self.session.id(), Seq::ZERO)
            .map_err(SessionError::Journal)?;
        for row in rows {
            if row.seq > self.session.head() || row.kind != EventKind::OperationRequested {
                continue;
            }
            let Some(handler) = super::actor_handler(&row.actor) else {
                continue;
            };
            let seq = row.seq;
            let event =
                AnyEvent::from_raw(row).map_err(|source| SessionError::Decode { seq, source })?;
            if let JournalEvent::Known(envelope) = event
                && let Payload::OperationRequested(op) = envelope.data
                && op.origin_invocation_id.is_none()
                && op.origin_attempt_id.is_none()
            {
                let request: Request = match read_object(&self.session, op.request_ref) {
                    Ok(request) => request,
                    Err(SettingsError::Decode { .. })
                        if blank_recorded_name(&self.session, op.request_ref, &handler) =>
                    {
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                if request.session_id == self.session.id()
                    && request.source.is_none()
                    && request.event == Event::SessionEnd
                    && handler == request.handler
                {
                    handlers.insert(op.id, request.handler);
                }
            }
        }
        Ok(handlers)
    }

    /// Process any additional user messages accepted while a handler waited
    /// before preparing input. Handler operations and context cannot recurse.
    pub(crate) async fn observe_hook_events(&mut self) -> Result<(), LoopError> {
        self.activate_hooks().await?;
        while self.hooks.registry.is_some()
            && self.hooks.cursor != self.session.head()
            && !self.steering.interrupted()
        {
            self.observe_prefix(self.session.head()).await?;
        }
        Ok(())
    }

    async fn observe_prefix(&mut self, through: Seq) -> Result<(), LoopError> {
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
            if self.steering.interrupted() {
                break;
            }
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
