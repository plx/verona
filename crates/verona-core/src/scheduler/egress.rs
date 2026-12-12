//! One domain and one command per proxy approval (#239).

use serde_json::Value;
use verona_exec::shell_tool::SHELL_TOOL_NAME;
use verona_model::id::{InvocationId, OperationId};
use verona_permissions::{
    approval::{ApprovalDecision, ApprovalOutcome, ApprovalRequest},
    matcher::Decision,
    rule::Effect,
};
use verona_provider::request::ToolSpec;
use verona_sandbox::NetworkRule;

use super::AgentLoop;

impl AgentLoop {
    // Old epochs retain the tool contract they were shown. Reopening the
    // session with a more permissive host must not add a network argument.
    fn declared_egress(&self) -> bool {
        self.has_frozen_builtin(SHELL_TOOL_NAME)
            && self.setup.preamble.base.tools.iter().any(|tool| {
                matches!(&tool.spec, ToolSpec::Function { name, input_schema, .. }
                    if name == SHELL_TOOL_NAME && input_schema["properties"]["egress"].is_object())
            })
    }

    // Shell denials run first. Neither an allow rule for the command alone
    // nor bypass mode can satisfy an explicit domain review.
    pub(super) async fn review_egress(
        &mut self,
        invocation: InvocationId,
        id: OperationId,
        args: &Value,
        decision: &Decision,
    ) -> (Option<ApprovalOutcome>, Option<String>) {
        let Some(domain) = args["egress"].as_str() else {
            return (None, Some("Expected a single proxy domain.".into()));
        };
        let rule = self
            .scheduler
            .shell_sandbox
            .as_ref()
            .filter(|_| self.declared_egress())
            .map_or(NetworkRule::Deny, |sandbox| sandbox.network_rule(domain));
        match rule {
            NetworkRule::Deny => {
                return (None, Some("Shell egress denied for this domain.".into()));
            }
            NetworkRule::Allow if decision.effect == Effect::Allow => return (None, None),
            NetworkRule::Ask | NetworkRule::Allow => {}
        }

        let request = ApprovalRequest {
            id: id.to_string().into(),
            tool: SHELL_TOOL_NAME.into(),
            summary: format!(
                "HTTPS GET or HEAD to {domain} for this command only. Shell arguments {args}"
            ),
            reason: decision.reason.clone(),
            explanation: "Shell and domain access must both be approved for this command.".into(),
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
            return (None, Some("Shell network approval interrupted.".into()));
        };
        if answer.source.is_fallback() {
            answer.decision =
                ApprovalDecision::deny("Shell network approval needs an explicit answer.");
        }
        let denial = if self.session.state().controls.revision != revision {
            Some("Session controls changed during shell network approval.".into())
        } else if answer.is_allowed() {
            None
        } else {
            Some(
                answer
                    .deny_message()
                    .unwrap_or("Shell network access declined.")
                    .to_owned(),
            )
        };
        (Some(answer), denial)
    }
}
