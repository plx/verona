//! Model-facing scope tools and scope-result materialization (#113).

pub mod materialize;

mod inputs;
mod lifecycle;

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use serde_json::{Value, json};
use verona_provider::request::{SystemBlock, ToolDefinition};
use verona_tools::context::ToolContext;
use verona_tools::meta::ToolMeta;
use verona_tools::registry::{RegistryError, ToolOrigin};
use verona_tools::result::{ToolError, ToolResult};
use verona_tools::tool::Tool;

use crate::r#loop::LoopSetup;

pub(crate) use inputs::{show_inputs, shown_inputs};
pub(crate) use lifecycle::ScopeCall;

/// Instructions supplied in the epoch that advertises the scope tools.
pub const SCOPE_GUIDANCE: &str = "Use scope_enter to open a subtask with a clear goal and success criteria. Its reply gives the attempt handle and goal brief. Work normally inside the scope. Use scope_finish to close the current attempt and tell the parent what it needs to continue. A rejected finish leaves the attempt open so you can revise it.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Enter,
    Finish,
}

const COMMANDS: [Command; 2] = [Command::Enter, Command::Finish];

static TOOLS: LazyLock<Vec<(Command, Arc<dyn Tool>)>> = LazyLock::new(|| {
    COMMANDS
        .into_iter()
        .map(|command| (command, Arc::new(command) as Arc<dyn Tool>))
        .collect()
});

impl LoopSetup {
    /// Registers and advertises scope operations, with guidance in the epoch
    /// preamble. Call before starting a new scope-enabled session and when
    /// reopening one. An existing epoch keeps its original preamble.
    ///
    /// # Errors
    ///
    /// Returns the conflicting name when a registered tool already owns it.
    pub fn with_scope_tools(mut self) -> Result<Self, RegistryError> {
        let registry = Arc::make_mut(&mut self.tools);
        for (command, tool) in TOOLS.iter() {
            registry.register(ToolOrigin::Builtin, tool.clone())?;
            self.preamble.0.tools.push(ToolDefinition::function(
                format!("preamble:tool:{}", command.name()),
                command.name(),
                command.description(),
                command.input_schema(),
            ));
        }
        self.preamble
            .0
            .system
            .push(SystemBlock::new("preamble:scope-guidance", SCOPE_GUIDANCE));
        Ok(self)
    }
}

pub(crate) fn command(setup: &LoopSetup, name: &str) -> Option<Command> {
    if !setup
        .preamble
        .tool_names()
        .any(|advertised| advertised == name)
    {
        return None;
    }
    let registered = setup.tools.get(name)?;
    TOOLS
        .iter()
        .find(|(_, tool)| Arc::ptr_eq(registered.tool(), tool))
        .map(|(command, _)| *command)
}

#[async_trait]
impl Tool for Command {
    fn name(&self) -> &'static str {
        match self {
            Self::Enter => "scope_enter",
            Self::Finish => "scope_finish",
        }
    }

    fn description(&self) -> &'static str {
        match self {
            Self::Enter => {
                "Open a nested attempt. Give its full goal, including success criteria. Optionally supply a shorter brief and a JSON Schema for the structured outcome."
            }
            Self::Finish => {
                "Close the current attempt and replace its region with the outcome. Supply a narrative, structured data, both, or neither as the goal and outcome contract require."
            }
        }
    }

    fn input_schema(&self) -> Value {
        match self {
            Self::Enter => json!({"type":"object","properties":{
                "goal":{"type":"string","minLength":1}, "brief":{"type":"string","minLength":1},
                "outcome_contract":{"anyOf":[{"type":"object"},{"type":"boolean"}]}
            },"required":["goal"],"additionalProperties":false}),
            Self::Finish => json!({"type":"object","properties":{
                "narrative":{"type":"string"},"structured":{}
            },"additionalProperties":false}),
        }
    }

    fn meta(&self) -> ToolMeta {
        ToolMeta::conservative().with_open_world(false)
    }

    async fn call(&self, _: &ToolContext, _: Value) -> Result<ToolResult, ToolError> {
        Err(ToolError::failed(
            "Scope tools require a session scheduler.",
        ))
    }
}

#[cfg(test)]
mod tests;
