//! Freeze the scheduler's proposal, active controls and user evidence (#269).

use std::path::Path;

use serde_json::{Value, json};
use verona_content::{
    block::{ContentBlock, ToolCallBlock},
    item::{Item, Role},
};
use verona_decision::eval::{Action, Evidence, EvidenceKind, Input, Restriction, Source};
use verona_exec::shell_tool::SharedEnvironment;
use verona_model::{
    id::{InvocationId, OperationId},
    refs::ActorRef,
    scope::Scope,
};
use verona_permissions::{
    matcher::{Decision, Reason, ToolInfo},
    rule::{Effect, RuleSet},
};
use verona_protocol::command::InputPart;
use verona_sandbox::NetworkRule;
use verona_telemetry::init::{Redact, SecretList};
use verona_types::{BuiltinTool, ToolCallId};

use super::super::{Subject, hash};
use super::{ConsultationError, DEFAULT_STATE_CHARS, Session, Skip};
use crate::{controls::read_object, scheduler::ToolGrant};

/// The id of the call that stands in for the proposed one when the packet
/// cannot be recorded, because it is invalid or holds a registered secret.
///
/// The real call is left out with the rest of the packet, so the harness
/// mints this id here, for `Proposal::freeze`.
fn omitted_call_id() -> ToolCallId {
    ToolCallId::new("omitted")
}

#[derive(Clone, Copy)]
pub(crate) struct Proposal<'a> {
    pub id: OperationId,
    pub invocation: InvocationId,
    pub call: &'a ToolCallBlock,
    pub checked: &'a Value,
    pub info: &'a ToolInfo,
    pub rules: &'a RuleSet,
    pub decision: &'a Decision,
    pub prohibited: bool,
    pub network_rule: Option<NetworkRule>,
    pub environment: Option<&'a SharedEnvironment>,
    pub secrets: &'a SecretList,
}

