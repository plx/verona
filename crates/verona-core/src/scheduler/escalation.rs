//! Retry one confined shell operation on a live, explicit answer (#240).

use serde::Serialize;
use verona_exec::shell_tool::ConfinedShell;
use verona_model::{
    control::{GrantEndReason, GrantEnded},
    id::GrantId,
};
use verona_sandbox::escalation::{WriteGrant, likely_denial};
use verona_telemetry::init::Redact;
use verona_tools::context::EnvironmentHandle;
use verona_types::BuiltinTool;

use super::{
    ActorRef, AgentLoop, ApprovalOutcome, ApprovalRequest, ArgumentCheck, Authorization, End,
    EventDraft, EventRef, ExecutionResult, Grant, GrantScope, InvocationId, LoopError, OperationId,
    Payload, Pending, Refusal, ResultContext, Spiller, ToolContent, ToolContext, Value,
};
use crate::session::Session;

/// This permit has no rule representation. Only this operation may use it.
#[derive(Serialize)]
struct Permit<'a> {
    original: OperationId,
    retry: OperationId,
    sandbox_write: &'a WriteGrant,
}

pub(super) struct Retry {
    pub(super) original: OperationId,
    grant: GrantId,
}

impl Retry {
    pub(super) fn release(&self, session: &Session, op: &Pending<'_>, at: EventRef) -> EventDraft {
        EventDraft::new(
            session.next_id(),
            ActorRef::Harness,
            Payload::GrantRevoked(GrantEnded {
                grant_id: self.grant,
                reason: GrantEndReason::Revoked {
                    by: ActorRef::Harness,
                },
            }),
        )
        .caused_by(at)
        .attributed(op.attribution.clone())
    }
}

fn denied_by_os((result, end, _): &ExecutionResult) -> bool {
    let Some(status) = &result.structured else {
        return false;
    };
    result.is_error
        && matches!(end, End::Known)
        && status["outcome"] == "completed"
        && status["exit_code"]
            .as_i64()
            .zip(status["output"].as_str())
            .is_some_and(|(code, text)| likely_denial(code, text))
}

