//! Model-facing tools for detached task delegation (#291, #1371).
use super::{Engine, SessionHandle, children::ChildRole, invalid, lock, storage};
use crate::{
    api::transcript::frozen_identity, controls::ModelOverride, r#loop::LoopSetup,
    prepare::RequestPreamble, session::Session,
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, Weak};
use verona_commands::agent::{AgentModel, AgentName, ModelPin};
use verona_model::id::{MessageId, OperationId, SessionId};
use verona_protocol::event::ErrorInfo;
use verona_provider::request::{PreambleSource, ToolDefinition};
use verona_tools::{
    context::{Progress, ToolContext},
    meta::ToolMeta,
    registry::ToolOrigin,
    result::{ToolError, ToolResult},
    tool::Tool,
};
use verona_types::RoleId;

pub(super) const SPAWN: &str = "child_spawn";
pub(super) const SEND: &str = "child_send";
pub(super) const WAIT: &str = "child_wait";

#[derive(Debug, Clone, Copy)]
enum Action {
    Spawn,
    Send,
    Wait,
}

impl Action {
    const fn name(self) -> &'static str {
        match self {
            Self::Spawn => SPAWN,
            Self::Send => SEND,
            Self::Wait => WAIT,
        }
    }
}

#[derive(Debug)]
struct ChildTool {
    action: Action,
    engine: Engine,
    parent: SessionId,
    description: String,
}

