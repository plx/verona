//! Script calls re-enter ordinary tool scheduling without creating extra
//! provider call/result groups or granting the interpreter tool handles (#280).

use std::{borrow::Cow, sync::Arc};

use verona_provider::request::{PreambleSource, ToolDefinition, ToolSpec};
use verona_script::{
    HostReply, Limits, Runtime,
    stubs::{StubFingerprint, ToolStubs},
    tools::{self, Batch},
};
use verona_tools::registry::{RegistryError, ToolOrigin};
use verona_types::{BuiltinTool, ParseDigestError, ToolCallId};

use super::{
    AgentLoop, Authorizer, End, ExecutionResult, InvocationId, LoopError, Observations,
    OperationId, Pending, Refusal, Resolution, Resolved, ResultContext, ScheduleError, Spiller,
    ToolCallBlock, ToolError, ToolResult, TurnPolicy, Value, redact, scope_tools, tool_outcome,
};
use crate::{r#loop::LoopSetup, prepare::RequestPreamble};

/// The id of the call at `index` among the tool calls that the script of
/// operation `parent` makes, counted across all its batches.
///
/// A script, not a model, makes these calls, so the harness mints their ids
/// here, for `AgentLoop::script_calls`: `script:`, the parent operation's
/// id, `:` and the index. The calls and their results stay out of the
/// provider's call and result pairs.
fn script_call_id(parent: OperationId, index: usize) -> ToolCallId {
    ToolCallId::new(format!("script:{parent}:{index}"))
}

// The script tools and stub fingerprint an epoch recorded, read from the
// source of its `run_script` definition.
fn selection(
    preamble: &RequestPreamble,
) -> Result<Option<(&str, StubFingerprint)>, ParseDigestError> {
    for definition in &preamble.base.tools {
        if definition.spec.name() == BuiltinTool::RunScript.name()
            && let Some(PreambleSource::Script { tool, stubs }) = definition.source.as_preamble()
        {
            return Ok(Some((tool, stubs.parse()?)));
        }
    }
    Ok(None)
}

impl LoopSetup {
    /// Opt in to `run_script` and `script_tools` after selecting ordinary
    /// tools, before opening the session. Supply the same setup on reopen.
    /// Script calls cannot change scopes, load capabilities, prompt the
    /// user, update the session plan or start another script.
    ///
    /// # Errors
    /// Returns a name collision or an invalid script declaration.
    pub fn with_scripts(
        mut self,
        runtime: impl Runtime + 'static,
        limits: Limits,
    ) -> Result<Self, ScheduleError> {
        let mut selected = self.tools.as_ref().clone();
        for name in self.tools.names() {
            if !self.script_target(name) {
                selected.unregister(name);
            }
        }
        let stubs = ToolStubs::from_registry(&selected)?;
        let fingerprint = stubs.fingerprint().to_string();
        for tool in tools::tools(runtime, limits, stubs) {
            let name = tool.name();
            if self.preamble.tool_names().any(|n| n == name) {
                return Err(RegistryError::Duplicate {
                    name: name.into(),
                    existing: ToolOrigin::Builtin,
                    new: ToolOrigin::Builtin,
                }
                .into());
            }
            self.preamble.base.tools.push(ToolDefinition::function(
                PreambleSource::Script {
                    tool: name,
                    stubs: &fingerprint,
                },
                name,
                tool.description(),
                tool.input_schema(),
            ));
            Arc::make_mut(&mut self.tools).register(ToolOrigin::Builtin, tool)?;
        }
        Ok(self)
    }

    // An old epoch must not gain declarations from a newly assembled
    // registry. Preserve its recorded preamble and withhold both handles.
    pub(crate) fn restrict_scripts(&mut self, frozen: &RequestPreamble) {
        if !matches!((selection(&self.preamble), selection(frozen)),
            (Ok(current), Ok(saved)) if current == saved)
        {
            let tools = Arc::make_mut(&mut self.tools);
            tools.unregister(BuiltinTool::RunScript.name());
            tools.unregister(BuiltinTool::ScriptTools.name());
        }
    }

    fn script_target(&self, name: &str) -> bool {
        // Script replies cannot settle a native mode's checked result.
        // Recheck the live binding even when resuming an older stub.
        if self
            .tools
            .get(name)
            .is_some_and(|tool| tool.native_mode().is_some())
        {
            return false;
        }
        !matches!(
            BuiltinTool::from_name(name),
            Some(BuiltinTool::RunScript | BuiltinTool::ScriptTools | BuiltinTool::SubmitPlan | BuiltinTool::CallTool | BuiltinTool::ToolSearch | BuiltinTool::LoadSkill | BuiltinTool::UpdatePlan | BuiltinTool::AskUser)
        ) && scope_tools::command(self, name).is_none()
            && self.preamble.base.tools.iter().any(|tool| {
                matches!(&tool.spec, ToolSpec::Function { name: offered, .. } if offered == name)
            })
    }
}

#[derive(Default)]
pub(super) struct Effects {
    pub(super) operations: Vec<OperationId>,
    pub(super) edited: bool,
}

enum Yield {
    Finished(Result<ToolResult, ToolError>),
    Calls(Batch),
    Timeout,
}

impl AgentLoop {
    pub(super) fn is_script(&self, op: &Pending<'_>) -> bool {
        op.denied.is_none()
            && op.call.name.as_str() == BuiltinTool::RunScript.name()
            && self.has_frozen_builtin(BuiltinTool::RunScript.name())
            && matches!(selection(&self.setup.preamble), Ok(Some(_)))
    }

    pub(super) async fn run_script(
        &mut self,
        op: &mut Pending<'_>,
        invocation: InvocationId,
        policy: &TurnPolicy,
        spiller: &Spiller,
    ) -> Result<(ExecutionResult, Effects), LoopError> {
        let registry = Arc::clone(&self.setup.tools);
        let timeout = self.scheduler.execution_timeout(&registry, op);
        let mut remaining = timeout;
        let mut calls = tools::connect(&mut op.context, timeout);
        let running = registry.try_call(
            BuiltinTool::RunScript.name(),
            &op.context,
            op.call.arguments.clone(),
        );
        tokio::pin!(running);
        let mut effects = Effects::default();
        let mut input = TurnPolicy {
            observations: policy.observations,
            local_search: policy.local_search,
            // Native calls must also satisfy the generating request's
            // contract before hooks, independently of the final stub check.
            presented: Box::new(policy.presented.for_script()),
        };
        let (result, end) = loop {
            // Meter only active interpreter time here. Host operations have
            // their own deadlines. Session and scope clocks run through both.
            let started = tokio::time::Instant::now();
            let step = async {
                if remaining.is_zero() {
                    return Yield::Timeout;
                }
                tokio::select! {
                    result = &mut running => Yield::Finished(result),
                    Some(batch) = calls.recv() => Yield::Calls(batch),
                    () = tokio::time::sleep(remaining) => Yield::Timeout,
                }
            };
            let value = self
                .steering
                .wait(&mut self.session, Some(invocation), step)
                .await;
            remaining = remaining.saturating_sub(started.elapsed());
            match value {
                None => {
                    Self::cancel_running(&mut self.session, std::slice::from_ref(op))?;
                    break (ToolError::Cancelled.into_result(), End::Cancelled);
                }
                Some(Yield::Timeout) => {
                    op.context.cancellation().cancel();
                    break (ToolError::timeout(timeout).into_result(), End::Known);
                }
                Some(Yield::Finished(value)) => break tool_outcome(op, value),
                Some(Yield::Calls(batch)) => {
                    self.script_calls(op, invocation, &input, batch, spiller, &mut effects)
                        .await?;
                    // Even an error reply is a new observation for the script.
                    input.observations = Observations::Present;
                }
            }
        };
        Ok(((result, end, Vec::new()), effects))
    }

    async fn script_calls(
        &mut self,
        parent: &Pending<'_>,
        invocation: InvocationId,
        policy: &TurnPolicy,
        batch: Batch,
        spiller: &Spiller,
        effects: &mut Effects,
    ) -> Result<(), LoopError> {
        let offset = effects.operations.len();
        let calls: Vec<_> = batch
            .calls
            .into_iter()
            .enumerate()
            .map(|(index, (name, args))| {
                ToolCallBlock::new(script_call_id(parent.id, offset + index), name, args)
            })
            .collect();
        let mut resolved = Cow::Borrowed(calls.as_slice());
        let Resolved {
            mut refusals,
            arguments,
        } = policy
            .resolve(self, &mut resolved, invocation, parent.at)
            .await?;
        for (index, call) in resolved.iter().enumerate() {
            let reason = if calls[index].name != call.name
                || !self.setup.script_target(call.name.as_str())
            {
                Some("this tool is unavailable inside a script".to_owned())
            } else if call.name.as_str() == BuiltinTool::WebFetch.name()
                && call.arguments.get("prompt").is_some()
            {
                Some("Use a direct tool call to ask the summarizer about a web page.".to_owned())
            } else {
                batch
                    .stubs
                    .check_call(&call.name, &call.arguments)
                    .err()
                    .map(|e| e.to_string())
            };
            if let Some(reason) = reason {
                refusals.entry(index).or_insert(Refusal::Other(reason));
            }
        }
        let mut auth = Authorizer::new(self, policy.observations)?;
        let ordered: Vec<_> = resolved.iter().enumerate().collect();
        let mut remaining = ordered.as_slice();
        let mut replies = Vec::with_capacity(calls.len());
        while !remaining.is_empty() {
            let (group, rest) = remaining.split_at(self.ready_batch(remaining).max(1));
            remaining = rest;
            let mut pending = Vec::with_capacity(group.len());
            for &(index, call) in group {
                let resolution = Resolution {
                    refusal: refusals.get(&index),
                    arguments: arguments.get(&index),
                    // A script cannot call a scope tool.
                    scope: None,
                };
                let op = auth
                    .prepare(self, call, invocation, parent.at, resolution, spiller)
                    .await?;
                effects.operations.push(op.id);
                pending.push(op);
            }
            let interrupted = self.check_before_dispatch(&mut pending, invocation)?;
            if !interrupted {
                self.start_operations(&mut pending)?;
            }
            let mut outcomes = self
                .execute_batch(&mut pending, invocation, interrupted)
                .await?;
            if let Some(retry) = self
                .retry_shell(&mut pending, &mut outcomes, invocation, spiller)
                .await?
            {
                effects.operations.push(retry);
            }
            for (op, outcome) in pending.iter().zip(outcomes) {
                replies.push(self.script_result(op, outcome, spiller, effects)?);
            }
        }
        // A cancelled parent is never resumed, even with partial successes.
        if !self.steering.interrupted() {
            #[expect(
                clippy::let_underscore_must_use,
                reason = "the send fails only when the script has ended, and its own result says why"
            )]
            let _ = batch.replies.send(replies);
        }
        Ok(())
    }

    fn script_result(
        &mut self,
        op: &Pending<'_>,
        outcome: ExecutionResult,
        spiller: &Spiller,
        effects: &mut Effects,
    ) -> Result<HostReply, LoopError> {
        let (result, end, reports) = outcome;
        if matches!(end, End::Known) {
            self.observe_local_file(op.call, &result);
            self.note_reached(op, &result);
            effects.edited |= crate::checks::changed_file(&self.setup.tools, op.call, &result);
        }
        // A data-heavy script gets the whole redacted result, even when
        // the journal uses a spill handle. No provider tool result is due.
        let result = redact::result(&self.scheduler.secrets, result);
        let reply = if result.is_error {
            HostReply::Error(result.joined_text())
        } else {
            HostReply::Value(
                result
                    .structured
                    .clone()
                    .unwrap_or_else(|| Value::String(result.joined_text())),
            )
        };
        let spill = self.spill_redacted(spiller, op.call.name.as_str(), result)?;
        self.settle(
            op,
            None,
            &spill.result,
            spill.record,
            end,
            ResultContext::Action(Vec::new(), true),
        )?;
        self.queue_diagnostics(reports)?;
        Ok(reply)
    }
}
