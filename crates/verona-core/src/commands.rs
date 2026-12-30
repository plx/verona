//! Run registered command templates as user-authorized scopes (data model spec 11.4, #279, #1596).

use crate::{
    capabilities::{ManualBindingError, command_manuals},
    controls::{SettingsError, read_object},
    inputs::Incoming,
    r#loop::LoopError,
    prepare::{RequestPreamble, commands::CommandPreview, packages::FreezeError},
    session::{EventDraft, Session, SessionError},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use verona_commands::command::{
    Command, RenderedCommand,
    typed::{CommandCaller, CommandPlacement},
};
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
use verona_tools::{registry::ToolRegistry, validate::NativeSchema};
use verona_types::{
    Blake3Digest, BuiltinTool, RoleId,
    error::ErrorChain,
    resource::{ManualSelection, ResourceLabel, ResourceName},
};

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename = "verona_command_template")]
struct Definition {
    /// Include the original source, including grant declarations and the contract.
    source: String,
    template: TemplateRef,
    role: Option<RoleId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    typed: Option<TypedEvidence>,
}

/// The exact inputs and expansion are protected session evidence. None of
/// the digests in this record are new object-store edges. The selected
/// package files are retained by the originating epoch.
#[derive(Serialize, Deserialize)]
struct TypedEvidence {
    label: ResourceLabel,
    revision: Blake3Digest,
    package_revision: Blake3Digest,
    caller: CommandCaller,
    placement: CommandPlacement,
    parameters: serde_json::Value,
    parameter_schema: SchemaIdentity,
    prompt: String,
    goal: String,
    manuals: Vec<ManualSelection>,
    result_contract: Option<SchemaIdentity>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SchemaIdentity {
    pub(crate) label: ResourceLabel,
    pub(crate) revision: Blake3Digest,
}

impl From<&NativeSchema> for SchemaIdentity {
    fn from(schema: &NativeSchema) -> Self {
        Self {
            label: schema.label().clone(),
            revision: schema.revision(),
        }
    }
}

/// A native scope reuses the declared contract saved at entry, even after
/// a retry, an epoch rebuild or a subsequent change to the installed file.
pub(crate) fn typed_outcome(
    session: &Session,
    scope: &Scope,
) -> Result<Option<SchemaIdentity>, SettingsError> {
    let ActorRef::Command { template_ref } = scope.goal_authority() else {
        return Ok(None);
    };
    let definition: Definition = read_object(session, *template_ref)?;
    Ok(definition.typed.and_then(|record| record.result_contract))
}

/// A requested rule becomes active only with explicit client authorization.
/// The model's grant index expires it at attempt closure.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
                .get(grant.permits_ref.as_digest())
                .map_err(SessionError::from)?;
            if serde_json::from_slice::<Self>(&object.bytes)
                .is_ok_and(|r| r.command_tool == BuiltinTool::ScopeFinish.name())
            {
                return Ok(Some(grant.permits_ref));
            }
        }
        Ok(None)
    }
}

pub(crate) struct Prepared {
    definition: Definition,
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
    #[error(transparent)]
    Packages(#[from] FreezeError),
    #[error(transparent)]
    Manual(#[from] ManualBindingError),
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
        .map_err(|e| ErrorChain::new(&e).to_string())?;
        Self::checked(definition.source(), rendered, grants, None)
    }

    pub(crate) fn typed(
        caller: CommandCaller,
        placement: CommandPlacement,
        preview: &CommandPreview,
        grants: Vec<ResourceName>,
    ) -> Result<Self, String> {
        let command = preview.command();
        let declaration = command.definition();
        // The invoking host authenticates the caller again. A checked
        // preview must never become a transferable approval.
        declaration
            .authorize(caller, placement)
            .map_err(|error| ErrorChain::new(&error).to_string())?;
        if preview.caller() != caller {
            return Err("the command preview belongs to a different caller".into());
        }
        let rendered = RenderedCommand {
            goal: preview.goal().to_owned(),
            template: command.template().clone(),
            capabilities: Vec::new(),
            tool_grants: declaration
                .tool_grants()
                .iter()
                .map(ToString::to_string)
                .collect(),
            role: declaration.role().cloned(),
            result_contract: command
                .outcome()
                .map(|contract| contract.canonical().clone()),
        };
        let typed = TypedEvidence {
            label: declaration.label().clone(),
            revision: command.revision(),
            package_revision: command.package_revision(),
            caller,
            placement,
            parameters: preview.parameters().clone(),
            parameter_schema: command.parameters().into(),
            prompt: preview.prompt().to_owned(),
            goal: preview.goal().to_owned(),
            manuals: command.manuals().to_vec(),
            result_contract: command.outcome().map(SchemaIdentity::from),
        };
        Self::checked(
            declaration.source(),
            rendered,
            grants.into_iter().map(Into::into).collect(),
            Some(typed),
        )
    }

    fn checked(
        source: &str,
        rendered: RenderedCommand,
        grants: Vec<String>,
        typed: Option<TypedEvidence>,
    ) -> Result<Self, String> {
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
            definition: Definition {
                source: source.to_owned(),
                template: rendered.template.clone(),
                role: rendered.role.clone(),
                typed,
            },
            rendered,
            grants,
        })
    }

    fn loads(
        &self,
        preamble: &RequestPreamble,
        tools: &ToolRegistry,
    ) -> Result<Vec<ObjectRef>, EnterError> {
        if preamble.scope_command(tools, BuiltinTool::ScopeFinish.name())
            != Some(crate::scope_tools::Command::Finish)
        {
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
        let mut loads = if self.rendered.result_contract.is_some() {
            self.loads(preamble, tools)?
        } else {
            Vec::new()
        };
        if let Some(typed) = &self.definition.typed {
            let packages = preamble
                .load_packages(session.store())?
                .ok_or_else(|| EnterError::Invalid("this epoch has no native packages".into()))?;
            if packages.revision(&typed.label.package) != Some(typed.package_revision) {
                return Err(EnterError::Invalid(
                    "the command preview does not match this epoch".into(),
                ));
            }
            if typed.placement == CommandPlacement::Prompt {
                let source = session.put_json(&self.definition)?;
                session.receive_input(&Incoming::expansion(&typed.prompt, source))?;
                return Ok(());
            }
            loads.extend(command_manuals(
                session,
                &packages,
                &typed.label,
                &typed.manuals,
            )?);
        }
        let contract = self
            .rendered
            .result_contract
            .as_ref()
            .ok_or_else(|| EnterError::Invalid("missing command scope contract".into()))?;
        self.enter_scope(session, contract, loads)
    }

    fn enter_scope(
        &self,
        session: &mut Session,
        contract: &serde_json::Value,
        loads: Vec<ObjectRef>,
    ) -> Result<(), EnterError> {
        let template_ref = session.put_json(&self.definition)?;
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
        let prompt = self
            .definition
            .typed
            .as_ref()
            .map_or(&self.rendered.goal, |typed| &typed.prompt);
        // User-authored work stays in the user role. The first request
        // includes a separate goal exactly once when it differs.
        let goal = (prompt != &self.rendered.goal)
            .then(|| (Item::text(Role::User, &self.rendered.goal), goal_ref));
        let mut initial = Vec::new();
        for (item, source) in goal.into_iter().chain([
            (Item::text(Role::User, prompt), template_ref),
            (
                Item::text(
                    Role::System,
                    crate::scope_tools::contract_text("command", contract),
                ),
                contract_ref,
            ),
        ]) {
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
                .get(template_ref.as_digest())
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
