//! What the scheduler settles about a scope tool call before it asks a person
//! (#1453).
//!
//! A person can be asked about such a call twice: whether the tool may run,
//! and whether to make the change (#1460). Neither question is asked for a
//! call that is refused whatever the answer is, such as one with an unknown
//! handle or a cut that does not exist. `check_arguments` leaves scope tools
//! out, because most of their checks need the session.
//!
//! Nothing decided here is final. The session can change until the person
//! answers, so `ScopeCall::propose` makes every check again.

use verona_content::block::ToolCallBlock;
use verona_model::id::{InvocationId, OperationId, ProtocolGroupId};
use verona_skills::scope::ScopedSkill;

use super::patch::Arguments;
use super::{AgentLoop, Effect, LoopError, Refusal, RequestSource, SchedulerConfig};
use crate::r#loop::LoopSetup;
use crate::scope_tools::{self, Command, ScopeCall};

/// A scope tool call and its place in the response.
#[derive(Clone, Copy)]
pub(super) struct ScopeStep {
    command: Command,
    group: Option<ProtocolGroupId>,
    /// Why this response may not make the change, whatever its arguments are.
    second_change: Option<&'static str>,
}

impl ScopeStep {
    pub(super) fn command(self) -> Command {
        self.command
    }

    pub(super) fn second_change(self) -> Option<&'static str> {
        self.second_change
    }

    pub(super) fn call<'a>(
        self,
        setup: &LoopSetup,
        scheduler: &'a SchedulerConfig,
        call: &'a ToolCallBlock,
        skill: Option<ScopedSkill>,
        invocation: InvocationId,
        operation: OperationId,
    ) -> ScopeCall<'a> {
        ScopeCall {
            command: self.command,
            skill,
            call,
            invocation,
            operation,
            group: self.group,
            goals_readable: scope_tools::goals_readable(setup),
            checkpoints: &scheduler.scope_checkpoints,
        }
    }
}

impl AgentLoop {
    /// The step that `calls[index]` takes, if it calls a scope tool. `first`
    /// is the one call of the response that may change the context.
    pub(super) fn scope_step(
        &self,
        calls: &[ToolCallBlock],
        index: usize,
        first: Option<usize>,
        group: Option<ProtocolGroupId>,
    ) -> Option<ScopeStep> {
        let call = &calls[index];
        let command = scope_tools::command(&self.setup, call.name.as_str())?;
        let first = first.filter(|i| *i != index && command.changes_context(&call.arguments));
        let second_change = first.map(|first| {
            if command == Command::Enter && calls[first].name == call.name {
                "A response can enter only one scope."
            } else {
                "This response requested another scope transition on the same context. Propose this change after seeing its outcome."
            }
        });
        Some(ScopeStep {
            command,
            group,
            second_change,
        })
    }

    /// Refuses a scope tool call that a person would be asked to allow, if it
    /// is refused whatever the answer is.
    pub(super) fn refuse_unasked(
        &self,
        source: RequestSource<'_>,
        checked: &mut Arguments,
        call: &ToolCallBlock,
        invocation: InvocationId,
        operation: OperationId,
    ) -> Result<(), LoopError> {
        if checked.denied.is_none()
            && checked.decision.effect == Effect::Ask
            && let Some(step) = source.scope()
        {
            checked.denied = self.scope_refusal(step, call, invocation, operation)?;
        }
        Ok(())
    }

    /// The refusal that no answer from a person can change. Its text is the
    /// one that the call would get after a yes.
    fn scope_refusal(
        &self,
        step: ScopeStep,
        call: &ToolCallBlock,
        invocation: InvocationId,
        operation: OperationId,
    ) -> Result<Option<Refusal>, LoopError> {
        if let Some(reason) = step.second_change {
            return Ok(Some(Refusal::other(reason)));
        }
        let skill = match self.scoped_skill(call) {
            Ok(skill) => skill,
            Err(reason) => return Ok(Some(Refusal::Other(reason))),
        };
        let refused = step
            .call(
                &self.setup,
                &self.scheduler,
                call,
                skill,
                invocation,
                operation,
            )
            .refused(&self.session)?;
        Ok(refused.map(Refusal::Other))
    }
}