pub(super) fn install(
    engine: &Engine,
    session: &Session,
    setup: &mut LoopSetup,
) -> Result<(), ErrorInfo> {
    let recorded = session
        .epoch()
        .map(|e| crate::controls::read_object::<RequestPreamble>(session, e.preamble_ref))
        .transpose()
        .map_err(storage)?;
    for action in [Action::Spawn, Action::Send, Action::Wait] {
        let name = action.name();
        let source = PreambleSource::ChildTool(name);
        if let Some(saved) = &recorded
            && !saved
                .base
                .tools
                .iter()
                .any(|t| t.source.as_preamble() == Some(source) && t.spec.name() == name)
        {
            continue;
        }
        let tool = ChildTool {
            action,
            engine: engine.clone(),
            parent: session.id(),
            description: match action {
                Action::Spawn => {
                    let names = engine
                        .builder
                        .child_profiles
                        .iter()
                        .flat_map(|s| s.keys().map(AgentName::as_str))
                        .collect::<Vec<_>>();
                    let description = "Start a detached child on a task. Returns its task_id for child_send and child_wait.";
                    if names.is_empty() {
                        description.into()
                    } else {
                        format!(
                            "{description} Available named agents include {}.",
                            names.join(", ")
                        )
                    }
                }
                Action::Send => "Queue a message for one of this session's child tasks.".into(),
                Action::Wait => {
                    "Wait for a child task and return its recorded result and status.".into()
                }
            },
        };
        if recorded.is_none() {
            setup.preamble.base.tools.push(ToolDefinition::function(
                source,
                name,
                tool.description(),
                tool.input_schema(),
            ));
        }
        Arc::make_mut(&mut setup.tools)
            .register(ToolOrigin::Builtin, Arc::new(tool))
            .map_err(storage)?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spawn {
    task: String,
    role: Option<RoleId>,
    agent: Option<AgentName>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Send {
    task_id: MessageId,
    message: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wait {
    task_id: MessageId,
}

/// One child tool's decoded arguments. A malformed value, such as an `agent`
/// that is not an [`AgentName`], fails here as an invalid argument, before
/// any lookup.
enum Arguments {
    Spawn(Spawn),
    Send(Send),
    Wait(Wait),
}

impl Arguments {
    fn decode(action: Action, args: Value) -> Result<Self, ToolError> {
        let decoded = match action {
            Action::Spawn => serde_json::from_value(args).map(Self::Spawn),
            Action::Send => serde_json::from_value(args).map(Self::Send),
            Action::Wait => serde_json::from_value(args).map(Self::Wait),
        };
        decoded.map_err(|error| ToolError::invalid_arguments(error.to_string()))
    }
}

/// The model whose answer requested `operation`.
///
/// The session's settings do not tell, because they may have changed since.
/// A retry of the operation finds the same model.
fn requesting_model(s: &Session, operation: OperationId) -> Result<ModelPin, ErrorInfo> {
    let state = s.state();
    let request = state
        .operations
        .get(operation)
        .and_then(|op| op.origin_invocation_id)
        .and_then(|id| state.invocations.get(id))
        .ok_or_else(|| invalid("the session did not record which model started this agent"))?;
    let (frozen, _, provider) = frozen_identity(s.store(), &request.input).map_err(storage)?;
    Ok(ModelPin {
        provider,
        model: frozen.config.model,
    })
}

#[async_trait]
impl Tool for ChildTool {
    fn name(&self) -> &'static str {
        self.action.name()
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::conservative().with_open_world(false)
    }
    fn input_schema(&self) -> Value {
        let text = json!({"type":"string","minLength":1});
        match self.action {
            Action::Spawn => {
                json!({"type":"object","properties":{"task":text,"role":text,"agent":text},"required":["task"],"additionalProperties":false})
            }
            Action::Send => {
                json!({"type":"object","properties":{"task_id":text,"message":text},"required":["task_id","message"],"additionalProperties":false})
            }
            Action::Wait => {
                json!({"type":"object","properties":{"task_id":text},"required":["task_id"],"additionalProperties":false})
            }
        }
    }

    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled()?;
        let args = Arguments::decode(self.action, args)?;
        let inner = lock(&self.engine.sessions)
            .get(&self.parent)
            .and_then(Weak::upgrade)
            .ok_or_else(|| ToolError::failed("the parent session is no longer active"))?;
        let parent = SessionHandle { inner };
        let id = MessageId::from_uuid(ctx.operation_id().as_uuid());
        let result = self
            .execute(&parent, id, args, ctx)
            .await
            .map_err(|err| ToolError::failed(err.message))?
            .ok_or(ToolError::Cancelled)?;
        Ok(ToolResult::text(result.to_string()).with_structured(result))
    }
}

impl ChildTool {
    async fn execute(
        &self,
        parent: &SessionHandle,
        id: MessageId,
        args: Arguments,
        ctx: &ToolContext,
    ) -> Result<Option<Value>, ErrorInfo> {
        match args {
            Arguments::Spawn(Spawn { task, role, agent }) => {
                let agent = agent
                    .map(|name| {
                        self.engine
                            .builder
                            .child_profiles
                            .as_ref()
                            .and_then(|all| all.get(&name))
                            .ok_or_else(|| invalid(format!("unknown child agent {name}")))
                    })
                    .transpose()?;
                let mut selection = ChildRole::default();
                if let Some(agent) = agent {
                    selection.role = agent.metadata.role.clone();
                    selection.inherit_overrides = agent.metadata.inherit_overrides;
                    let pin = match &agent.metadata.model {
                        None => None,
                        Some(AgentModel::Pin(pin)) => Some(pin.clone()),
                        Some(AgentModel::Parent) => {
                            let operation = ctx.operation_id();
                            Some(
                                parent
                                    .with_writer(move |s| requesting_model(s, operation))
                                    .await?,
                            )
                        }
                    };
                    selection.model = pin.map(|ModelPin { provider, model }| ModelOverride {
                        provider,
                        model,
                        effort: None,
                    });
                }
                if let Some(role) = role {
                    selection.role = role;
                }
                let child = self
                    .engine
                    .spawn_profile(parent, id, task, selection, agent)
                    .await?;
                Ok(Some(json!({"task_id":id,"session_id":child.handle().id()})))
            }
            Arguments::Send(Send { task_id, message }) => {
                let child = self.engine.child_for_task(parent, task_id).await?;
                if ctx.is_cancelled() {
                    return Ok(None);
                }
                let sent = child.send(parent.id(), id, message).await?;
                Ok(Some(json!({"task_id":task_id,"message_id":sent})))
            }
            Arguments::Wait(Wait { task_id }) => {
                let child = self.engine.child_for_task(parent, task_id).await?;
                ctx.report_progress(Progress::new(0.0).with_message("Waiting for child result"));
                let joined = child.join_until(ctx.cancellation().cancelled()).await?;
                Ok(joined.map(|value| json!(value)))
            }
        }
    }
}
