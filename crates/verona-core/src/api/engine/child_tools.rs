//! Model-facing tools for detached task delegation (#291).
use super::{
    Engine, SessionHandle,
    children::{ChildRole, Profile},
    invalid, lock, storage,
};
use crate::{
    controls::ModelOverride, r#loop::LoopSetup, prepare::RequestPreamble, session::Session,
};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, Weak};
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

#[derive(Debug, Clone, Copy)]
enum Action {
    Spawn,
    Send,
    Wait,
}

impl Action {
    const fn name(self) -> &'static str {
        match self {
            Self::Spawn => "child_spawn",
            Self::Send => "child_send",
            Self::Wait => "child_wait",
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
                        .flat_map(|s| s.keys().cloned())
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
    role: Option<String>,
    agent: Option<String>,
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
        let inner = lock(&self.engine.sessions)
            .get(&self.parent)
            .and_then(Weak::upgrade)
            .ok_or_else(|| ToolError::failed("the parent session is no longer active"))?;
        let parent = SessionHandle { inner };
        let operation: OperationId = ctx
            .operation_id()
            .parse()
            .map_err(|_| ToolError::failed("child tool needs an engine operation ID"))?;
        let id = MessageId::from_uuid(operation.as_uuid());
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
        args: Value,
        ctx: &ToolContext,
    ) -> Result<Option<Value>, ErrorInfo> {
        match self.action {
            Action::Spawn => {
                let Spawn { task, role, agent } =
                    serde_json::from_value(args).map_err(|e| invalid(e.to_string()))?;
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
                    selection.model = agent.metadata.model.as_ref().map(|pin| ModelOverride {
                        provider: pin.provider.to_string(),
                        model: pin.model.to_string(),
                        effort: None,
                    });
                }
                if let Some(role) = role {
                    selection.role = role.into();
                }
                let profile = agent.map(|agent| Profile {
                    name: agent.name.clone(),
                    reference: agent.reference.clone(),
                    prompt: agent.prompt.clone(),
                    tools: agent.metadata.tools.clone(),
                });
                let child = self
                    .engine
                    .spawn_profile(parent, id, task, selection, profile)
                    .await?;
                Ok(Some(json!({"task_id":id,"session_id":child.handle().id()})))
            }
            Action::Send => {
                let Send { task_id, message } =
                    serde_json::from_value(args).map_err(|e| invalid(e.to_string()))?;
                let child = self.engine.child_for_task(parent, task_id).await?;
                if ctx.is_cancelled() {
                    return Ok(None);
                }
                let sent = child.send(parent.id(), id, message).await?;
                Ok(Some(json!({"task_id":task_id,"message_id":sent})))
            }
            Action::Wait => {
                let Wait { task_id } =
                    serde_json::from_value(args).map_err(|e| invalid(e.to_string()))?;
                let child = self.engine.child_for_task(parent, task_id).await?;
                ctx.report_progress(Progress::new(0.0).with_message("Waiting for child result"));
                let joined = child.join_until(ctx.cancellation().cancelled()).await?;
                Ok(joined.map(|value| json!(value)))
            }
        }
    }
}
