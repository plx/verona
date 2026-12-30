//! Model-facing scope tools and scope-result materialization (#113, #657).

pub mod materialize;

pub(crate) mod cost;
mod cuts;
mod goals;
mod inputs;
mod lifecycle;
mod opening;
mod raise;
mod records;
mod retry;
mod trace;

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use serde_json::{Value, json};
use verona_provider::request::{PreambleSource, SystemBlock, ToolDefinition};
use verona_tools::context::ToolContext;
use verona_tools::meta::ToolMeta;
use verona_tools::registry::{RegistryError, ToolOrigin, ToolRegistry};
use verona_tools::result::{ToolError, ToolResult};
use verona_tools::tool::Tool;
use verona_types::BuiltinTool;

use crate::r#loop::LoopSetup;
use crate::prepare::RequestPreamble;

pub(crate) use goals::readable as goals_readable;
pub(crate) use inputs::{commit_inputs, notice, shown_inputs};
pub(crate) use lifecycle::{ScopeCall, separate_decision};
pub(crate) use opening::{Openings, contract_text};
pub(crate) use records::artifacts;

/// Instructions supplied in the epoch that advertises the scope tools.
pub const SCOPE_GUIDANCE: &str = "Use scope_enter to open a subtask with a clear goal and success criteria. Its reply gives the attempt handle and goal brief. Work normally inside the scope. Use scope_finish to close the current attempt and tell the parent what it needs to continue. A rejected finish leaves the attempt open so you can revise it. Use scope_succeed to revise your current goal in place and keep the work so far. Use scope_retry for another try at the same goal. Ask scope_rewind or scope_fold for the offered cuts before choosing one.";

/// The source of the system block that holds [`SCOPE_GUIDANCE`].
pub(crate) const SCOPE_GUIDANCE_SOURCE: PreambleSource<'static> =
    PreambleSource::Block("scope-guidance");

/// [`SCOPE_GUIDANCE`] without the sentences about a tool that is not declared.
/// A sentence that names no tool belongs to the one before it.
pub(crate) fn scope_guidance(declared: impl Fn(&str) -> bool) -> String {
    let mut keep = false;
    let sentences = SCOPE_GUIDANCE.split_inclusive(". ").filter(|sentence| {
        let mut named = COMMANDS
            .iter()
            .map(Tool::name)
            .filter(|tool| sentence.contains(tool))
            .peekable();
        if named.peek().is_some() {
            keep = named.all(&declared);
        }
        keep
    });
    sentences.collect::<String>().trim_end().to_owned()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Enter,
    Finish,
    Succeed,
    Retry,
    Rewind,
    Fold,
    Raise,
    Note,
    Export,
}

const COMMANDS: [Command; 9] = [
    Command::Enter,
    Command::Finish,
    Command::Retry,
    Command::Rewind,
    Command::Fold,
    Command::Raise,
    Command::Note,
    Command::Export,
    Command::Succeed,
];

static TOOLS: LazyLock<Vec<(Command, Arc<dyn Tool>)>> = LazyLock::new(|| {
    COMMANDS
        .into_iter()
        .map(|command| -> (Command, Arc<dyn Tool>) { (command, Arc::new(command)) })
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
        for (_, tool) in TOOLS.iter() {
            registry.register(ToolOrigin::Builtin, Arc::clone(tool))?;
        }
        self.preamble.declare_scope_tools();
        Ok(self)
    }
}

impl RequestPreamble {
    /// Advertises scope operations and their guidance.
    /// [`LoopSetup::with_scope_tools`] does this for the setup's own preamble.
    /// Call it once on another preamble that is used with that setup, such as
    /// a child's (#1294).
    pub fn declare_scope_tools(&mut self) {
        for (command, _) in TOOLS.iter() {
            self.base.tools.push(ToolDefinition::function(
                PreambleSource::Tool(command.name()),
                command.name(),
                command.description(),
                command.input_schema(),
            ));
        }
        self.base
            .system
            .push(SystemBlock::new(SCOPE_GUIDANCE_SOURCE, SCOPE_GUIDANCE));
    }

    /// Entry and dispatch must agree on which registered scope operation
    /// the epoch can actually call. A matching spelling alone cannot grant
    /// lifecycle authority (#1596).
    pub(crate) fn scope_command(&self, tools: &ToolRegistry, name: &str) -> Option<Command> {
        if !self.tool_names().any(|advertised| advertised == name) {
            return None;
        }
        let registered = tools.get(name)?;
        TOOLS
            .iter()
            .find(|(_, tool)| Arc::ptr_eq(registered.tool(), tool))
            .map(|(command, _)| *command)
    }
}

pub(crate) fn command(setup: &LoopSetup, name: &str) -> Option<Command> {
    setup.preamble.scope_command(&setup.tools, name)
}

impl Command {
    pub(crate) fn changes_context(self, arguments: &Value) -> bool {
        match self {
            Self::Note | Self::Export => false,
            Self::Rewind | Self::Fold => arguments.get("cut").is_some(),
            Self::Succeed => !self.reads_goal(arguments),
            Self::Enter | Self::Finish | Self::Retry | Self::Raise => true,
        }
    }
}

// Finish and fold both author the optional first-hand rung (#664).
fn headline_schema() -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "description": "One nonblank line to save alongside the result."
    })
}