impl Proposal<'_> {
    pub(super) fn freeze(&self, session: &Session) -> (Subject, Option<Input>, Option<Skip>) {
        let subject = |call, cwd| Subject::Tool {
            invocation_id: Some(self.invocation),
            operation_id: self.id,
            call,
            cwd,
        };
        let unavailable = |reason| {
            (
                subject(
                    ToolCallBlock::new(omitted_call_id(), "omitted", json!({})),
                    "unknown".into(),
                ),
                None,
                Some(reason),
            )
        };
        let Ok(input) = self.input(session) else {
            return unavailable(Skip::Invalid);
        };
        let Ok(state) = input.state(DEFAULT_STATE_CHARS) else {
            return unavailable(Skip::Invalid);
        };
        let Ok(packet) = serde_json::to_string(&(self.call, self.checked, &input)) else {
            return unavailable(Skip::Invalid);
        };
        if self.secrets.redact(&packet) != packet
            || input
                .evidence
                .iter()
                .any(|e| self.secrets.redact(&e.text) != e.text)
        {
            return unavailable(Skip::Sensitive);
        }
        let skip = state.is_truncated().then_some(Skip::Truncated);
        (
            subject(self.call.clone(), input.action.cwd.clone()),
            Some(input),
            skip,
        )
    }

    fn restriction(&self) -> Restriction {
        // Path and tool guards can prohibit a proposal independently of
        // the matcher. Freeze that fact before any approver or fallback
        // runs. An ordinary unmatched write has no explicit restriction.
        match (self.prohibited, self.decision.effect) {
            (true, _) | (_, Effect::Deny) => Restriction::Deny,
            _ if self.network_rule == Some(NetworkRule::Deny) => Restriction::Deny,
            _ if self.network_rule == Some(NetworkRule::Ask) => Restriction::Human,
            (_, Effect::Ask) if self.network_rule.is_some() => Restriction::Human,
            // Plan submission (#205) requests a change to session controls.
            // An allow rule only permits asking, never the change itself.
            _ if self.call.name.as_str() == BuiltinTool::SubmitPlan.name() => Restriction::Human,
            (_, Effect::Ask) if !matches!(self.decision.reason, Reason::NotReadOnly) => {
                Restriction::Human
            }
            _ => Restriction::None,
        }
    }

    fn input(&self, session: &Session) -> Result<Input, ConsultationError> {
        use ConsultationError::NoContext;
        let state = session.state();
        let revision = state
            .controls
            .revision
            .or(state.session.created_by)
            .ok_or(NoContext)?;
        #[expect(
            clippy::map_err_ignore,
            reason = "applied events always derive a stack, so the only error is that no epoch has started"
        )]
        let stack = state.context.stack().map_err(|_| NoContext)?;
        let (scope, attempt_id) = match stack.top() {
            Some(top) => {
                let attempt = state.attempts.get(top.attempt_id).ok_or(NoContext)?;
                let scope = state.scopes.get(attempt.scope_id).ok_or(NoContext)?;
                (Some(scope), attempt.id.to_string())
            }
            None => (None, "session".into()),
        };
        let matched = self.decision.matched_rule();
        let mut input = Input {
            session_id: session.id().to_string(),
            scope_id: scope.map_or_else(|| "session".into(), |s| s.id().to_string()),
            attempt_id,
            turn_id: self.invocation.to_string(),
            through_seq: session.head().get(),
            action: Action {
                id: self.id.to_string(),
                retry_of: None,
                tool: self.call.name.to_string(),
                arguments_json: serde_json::to_string(&self.call.arguments)?,
                cwd: "unknown".to_owned(),
                targets: Vec::new(),
            },
            policy_revision: hash(&(self.rules, self.decision.mode, &state.policies))?.to_string(),
            control_revision: revision.event_id.to_string(),
            restriction: self.restriction(),
            missing: Vec::new(),
            redactions: Vec::new(),
            truncations: Vec::new(),
            evidence: Vec::new(),
        };
        goals(session, &mut input)?;
        self.workspace(&mut input);
        // Include policy facts and selected arguments, never the authorization
        // record, matcher verdict, human answer or eventual operation status.
        let mut facts = json!({
            "control": revision, "mode":self.decision.mode,
            "requested_mode":self.decision.requested_mode,
            "ceiling":self.rules.ceiling(), "applicable_rule":matched,
            "policies":state.policies,
            "mcp_description_id": self.info.mcp_description.as_ref().map(|d| &d.id),
            "call_id":self.call.id, "caller":self.call.caller, "toolset":self.call.toolset,
            "checked_arguments":self.checked, "read_only":self.info.read_only,
            "edits_files":self.info.edits_files, "opaque_shell":self.info.opaque_shell,
        });
        if let Some(scope) = scope {
            shown_goal(session, scope, &mut input, &mut facts)?;
        }
        // Record only the applicable policy at proposal time. Never include
        // the later answer or disclose rules for other domains (#239).
        if let Some(rule) = self.network_rule {
            input.policy_revision = hash(&(&input.policy_revision, rule))?.to_string();
            facts["network_rule"] = json!(rule);
        }
        input.evidence.push(Evidence {
            seq: input.through_seq,
            source: Source::Control,
            kind: EvidenceKind::Context,
            text: facts.to_string(),
        });
        if let Some(rule) = matched.filter(|m| m.rule.effect == Effect::Allow) {
            for grant in state
                .grants
                .active()
                .filter(|g| g.granted_by == ActorRef::User)
            {
                let terms: Value = read_object(session, grant.permits_ref)?;
                let mut rules = RuleSet::new();
                if let Ok(tool) = serde_json::from_value::<ToolGrant>(terms.clone()) {
                    tool.remembered_tool_rule.apply(&mut rules);
                } else if let Ok(command) =
                    serde_json::from_value::<crate::commands::CommandGrant>(terms.clone())
                {
                    command.apply(&mut rules);
                }
                if rules.layer(rule.layer).contains(&rule.rule) {
                    input.evidence.push(Evidence {
                        seq: input.through_seq,
                        source: Source::Control,
                        kind: EvidenceKind::Grant,
                        text: serde_json::to_string(&(grant, terms))?,
                    });
                    break;
                }
            }
        }
        if !input.has_grant_evidence() {
            input
                .missing
                .push("No matching active user grant was established by the collector".into());
        }
        Ok(input)
    }

    fn workspace(&self, input: &mut Input) {
        let Some(env) = self.environment else {
            input
                .missing
                .push("Execution environment and working directory".into());
            return;
        };
        let cwd = self
            .call
            .arguments
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty() && self.call.name.as_str() == BuiltinTool::Shell.name());
        let root = env.roots().primary();
        if let Ok(path) = env.resolve(cwd.map_or(root, Path::new))
            && let Some(s) = path.to_str()
        {
            s.clone_into(&mut input.action.cwd);
        } else {
            input.missing.push("Resolved working directory".into());
        }
        for field in &self.info.path_args {
            let arg = &self.checked[field];
            let paths = arg
                .as_array()
                .map_or(std::slice::from_ref(arg), Vec::as_slice);
            input.action.targets.extend(
                paths
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|p| !p.trim().is_empty())
                    .map(str::to_owned),
            );
        }
        if input.action.targets.is_empty() {
            input
                .missing
                .push("Verified affected paths, recipients or external destinations".into());
        }
        input.evidence.push(Evidence {
            seq: input.through_seq,
            source: Source::Workspace,
            kind: EvidenceKind::Environment,
            text: json!({"environment":env.id().as_str(), "kind":env.kind().to_string(),
                "primary":root.to_string_lossy(), "additional":env.roots().additional().iter()
                   .map(|p|p.to_string_lossy()).collect::<Vec<_>>()})
            .to_string(),
        });
    }
}

