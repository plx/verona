//! Run registered command templates as user-authorized scopes (data model spec 11.4, #279).

use crate::{
    r#loop::LoopError,
    prepare::RequestPreamble,
    session::{EventDraft, Session, SessionError},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use verona_commands::command::{Command, RenderedCommand};
use verona_content::item::{Item, Role};
use verona_model::{
    apply::Payload,
    capability,
    control::{ApprovalMode, Grant, GrantScope},
    entry::{CapabilityAction, EntryBody, Retention},
    id::{AttemptId, ObjectRef, PolicyId},
    proposal::{Decision, Proposal, ProposalKind, ProposalSurface, Verdict},
    refs::{ActorRef, EventRef, SourceRef},
    scope::{Declaration, Scope, ScopeDraft},
    transition::{Enter, LifecycleDecision, NewEntry, TransitionError, enter},
};
use verona_permissions::rule::{Layer, Rule, RuleSet, ToolSelector};
use verona_prompt::template::TemplateRef;
use verona_roles::role::RoleId;
use verona_tools::registry::ToolRegistry;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename = "verona_command_template")]
struct Definition {
    /// Include the original source, including grant declarations and the contract.
    source: String,
    template: TemplateRef,
    role: Option<RoleId>,
}

/// A requested rule becomes active only with explicit client authorization.
/// The model's grant index expires it at attempt closure.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CommandGrant {
    command_tool: String,
}

impl CommandGrant {
    pub(crate) fn apply(self, rules: &mut RuleSet) {
        rules.push(
            Layer::Session,
            Rule::allow(ToolSelector::name(self.command_tool)),
        );
    }

    /// Only the user's explicit grant for this command attempt is a standing
    /// manual approval for its validated finish. A parent grant cannot close a child.
    pub(crate) fn finish_approval(s: &Session) -> Result<Option<ObjectRef>, LoopError> {
        let state = s.state();
        let Some(frame) = state.context.stack()?.top().copied() else {
            return Ok(None);
        };
        let Some(scope) = state
            .attempts
            .get(frame.attempt_id)
            .and_then(|a| state.scopes.get(a.scope_id))
        else {
            return Ok(None);
        };
        if !matches!(scope.goal_authority(), ActorRef::Command { .. })
            || scope.outcome_contract_ref().is_none()
        {
            return Ok(None);
        }
        for grant in state
            .grants
            .ending_with(frame.attempt_id)
            .filter(|g| g.granted_by == ActorRef::User)
        {
            let object = s
                .store()
                .get(&verona_store::objects::Digest::from_bytes(
                    *grant.permits_ref.digest(),
                ))
                .map_err(SessionError::from)?;
            if serde_json::from_slice::<Self>(&object.bytes)
                .is_ok_and(|r| r.command_tool == "scope_finish")
            {
                return Ok(Some(grant.permits_ref));
            }
        }
        Ok(None)
    }
}