// Entering a scope and revising its goal state a goal in the same way.
fn goal_properties() -> Value {
    json!({
        "goal":{"type":"string","minLength":1}, "brief":{"type":"string","minLength":1},
        "signal_hints":{"type":"array","items":{"type":"string","minLength":1}},"outcome_contract":{"anyOf":[{"type":"object"},{"type":"boolean"}]}
    })
}

#[async_trait]
impl Tool for Command {
    fn name(&self) -> &'static str {
        match self {
            Self::Enter => BuiltinTool::ScopeEnter.name(),
            Self::Finish => BuiltinTool::ScopeFinish.name(),
            Self::Succeed => BuiltinTool::ScopeSucceed.name(),
            Self::Retry => BuiltinTool::ScopeRetry.name(),
            Self::Rewind => BuiltinTool::ScopeRewind.name(),
            Self::Fold => BuiltinTool::ScopeFold.name(),
            Self::Raise => BuiltinTool::ScopeRaise.name(),
            Self::Note => BuiltinTool::ScopeNote.name(),
            Self::Export => BuiltinTool::ScopeExport.name(),
        }
    }

    fn description(&self) -> &'static str {
        match self {
            Self::Note => {
                "Record a reusable discovery, limitation, or rejected alternative for the current attempt. Optionally attach metadata."
            }
            Self::Export => {
                "Record an artifact or runtime capability produced by this attempt. Supply its kind and a descriptor of its contents, dependencies and lifetime."
            }

            Self::Raise => {
                "Report a finding beyond the current goal. Give the signal kind and finding. The harness selects a receiving ancestor, or escalates to the user. You may request an ancestor by its opening handle, which still names it after a compaction. An unknown handle is refused with a list of the open ones."
            }

            Self::Rewind => {
                "Ask with no cut for offered positions, then pass an offered cut and optional lessons to abandon a line of work and resume there."
            }
            Self::Fold => {
                "Ask with no cut for offered positions, then pass an offered cut, a goal, and optional narrative or structured outcome to replace that range with a retroactive scope result. To show a trace, set rung to trace and name the tool call IDs that worked and any recorded note IDs that explain the dead ends."
            }

            Self::Retry => {
                "Start a fresh attempt of the same goal. By default retry the current attempt from its opening. For an earlier closed attempt, give its handle and choose result to replace its visible result, or head to begin a fresh try here. A compaction can remove that result, and then only head works. An attempt keeps its handle through a compaction. Provide any lessons that should survive."
            }
            Self::Enter => {
                "Open a nested attempt. Give its full goal, including success criteria. Optionally supply a shorter brief and a JSON Schema for the structured outcome."
            }
            Self::Succeed => {
                "Revise the current model-created goal while keeping the work so far. Give the new full goal and success criteria, including any brief, signal hints and outcome schema that should apply. The prior attempt ends and its grants expire. To read the full goal of an open attempt instead, give only its handle as attempt. That changes nothing."
            }
            Self::Finish => {
                "Close the current attempt and replace its region with the outcome. Supply a narrative, structured data, both, or neither as the goal and outcome contract require."
            }
        }
    }

    fn input_schema(&self) -> Value {
        match self {
            Self::Note => {
                json!({"type":"object","properties":{"text":{"type":"string","minLength":1},"metadata":{"type":"object"}},"required":["text"],"additionalProperties":false})
            }
            Self::Export => {
                json!({"type":"object","properties":{"kind":{"type":"string","minLength":1},"descriptor":{"type":"object"}},"required":["kind","descriptor"],"additionalProperties":false})
            }

            Self::Raise => {
                json!({"type":"object","properties":{"kind":{"type":"string","minLength":1},"finding":{"type":"string","minLength":1},"requested_receiver":{"type":"string"}},"required":["kind","finding"],"additionalProperties":false})
            }

            Self::Rewind => {
                json!({"type":"object","properties":{"cut":{"type":"string"},"lessons":{"type":"string"}},"additionalProperties":false})
            }
            Self::Fold => {
                json!({"type":"object","properties":{
                    "cut":{"type":"string"},"goal":{"type":"string","minLength":1},
                    "narrative":{"type":"string"},"structured":{},"headline":headline_schema(),
                    "rung":{"enum":["result","trace"]},
                    "trace_calls":{"type":"array","uniqueItems":true,"items":{"type":"string"}},
                    "stated_notes":{"type":"array","uniqueItems":true,"items":{"type":"string"}}
                },"dependentRequired":{"cut":["goal"],"headline":["cut"]},"additionalProperties":false})
            }

            Self::Retry => {
                json!({"type":"object","properties":{"attempt":{"type":"string"},"placement":{"enum":["resume","result","head"]},"lessons":{"type":"string"}},"additionalProperties":false})
            }
            Self::Enter => {
                json!({"type":"object","properties":goal_properties(),"required":["goal"],"additionalProperties":false})
            }
            // Either `goal` or `attempt` is required, which the call checks. Not
            // every provider accepts an `anyOf` at the top of a schema.
            Self::Succeed => {
                let mut properties = goal_properties();
                properties["attempt"] = json!({
                    "type": "string",
                    "description": "The handle of an open attempt, to read its full goal. Give nothing else."
                });
                json!({"type":"object","properties":properties,"additionalProperties":false})
            }
            Self::Finish => json!({"type":"object","properties":{
                "narrative":{"type":"string"},"structured":{},"headline":headline_schema()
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