impl AgentLoop {
    // A shell always runs alone. Only an actual confined call can offer a
    // retry. Diagnostics carry no authority and never select the directory.
    pub(super) async fn retry_shell(
        &mut self,
        pending: &mut [Pending<'_>],
        results: &mut [ExecutionResult],
        invocation: InvocationId,
        spiller: &Spiller,
    ) -> Result<Option<OperationId>, LoopError> {
        let ([op], [outcome]) = (pending, results) else {
            return Ok(None);
        };
        if op.call.name.as_str() != BuiltinTool::Shell.name()
            || op.call.arguments.get("egress").is_some()
            || op.denied.is_some()
            || op.retry.is_some()
            || !denied_by_os(outcome)
            || !self.has_frozen_builtin(BuiltinTool::Shell.name())
        {
            return Ok(None);
        }
        let Some(sandbox) = self.scheduler.shell_sandbox.clone() else {
            return Ok(None);
        };
        let Ok(original) = op.context.environment_as::<ConfinedShell>() else {
            return Ok(None);
        };
        let mode = op.decision.requested_mode;
        let Some(grant) = sandbox.write_offer(original, mode) else {
            return Ok(None);
        };
        let id = self.session.next_id::<OperationId>();
        let Some(answer) = self.review_retry(op, invocation, id, grant).await else {
            return Ok(None);
        };
        let Some(binding) = sandbox.approved_retry(original, mode, id, &answer) else {
            if !answer.source.is_fallback() {
                outcome
                    .0
                    .content
                    .push(ToolContent::text(answer.deny_message().unwrap_or(
                        if answer.is_allowed() {
                            "The approved directory changed. No retry ran."
                        } else {
                            "The user declined the sandbox retry."
                        },
                    )));
            }
            return Ok(None);
        };

        // Keep the original failure final. Only the replacement has a
        // provider result, linked to the receipts for both operations.
        let spill = self.visible_result(spiller, BuiltinTool::Shell.name(), outcome.0.clone())?;
        let failed = self.settle(
            op,
            None,
            &spill.result,
            spill.record,
            End::Known,
            ResultContext::Action(Vec::new(), true),
        )?;
        self.queue_diagnostics(std::mem::take(&mut outcome.2))?;
        let original = op.id;
        op.id = id;
        op.attribution.operation_id = Some(id);
        op.approval = Some(answer);
        op.context = ToolContext::new(id).with_environment(EnvironmentHandle::new(binding));
        op.at = self.record_authorization(
            op.call,
            id,
            failed,
            &op.attribution,
            Authorization {
                mcp_description_id: None,
                decision: &op.decision,
                approval: op.approval.as_ref(),
                denial: None,
                control_revision: op.control_revision,
                argument_repairs: op.arguments.as_ref().map_or(&[], ArgumentCheck::repairs),
                argument_validation_skipped: op.arguments.as_ref().and_then(ArgumentCheck::skipped),
            },
        )?;

        let interrupted = self.check_before_dispatch(std::slice::from_mut(op), invocation)?;
        if !self.retry_current(op) {
            op.denied = Some(Refusal::permission(
                "Session controls changed before sandbox retry.",
            ));
        }
        if !interrupted && op.denied.is_none() {
            self.grant_retry(op, original, grant)?;
            self.start_operations(std::slice::from_mut(op))?;
        }
        #[expect(
            clippy::expect_used,
            reason = "execute_batch returns one result for each pending operation, and there is one"
        )]
        let result = self
            .execute_batch(std::slice::from_mut(op), invocation, interrupted)
            .await?
            .pop()
            .expect("one shell outcome");
        *outcome = result;
        outcome.0.content.push(ToolContent::text(
            "The first command failed under confinement and may have made partial changes.",
        ));
        Ok(Some(id))
    }

    fn retry_current(&self, op: &Pending<'_>) -> bool {
        let state = self.session.state();
        !self.steering.interrupted()
            && state.controls.revision.or(state.session.created_by) == op.control_revision
    }

    async fn review_retry(
        &mut self,
        op: &Pending<'_>,
        invocation: InvocationId,
        id: OperationId,
        grant: &WriteGrant,
    ) -> Option<ApprovalOutcome> {
        self.steering.drain(&mut self.session, Some(invocation));
        if !self.retry_current(op) {
            return None;
        }
        let args = &op.call.arguments;
        let secrets = &self.scheduler.secrets;
        let command = secrets.redact(args["command"].as_str()?);
        let cwd = secrets.redact(args.get("cwd").and_then(Value::as_str).unwrap_or("."));
        let request = ApprovalRequest {
            id: id.into(),
            tool: BuiltinTool::Shell.name().into(),
            summary: format!(
                "Retry the whole shell command once with read/write access to {:?}? \
                 The first run may have made partial changes. Command {command:?}, workspace-relative cwd {cwd:?}.",
                grant.root().to_str()?
            ),
            reason: op.decision.reason.clone(),
            explanation: "The command reported a possible sandbox denial. This answer applies to one retry only.".into(),
            suggested_rule: None,
        };
        let answer = self
            .steering
            .wait(
                &mut self.session,
                Some(invocation),
                self.scheduler.approvals.ask(&request),
            )
            .await?;
        self.steering.drain(&mut self.session, Some(invocation));
        self.retry_current(op).then_some(answer)
    }

    fn grant_retry(
        &mut self,
        op: &mut Pending<'_>,
        original: OperationId,
        sandbox_write: &WriteGrant,
    ) -> Result<(), LoopError> {
        let event = self.session.next_id();
        let grant_id = self.session.next_id();
        let grant = Grant {
            id: grant_id,
            permits_ref: self.session.put_json(&Permit {
                original,
                retry: op.id,
                sandbox_write,
            })?,
            scope: op
                .attribution
                .attempt_id
                .map_or(GrantScope::Session, |attempt_id| GrantScope::Attempt {
                    attempt_id,
                }),
            granted_by: ActorRef::User,
            defined_by: self.session.event_ref(event),
        };
        op.at = self.session.commit(vec![
            EventDraft::new(event, ActorRef::User, Payload::GrantGiven(grant))
                .attributed(op.attribution.clone())
                .caused_by(op.at),
        ])?[0];
        op.retry = Some(Retry {
            original,
            grant: grant_id,
        });
        Ok(())
    }
}
