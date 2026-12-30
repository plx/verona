//! Keep a paused MCP operation and each of its interactive forms distinct (#247).
//!
//! The original operation stays running. Its outstanding input is a requested
//! operation with no model invocation, so it cannot be mistaken for a tool
//! call during replay. Recovery cancels unanswered forms and leaves the
//! interrupted external operation's outcome unknown (spec 12.2).

use super::{Answer, AnswerCheck, AnswerSource, Broker, Host, Question, QuestionHost, failed};
use crate::session::{EventDraft, Session};
use async_trait::async_trait;
use std::{sync::Arc, time::Duration};
use verona_config::schema::ASK_USER;
use verona_model::{
    apply::Payload,
    event::Attribution,
    id::OperationId,
    operation::{OperationRecord, OperationSettled, OperationState},
    refs::{ActorRef, EventRef},
};
use verona_permissions::{
    matcher::{Matcher, ToolInfo},
    rule::Effect,
};
use verona_protocol::event::{ErrorInfo, ErrorKind};
use verona_telemetry::init::Redact;
use verona_tools::result::ToolError;
use verona_types::{BuiltinTool, PermissionMode};

#[derive(Debug)]
pub(crate) struct External {
    pub(crate) host: Host,
    pub(crate) parent: OperationId,
    pub(crate) cause: EventRef,
    pub(crate) server: String,
    pub(crate) tool: String,
    pub(crate) permissions: Arc<Matcher>,
    pub(crate) mode: PermissionMode,
    pub(crate) control_revision: Option<EventRef>,
}

#[derive(Clone, Copy)]
pub(super) struct Waiting {
    id: OperationId,
    requested: EventRef,
}

impl Broker {
    pub(crate) fn interactive(&self) -> bool {
        self.updates.receiver_count() > 0
    }

