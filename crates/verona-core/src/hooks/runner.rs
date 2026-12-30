//! Record each handler as an independent operation before running it (#261).

use std::{collections::BTreeSet, panic::AssertUnwindSafe};

use futures::FutureExt;
use serde_json::{Value, json};
use verona_content::item::{Item, Role};
use verona_hooks::{
    Event, FailurePolicy, Handler, HandlerError, HandlerName, Outcome, Point, Request, Stop,
};
use verona_model::{
    apply::Payload,
    operation::{OperationRecord, OperationSettled, OperationStarted},
    refs::EventRef,
};
use verona_telemetry::init::Redact;

use super::failure::FailedRun;
use crate::{
    inputs::Incoming,
    r#loop::{AgentLoop, LoopError},
    session::EventDraft,
};

pub(super) enum Directive {
    Proceed,
    Refuse(String),
    ContinueTurn,
}

impl AgentLoop {
    /// An effective refusal or continuation ends this chain.
    pub(super) async fn notify(
        &mut self,
        source: Option<EventRef>,
        event: &mut Event,
    ) -> Result<Directive, LoopError> {
        self.notify_editing(source, event, &mut None).await
    }

    /// As [`Self::notify`], also naming in `editor` the last handler that
    /// changed a tool call's arguments, so a check of the final arguments
    /// can say which hook produced them (#796).
    pub(super) async fn notify_editing(
        &mut self,
        source: Option<EventRef>,
        event: &mut Event,
        editor: &mut Option<HandlerName>,
    ) -> Result<Directive, LoopError> {
        let Some(registry) = self.hooks.registry.clone() else {
            return Ok(Directive::Proceed);
        };
        // The end_session readiness check has verified that every previous
        // end request is settled. Reconnection must never re-execute it.
        let ended: BTreeSet<_> =
            if matches!(event, Event::SessionEnd) && self.hooks.observes(Point::SessionEnd) {
                self.end_handlers()?.into_values().collect()
            } else {
                BTreeSet::new()
            };
        for (name, handler) in registry.for_event(event) {
            if self.steering.interrupted() {
                break;
            }
            if ended.contains(name) {
                continue;
            }
            let request = Request {
                handler: name.clone(),
                session_id: self.session.id(),
                source,
                event: event.clone(),
            };
            match self.run_hook(&request, handler.as_ref()).await? {
                Some(Outcome::Block { reason }) => return Ok(Directive::Refuse(reason)),
                Some(Outcome::RequireContinuation { .. }) => {
                    if event.can_continue() {
                        return Ok(Directive::ContinueTurn);
                    }
                }
                Some(
                    Outcome::ModifyInput { input }
                    | Outcome::ModifyInputAndAddContext { input, .. },
                ) => {
                    if let Event::BeforeTool { call, .. } = event {
                        let input = Value::Object(input);
                        if call.arguments != input {
                            call.arguments = input;
                            *editor = Some(request.handler);
                        }
                    }
                }
                None if event.point() == Point::BeforeTool => {
                    let policy =
                        std::panic::catch_unwind(AssertUnwindSafe(|| handler.failure_policy()))
                            .unwrap_or_default();
                    if self.steering.interrupted() || policy == FailurePolicy::Block {
                        return Ok(Directive::Refuse(format!(
                            "Hook {name} failed before dispatch."
                        )));
                    }
                }
                Some(Outcome::Continue {} | Outcome::AddContext { .. }) | None => {}
            }
        }
        Ok(Directive::Proceed)
    }

    async fn run_hook(
        &mut self,
        request: &Request,
        handler: &dyn Handler,
    ) -> Result<Option<Outcome>, LoopError> {
        let actor = super::hook_actor(&request.handler);
        let id = self.session.next_id();
        // Keep hooks distinct from tool calls during crash recovery. Their
        // originating model call, if any, is evidence in the request.
        let record = OperationRecord::requested(
            id,
            self.session.id(),
            None,
            None,
            self.session.put_json(request)?,
        );
        let mut requested = EventDraft::new(
            self.session.next_id(),
            actor.clone(),
            Payload::OperationRequested(record),
        );
        requested.caused_by.extend(request.source);
        let started = EventDraft::new(
            self.session.next_id(),
            actor.clone(),
            Payload::OperationStarted(OperationStarted { operation_id: id }),
        )
        .caused_by(self.session.event_ref(requested.id));
        let start = self.session.event_ref(started.id);
        self.session.commit(vec![requested, started])?;

        let result = self.invoke_handler(request, handler).await;
        if let Err(FailedRun {
            kind: Some(kind), ..
        }) = &result
        {
            self.hooks.failures.report(request, *kind);
        }
        let result_ref = match &result {
            Ok(outcome) => self.session.put_json(outcome)?,
            Err(failed) => self
                .session
                .put_json(&json!({"error": self.scheduler.secrets.redact(&failed.recorded)}))?,
        };
        let settled = OperationSettled {
            operation_id: id,
            result_ref: Some(result_ref),
        };
        let payload = if result.is_ok() {
            Payload::OperationCompleted(settled)
        } else if self.steering.interrupted() {
            Payload::OperationCancelled(settled)
        } else {
            Payload::OperationFailed(settled)
        };
        let settled =
            EventDraft::new(self.session.next_id(), actor.clone(), payload).caused_by(start);
        let cause = self.session.event_ref(settled.id);
        let mut drafts = vec![settled];
        if let Ok(outcome) = &result
            && let Some(text) = outcome.context(&request.event)
        {
            let mut input = Incoming::plain(Item::text(
                Role::User,
                format!("[External hook context]\n{text}"),
            ));
            input.actor = actor;
            input.hook_operation_id = Some(id);
            let (mut message, mut receipt) = self.session.receipt(&input)?;
            message.origin = Some(cause);
            receipt.payload = Payload::MessageReceived(message);
            drafts.push(receipt.caused_by(cause));
        }
        self.session.commit(drafts)?;
        Ok(result.ok())
    }

    /// Runs `handler` within the engine's own limits.
    async fn invoke_handler(
        &mut self,
        request: &Request,
        handler: &dyn Handler,
    ) -> Result<Outcome, FailedRun> {
        // A host's own error type writes its message, so that can panic too.
        let future = AssertUnwindSafe(async {
            let result = handler.run(request).await;
            result.map_err(FailedRun::from)
        })
        .catch_unwind();
        let bounded = tokio::time::timeout(self.scheduler.timeout, future);
        let result = match request.event {
            Event::SessionStart | Event::SessionEnd => bounded.await,
            Event::Stop { reason, .. } if reason != Stop::EndTurn => bounded.await,
            _ => {
                let invocation = match request.event {
                    Event::BeforeTool { invocation_id, .. } => Some(invocation_id),
                    _ => None,
                };
                self.steering
                    .wait(&mut self.session, invocation, bounded)
                    .await
                    .ok_or_else(FailedRun::interrupted)?
            }
        };
        #[expect(
            clippy::map_err_ignore,
            reason = "a timeout's error says only that it passed, and a panic's error can hold any text of the handler"
        )]
        let mut outcome = result
            .map_err(|_| FailedRun::out_of_time())?
            .map_err(|_| FailedRun::panicked())??;
        outcome
            .validate(request.event.point())
            .map_err(HandlerError::from)?;
        if let Some(text) = outcome.message_mut() {
            *text = self.scheduler.secrets.redact(text).into_owned();
        }
        Ok(outcome)
    }
}
