//! One domain and one command per proxy approval (#239).

use serde_json::Value;
use verona_model::id::{InvocationId, OperationId};
use verona_permissions::{
    approval::{ApprovalDecision, ApprovalOutcome, ApprovalRequest},
    matcher::Decision,
    rule::Effect,
};
use verona_provider::request::ToolSpec;
use verona_sandbox::NetworkRule;
use verona_telemetry::init::Redact;
use verona_types::BuiltinTool;

use super::{AgentLoop, Refusal};

impl AgentLoop {
    // Old epochs retain the tool contract they were shown. Reopening the
    // session with a more permissive host must not add a network argument.
    fn declared_egress(&self) -> bool {
        self.has_frozen_builtin(BuiltinTool::Shell.name())
            && self.setup.preamble.base.tools.iter().any(|tool| {
                matches!(&tool.spec, ToolSpec::Function { name, input_schema, .. }
                    if name == BuiltinTool::Shell.name() && input_schema["properties"]["egress"].is_object())
            })
    }

    pub(super) fn egress_rule(&self, domain: &str) -> NetworkRule {
        self.scheduler
            .shell_sandbox
            .as_ref()
            .filter(|_| self.declared_egress())
            .map_or(NetworkRule::Deny, |sandbox| sandbox.network_rule(domain))
    }

    // Shell denials run first. Neither an allow rule for the command alone
    // nor bypass mode can satisfy an explicit domain review.
    pub(super) async fn review_egress(
        &mut self,
        invocation: InvocationId,
        id: OperationId,
        args: &Value,
        decision: &Decision,
    ) -> (Option<ApprovalOutcome>, Option<Refusal>) {
        let Some(domain) = args["egress"].as_str() else {
            return (
                None,
                Some(Refusal::other("Expected a single proxy domain.")),
            );
        };
        match self.egress_rule(domain) {
            NetworkRule::Deny => {
                return (
                    None,
                    Some(Refusal::permission("Shell egress denied for this domain.")),
                );
            }
            NetworkRule::Allow if decision.effect == Effect::Allow => return (None, None),
            NetworkRule::Ask | NetworkRule::Allow => {}
        }

        let secrets = &self.scheduler.secrets;
        let Some(command) = args["command"].as_str() else {
            return (None, Some(Refusal::other("Expected a shell command.")));
        };
        let command = secrets.redact(command);
        let cwd = secrets.redact(args.get("cwd").and_then(Value::as_str).unwrap_or("."));
        let domain = secrets.redact(domain);
        let request = ApprovalRequest {
            id: id.into(),
            tool: BuiltinTool::Shell.name().into(),
            summary: format!(
                "HTTPS GET or HEAD to {domain} for this command only. Command {command:?}, working directory {cwd:?}."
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
            return (
                None,
                Some(Refusal::permission("Shell network approval interrupted.")),
            );
        };
        self.steering.drain(&mut self.session, Some(invocation));
        if answer.source.is_fallback() {
            answer.decision =
                ApprovalDecision::deny("Shell network approval needs an explicit answer.");
        }
        let denial = if self.steering.interrupted() {
            Some("Shell network approval interrupted.")
        } else if self.session.state().controls.revision != revision {
            Some("Session controls changed during shell network approval.")
        } else if answer.is_allowed() {
            None
        } else {
            Some(
                answer
                    .deny_message()
                    .unwrap_or("Shell network access declined."),
            )
        }
        .map(Refusal::permission);
        (Some(answer), denial)
    }
}