    fn awaiting(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::BTreeMap<OperationId, Waiting>> {
        self.awaiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    // Interrupting or dropping a tool also drops the question registration.
    // Settle the remaining request atomically with its parent operation.
    pub(crate) fn withdraw(&self, session: &Session, parent: OperationId) -> Option<EventDraft> {
        let waiting = self.awaiting().remove(&parent)?;
        Some(
            EventDraft::new(
                session.next_id(),
                ActorRef::Harness,
                Payload::OperationCancelled(OperationSettled {
                    operation_id: waiting.id,
                    result_ref: None,
                }),
            )
            .caused_by(waiting.requested)
            .attributed(owner(session, waiting.id)),
        )
    }
}

fn owner(session: &Session, id: OperationId) -> Attribution {
    Attribution {
        attempt_id: session
            .state()
            .operations
            .get(id)
            .and_then(|op| op.origin_attempt_id),
        operation_id: Some(id),
        ..Attribution::default()
    }
}

fn active(
    session: &Session,
    parent: OperationId,
    revision: Option<EventRef>,
) -> Result<&OperationRecord, ToolError> {
    let state = session.state();
    state
        .operations
        .get(parent)
        .filter(|operation| {
            operation.state == OperationState::Running
                && state.controls.revision.or(state.session.created_by) == revision
        })
        .ok_or(ToolError::Cancelled)
}

impl External {
    fn visible(&self, question: &Question) -> Result<Question, ToolError> {
        let mut visible = question.clone();
        visible.question = format!(
            "MCP server {:?} is requesting input for {:?}. Your answer goes to this server. Do not share passwords, credentials or sensitive information.\n{}",
            self.server, self.tool, question.question,
        );
        if std::iter::once(&visible.question)
            .chain(&visible.options)
            .any(|text| self.host.secrets.redact(text).as_ref() != text)
        {
            return Err(ToolError::failed("MCP question contains a protected value"));
        }
        let args = serde_json::to_value(&visible).map_err(failed)?;
        let info = ToolInfo::new(BuiltinTool::AskUser.name()).read_only();
        if self.permissions.decide(&info, &args, self.mode).effect != Effect::Allow {
            return Err(ToolError::failed(
                "ask_user is not allowed for this MCP form",
            ));
        }
        Question::parse(args)
    }

    async fn request(&self) -> Result<(Waiting, Duration), ToolError> {
        let parent = self.parent;
        let cause = self.cause;
        let revision = self.control_revision;
        let broker = Arc::clone(&self.host.broker);
        self.host
            .writer
            .with_writer(move |session| {
                let op = active(session, parent, revision)?;
                let settings = super::Settings::read(
                    session
                        .settings()
                        .map_err(failed)?
                        .ambient
                        .get(ASK_USER.name)
                        .cloned(),
                )?;
                let id = session.next_id();
                let request_ref = session
                    .put_json(&serde_json::json!({
                        "kind":"mcp_input_required", "operation":parent,
                    }))
                    .map_err(failed)?;
                let mut record = OperationRecord::requested(
                    id,
                    session.id(),
                    op.origin_attempt_id,
                    None,
                    request_ref,
                );
                record.anchor = op.anchor;
                let attribution = Attribution {
                    attempt_id: op.origin_attempt_id,
                    operation_id: Some(id),
                    ..Attribution::default()
                };
                let event = EventDraft::new(
                    session.next_id(),
                    ActorRef::Harness,
                    Payload::OperationRequested(record),
                )
                .caused_by(cause)
                .attributed(attribution);
                let requested = session.commit(vec![event]).map_err(failed)?[0];
                let waiting = Waiting { id, requested };
                broker.awaiting().insert(parent, waiting);
                Ok((waiting, settings.timeout_ms.duration()))
            })
            .await
            .map_err(failed)?
    }
}

#[async_trait]
impl QuestionHost for External {
    async fn ask(
        &self,
        operation: OperationId,
        question: &Question,
    ) -> Result<(Answer, AnswerSource), ToolError> {
        self.ask_checked(operation, question, Arc::new(|_| Ok(())))
            .await
    }

    async fn ask_checked(
        &self,
        operation: OperationId,
        question: &Question,
        check: AnswerCheck,
    ) -> Result<(Answer, AnswerSource), ToolError> {
        let parent = self.parent;
        if operation != parent || !self.host.broker.interactive() {
            return Err(ToolError::failed(
                "MCP input needs an attached question client",
            ));
        }
        let question = self.visible(question)?;
        let (waiting, deadline) = self.request().await?;
        let secrets = Arc::clone(&self.host.secrets);
        let safe: AnswerCheck = Arc::new(move |answer| {
            if let Answer::Text { text } = answer
                && secrets.redact(text).as_ref() != text
            {
                return Err(ToolError::failed("MCP answer contains a protected value"));
            }
            check(answer)
        });
        let (_registration, reply) = self.host.broker.register(waiting.id, question, Some(safe));
        #[expect(
            clippy::map_err_ignore,
            reason = "a timeout's error says only that it passed, and a reply fails only when its question is withdrawn"
        )]
        let submission = tokio::time::timeout(deadline, reply)
            .await
            .map_err(|_| ToolError::timeout(deadline))?
            .map_err(|_| ToolError::Cancelled)?;
        let broker = Arc::clone(&self.host.broker);
        let revision = self.control_revision;
        // Record the command receipt before releasing the answer. Neither
        // server-provided text nor private form values are user messages.
        let committed = self
            .host
            .writer
            .with_writer(move |session| {
                active(session, parent, revision)?;
                let event = EventDraft::new(
                    session.next_id(),
                    ActorRef::User,
                    Payload::OperationCompleted(OperationSettled {
                        operation_id: waiting.id,
                        result_ref: None,
                    }),
                )
                .caused_by(waiting.requested)
                .attributed(owner(session, waiting.id));
                session
                    .with_command(&submission.command, |session| session.commit(vec![event]))
                    .map_err(failed)?;
                broker.awaiting().remove(&parent);
                Ok::<_, ToolError>(())
            })
            .await
            .map_err(failed)?;
        #[expect(
            clippy::let_underscore_must_use,
            reason = "the send fails only when nobody waits for the answer any more, and the error is returned below"
        )]
        let _ = submission.committed.send(
            committed
                .as_ref()
                .copied()
                .map_err(|e| ErrorInfo::new(ErrorKind::Storage, e.to_string())),
        );
        committed?;
        Ok((submission.answer, AnswerSource::Client))
    }
}