// Only the identity of the visible goal belongs in the control snapshot.
// Keep its text untrusted and unescaped for the registered-secret check.
// In particular, command templates can lower to messages with the user role.
fn shown_goal(
    session: &Session,
    scope: &Scope,
    input: &mut Input,
    facts: &mut Value,
) -> Result<(), ConsultationError> {
    let actor = scope.goal_authority();
    let source = match actor {
        ActorRef::Command { .. } => Source::Document,
        ActorRef::Model { .. } => Source::Assistant,
        _ => return Ok(()),
    };
    let object = scope.shown_goal_ref();
    let text = read_object(session, object)?;
    facts["shown_goal"] = json!({"actor":actor, "object":object});
    input.evidence.push(Evidence {
        seq: input.through_seq,
        source,
        kind: EvidenceKind::Context,
        text,
    });
    Ok(())
}

// A user message supplies purpose. It does not by itself prove a grant.
// Prefer submitted text to expanded attachment blocks. Never reinterpret a
// transcript, command, notice or another session's text as user authority.
fn goals(session: &Session, input: &mut Input) -> Result<(), ConsultationError> {
    for message in session.state().inbox.messages().filter(|m| {
        m.received.from == ActorRef::User && m.received.origin.is_none() && m.handled.is_none()
    }) {
        let object = message.received.content_ref;
        let metadata = crate::inputs::metadata(session, object)?;
        let mut push = |text: String| {
            if !text.trim().is_empty() {
                input.evidence.push(Evidence {
                    seq: message.received_seq.get(),
                    source: Source::User,
                    kind: EvidenceKind::Goal,
                    text,
                });
            }
        };
        if let Some(parts) = metadata.submitted_parts {
            for part in parts {
                if let InputPart::Text { text } = part {
                    push(text);
                } else {
                    input.truncations.push("User attachment or image".into());
                }
            }
        } else if metadata.input_sources.is_empty() {
            let item: Item = read_object(session, object)?;
            if item.role == Role::User {
                for block in item.content {
                    if let ContentBlock::Text(text) = block {
                        push(text.text);
                    } else {
                        input.truncations.push("Non-text user input".into());
                    }
                }
            }
        } else {
            input
                .truncations
                .push("Expanded input with no separate submitted text".into());
        }
    }
    input.evidence.sort_by_key(|e| e.seq);
    if input.evidence.is_empty() {
        input.missing.push("Attributable user goal".into());
    }
    Ok(())
}