#[derive(Debug)]
pub(crate) struct Prepared {
    source: String,
    pub(crate) rendered: RenderedCommand,
    grants: BTreeSet<String>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum EnterError {
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Transition(#[from] TransitionError),
}

impl Prepared {
    pub(crate) fn new(
        definition: &Command,
        arguments: &[String],
        input: Option<&str>,
        grants: Vec<String>,
    ) -> Result<Self, String> {
        let rendered = match input {
            Some(input) => definition.render_with_input(arguments, input),
            None => definition.render(arguments),
        }
        .map_err(|e| e.to_string())?;
        let grants = grants.into_iter().collect::<BTreeSet<_>>();
        if let Some(unrequested) = grants
            .iter()
            .find(|name| !rendered.tool_grants.contains(name))
        {
            return Err(format!(
                "command did not request permission for tool {unrequested:?}"
            ));
        }
        if rendered.result_contract.is_none() && !grants.is_empty() {
            return Err("plain prompt expansions cannot grant attempt-scoped permissions".into());
        }
        Ok(Self {
            source: definition.source().to_owned(),
            rendered,
            grants,
        })
    }

    fn loads(
        &self,
        preamble: &RequestPreamble,
        tools: &ToolRegistry,
    ) -> Result<Vec<ObjectRef>, EnterError> {
        if !tools.contains("scope_finish") {
            return Err(EnterError::Invalid(
                "contracted commands require the scope_finish tool".into(),
            ));
        }
        if let Some(name) = self.grants.iter().find(|name| !tools.contains(name)) {
            return Err(EnterError::Invalid(format!(
                "requested command tool {name:?} is unavailable"
            )));
        }
        self.rendered
            .capabilities
            .iter()
            .map(|name| {
                preamble
                    .capability_index()
                    .get(name)
                    .map(|listing| listing.reference)
                    .ok_or_else(|| {
                        EnterError::Invalid(format!("unknown command capability {name:?}"))
                    })
            })
            .collect()
    }

    pub(crate) fn enter(
        &self,
        session: &mut Session,
        preamble: &RequestPreamble,
        tools: &ToolRegistry,
    ) -> Result<(), EnterError> {
        let contract = self
            .rendered
            .result_contract
            .as_ref()
            .ok_or_else(|| EnterError::Invalid("missing command scope contract".into()))?;
        let loads = self.loads(preamble, tools)?;
        let definition = Definition {
            source: self.source.clone(),
            template: self.rendered.template.clone(),
            role: self.rendered.role.clone(),
        };
        let template_ref = session.put_json(&definition)?;
        let author = ActorRef::Command { template_ref };
        let id = session.next_id();
        let at = session.event_ref(id);
        let attempt = session.next_id();
        let goal_ref = session.put_json(&self.rendered.goal)?;
        let contract_ref = session.put_json(contract)?;
        let scope = Scope::new(ScopeDraft {
            id: session.next_id(),
            goal_ref,
            goal_brief_ref: None,
            outcome_contract_ref: Some(contract_ref),
            signal_hints: Vec::new(),
            goal_authority: author.clone(),
            declared: Declaration::Upfront,
            revises: None,
            template_ref: Some(template_ref),
            defined_by: at,
        });
        let mut initial = Vec::new();
        for (item, source) in [
            (Item::text(Role::User, &self.rendered.goal), template_ref),
            (
                Item::text(
                    Role::System,
                    format!(
                        "Complete this command with scope_finish. Its structured result must match this JSON Schema:\n{contract}"
                    ),
                ),
                contract_ref,
            ),
        ] {
            initial.push(NewEntry::new(
                session.next_id(),
                EntryBody::Content {
                    content_ref: session.put_json(&item)?,
                    source_refs: vec![SourceRef::Object { object: source }],
                    origin_attempt_id: Some(attempt),
                    protocol_group_id: None,
                },
            ));
        }
        initial.extend(loads.into_iter().map(|r| {
            capability::entry(
                session.next_id(),
                r,
                CapabilityAction::Add,
                Retention::Region,
            )
        }));
        let state = session.state();
        let decision = user_enter_decision(session, at, goal_ref)?;
        let mut tx = enter(
            state,
            Enter {
                expected_head: state.head_revision_id,
                revision_id: session.next_id(),
                scope,
                attempt_id: attempt,
                marker_id: session.next_id(),
                initial,
                decision,
                trigger: None,
                defined_by: at,
            },
        )?;
        let mut events = Vec::new();
        if state.controls.approval.lifecycle_proposal != ApprovalMode::AcceptAll
            && let Some(LifecycleDecision::Embedded { proposal, verdict }) = tx.decision.take()
        {
            tx.decision = Some(LifecycleDecision::Recorded {
                proposal_id: proposal.id,
            });
            events = crate::scope_tools::separate_decision(session, *proposal, *verdict);
        }
        events.push(EventDraft::new(
            id,
            author,
            Payload::ContextTransitionCommitted(Box::new(tx)),
        ));
        events.extend(self.grant_events(session, attempt, at)?);
        session.commit(events)?;
        Ok(())
    }

    fn grant_events(
        &self,
        session: &Session,
        attempt: AttemptId,
        at: EventRef,
    ) -> Result<Vec<EventDraft>, SessionError> {
        let mut events = Vec::new();
        for name in &self.grants {
            let id = session.next_id();
            let grant = Grant {
                id: session.next_id(),
                permits_ref: session.put_json(&CommandGrant {
                    command_tool: name.clone(),
                })?,
                scope: GrantScope::Attempt {
                    attempt_id: attempt,
                },
                granted_by: ActorRef::User,
                defined_by: session.event_ref(id),
            };
            events.push(
                EventDraft::new(id, ActorRef::User, Payload::GrantGiven(grant)).caused_by(at),
            );
        }
        Ok(events)
    }
}

/// The policy under which a user's command enters its scope.
#[expect(
    clippy::expect_used,
    reason = "the literal policy name uses only a-z, '.' and '_'"
)]
fn command_policy() -> PolicyId {
    PolicyId::new("scope.command", 1).expect("built-in command policy ID")
}

fn user_enter_decision(
    session: &Session,
    at: EventRef,
    goal_ref: ObjectRef,
) -> Result<LifecycleDecision, EnterError> {
    let proposal = session.next_id();
    let state = session.state();
    let target = state.context.stack()?.top().map(|f| f.attempt_id);
    Ok(LifecycleDecision::Embedded {
        proposal: Box::new(Proposal {
            id: proposal,
            kind: ProposalKind::Enter,
            proposed_by: ActorRef::User,
            surface: ProposalSurface::Host,
            attempt_id: target,
            body_ref: goal_ref,
            informed_by: None,
            defined_by: at,
        }),
        verdict: Box::new(Verdict {
            proposal_id: proposal,
            mode: state.controls.approval.lifecycle_proposal,
            decided_by: ActorRef::User,
            policy_id: command_policy(),
            decision: Decision::Accept,
            reason_ref: None,
            defined_by: at,
        }),
    })
}

/// Innermost command role on the live stack. Closing or unwinding the
/// attempt naturally reveals the outer role, including after replay.
pub(crate) fn scope_role(s: &Session) -> Result<Option<RoleId>, LoopError> {
    let state = s.state();
    for frame in state.context.stack()?.frames().iter().rev() {
        let Some(scope) = state
            .attempts
            .get(frame.attempt_id)
            .and_then(|attempt| state.scopes.get(attempt.scope_id))
        else {
            continue;
        };
        if let ActorRef::Command { template_ref } = scope.goal_authority() {
            let object = s
                .store()
                .get(&verona_store::objects::Digest::from_bytes(
                    *template_ref.digest(),
                ))
                .map_err(SessionError::from)?;
            if let Ok(definition) = serde_json::from_slice::<Definition>(&object.bytes)
                && definition.role.is_some()
            {
                return Ok(definition.role);
            }
        }
    }
    Ok(None)
}
