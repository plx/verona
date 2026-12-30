//! Bind plan submission to an interactive answer and the live control revision (#205).

use serde_json::Value;
use verona_model::id::{InvocationId, OperationId};
use verona_permissions::{
    approval::{ApprovalDecision, ApprovalOutcome, ApprovalRequest},
    matcher::Decision,
};
use verona_protocol::command::Control;
use verona_tools::result::ToolResult;
use verona_tools_session::plan::handoff::{self, TARGET};
use verona_types::{BuiltinTool, PermissionMode};

use super::{AgentLoop, LoopError, Pending, Refusal, ResultContext};

impl AgentLoop {
    // Deny rules already ran. Even a matching Allow must not substitute
    // for a person's consent to a session-wide change in authority.
    pub(super) async fn review_plan(
        &mut self,
        invocation: InvocationId,
        id: OperationId,
        args: &Value,
        decision: &Decision,
    ) -> Result<(Option<ApprovalOutcome>, Option<Refusal>), LoopError> {
        if decision.requested_mode != PermissionMode::Plan {
            return Ok((
                None,
                Some(Refusal::permission("Plan submission requires plan mode.")),
            ));
        }
        if crate::api::child_permission_ceiling(&self.session)?
            .is_some_and(|ceiling| TARGET.limited_by(ceiling) != TARGET)
        {
            return Ok((
                None,
                Some(Refusal::permission(
                    "The parent session restricts this change.",
                )),
            ));
        }
        let summary = match handoff::summary(&self.session.plan()?, args) {
            Ok(text) => text,
            Err(error) => return Ok((None, Some(Refusal::other(error.to_string())))),
        };
        let request = ApprovalRequest {
            id: id.into(),
            tool: BuiltinTool::SubmitPlan.name().into(),
            summary,
            reason: decision.reason.clone(),
            explanation: handoff::EXPLANATION.into(),
            suggested_rule: None,
        };
        let revision = self.session.state().controls.revision;
        let Some(mut answer) = self
            .steering
            .wait(
                &mut self.session,
                Some(invocation),
                self.scheduler.approvals.ask(&request),
            )
            .await
        else {
            return Ok((None, Some(Refusal::permission("Plan review interrupted."))));
        };
        if answer.source.is_fallback() {
            answer.decision =
                ApprovalDecision::deny("Plan approval requires an explicit user answer.");
        }
        let denied = if self.session.state().controls.revision != revision {
            Some("Session controls changed while awaiting plan approval.")
        } else if answer.is_allowed() {
            None
        } else {
            Some(answer.deny_message().unwrap_or("Plan declined."))
        }
        .map(Refusal::permission);
        Ok((Some(answer), denied))
    }

    // Commands can still arrive between approval, dispatch and settlement.
    // Check the revision again, including a change away from and back to plan.
    pub(super) fn plan_result(
        &mut self,
        op: &Pending<'_>,
        result: &mut ToolResult,
    ) -> Result<ResultContext, LoopError> {
        self.steering
            .drain(&mut self.session, op.attribution.invocation_id);
        let state = self.session.state();
        if self.steering.interrupted()
            || op.control_revision != state.controls.revision.or(state.session.created_by)
            || !op
                .approval
                .as_ref()
                .is_some_and(|a| a.is_allowed() && !a.source.is_fallback())
        {
            *result =
                ToolResult::error("Plan approval is no longer current. Submit the plan again.");
            return Ok(ResultContext::Tool(None));
        }
        let change = self.session.user_control_draft(Control::PermissionMode {
            mode: TARGET.into(),
        })?;
        Ok(ResultContext::Action(vec![change], false))
    }
}
