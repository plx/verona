//! Reading the full goal of an open scope, which a brief can stand for (#1363).
//!
//! The working context shows the brief by default, and the full statement can
//! be loaded when needed (spec 6.1). `scope_succeed` sets a goal, so the same
//! tool reads one: a call with only `attempt` returns the goal of that attempt
//! and changes nothing.

use super::Command;
use super::lifecycle::{DraftError, ScopeCall};
use super::opening::{goal_text, scope_of};
use super::retry::{handles, named, open_handles};
use crate::r#loop::LoopSetup;
use crate::session::Session;
use serde_json::Value;
use verona_model::transition::TransitionError;
use verona_provider::request::ToolSpec;
use verona_tools::result::ToolResult;
use verona_tools::tool::Tool;

impl Command {
    /// Whether a call with these arguments asks for a goal. It never revises
    /// one, whatever else it holds.
    pub(crate) fn reads_goal(self, arguments: &Value) -> bool {
        self == Self::Succeed && arguments.get("attempt").is_some()
    }
}

/// Whether this epoch tells the model that it can read a goal. An epoch from
/// before #1363 keeps a `scope_succeed` without `attempt`, and a restricted
/// child can lack the tool.
pub(crate) fn readable(setup: &LoopSetup) -> bool {
    let tool = Command::Succeed.name();
    super::command(setup, tool).is_some()
        && setup.preamble.base.tools.iter().any(|declared| {
            matches!(&declared.spec, ToolSpec::Function { name, input_schema, .. }
                if name == tool && input_schema["properties"].get("attempt").is_some())
        })
}

/// Tells the model how to read the full goal of the attempt that `handle`
/// names.
pub(super) fn how_to_read(handle: &str) -> String {
    format!(
        "Call {} with only {{\"attempt\":\"{handle}\"}} to read its full goal.",
        Command::Succeed.name()
    )
}

impl ScopeCall<'_> {
    /// The full goal of the open attempt that the call names.
    pub(super) fn read_goal(&self, s: &Session) -> Result<ToolResult, DraftError> {
        let args = &self.call.arguments;
        if args.as_object().is_some_and(|args| args.len() > 1) {
            return Err(DraftError::Refuse(
                "Give only attempt to read a goal. Leave attempt out to revise the current goal."
                    .into(),
            ));
        }
        let handle = args["attempt"]
            .as_str()
            .ok_or_else(|| DraftError::Refuse("Supply the attempt handle as a string.".into()))?;
        let id = named(s, handle)?;
        let state = s.state();
        if !state.context.stack()?.is_open(id) {
            let open = open_handles(s, &handles(s))?;
            return Err(DraftError::Refuse(format!(
                "Attempt {handle} is closed. {open}"
            )));
        }
        let attempt = state
            .attempts
            .get(id)
            .ok_or(TransitionError::MalformedAttempt(id))?;
        let scope = scope_of(state, attempt)?;
        let goal =
            goal_text(s, scope, scope.goal_ref()).map_err(|e| DraftError::Engine(Box::new(e)))?;
        Ok(ToolResult::text(format!(
            "Attempt {handle} is open. Its full goal:\n{goal}"
        )))
    }
}
