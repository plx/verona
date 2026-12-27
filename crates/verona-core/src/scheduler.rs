//! Tool scheduling with permission checks, ordered results, and output spill (#111).
//!
//! Adjacent read calls form a batch. Every write is a barrier. The request records
//! the authorization before execution. Only allowed calls get a started event.
//! Results are appended in model call order even if reads finish out of order.

mod arguments;
mod edit_tools;
mod egress;
mod escalation;
mod file_changes;
mod handoff;
mod instructions;
mod native;
pub mod packaged;
mod progress;
mod reads;
mod redact;
mod refusal;
mod scope_step;
mod scripts;
mod skills;
mod spill_reader;
mod symbol_failure;
mod tool_search;
mod web_search;
mod web_summary;

mod patch;

pub use instructions::InstructionError;
pub(crate) use instructions::record_start;
pub(crate) use skills::install_skill_tool;
pub use spill_reader::{HistoricalResult, InspectionError};
pub(crate) use spill_reader::{historical, install_spill_reader};
pub(crate) use web_search::{Offer, Sent, ToolChange};

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::decisions::shadow;
use crate::prepare::{render::CheckedTemplate, views::NativePresentation};
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_content::block::{ToolCallBlock, ToolResultBlock};
use verona_content::item::Item;
use verona_context::spill::{
    EvidenceLimits, SpillError, SpillPolicy, SpilledResult, Spiller, TruncationRecord,
};
use verona_exec::env::{ResolvedPath, Roots};
use verona_exec::shell_tool::SharedEnvironment;
use verona_lsp::symbols::AuthorizedFile;
use verona_model::apply::Payload;
use verona_model::control::{Grant, GrantScope};
use verona_model::entry::EntryBody;
use verona_model::event::Attribution;
use verona_model::id::{InvocationId, OperationId, ProtocolGroupId};
use verona_model::operation::{
    OperationCancellationRequested, OperationOutcomeUnknown, OperationRecord, OperationSettled,
    OperationStarted,
};
use verona_model::refs::{ActorRef, EventRef, SourceRef};
use verona_model::transition::{Append, NewEntry, append};
use verona_permissions::approval::{
    ApprovalConfig, ApprovalFlow, ApprovalOutcome, ApprovalRequest, RememberedRule,
};
use verona_permissions::matcher::{Decision, Matcher, MatcherError, PathBases, ToolInfo};
use verona_permissions::paths::{Access, CheckedPath, PathPolicy, PathPolicyError, RootAccess};
use verona_permissions::provenance::{Authority, Observations, Source};
use verona_permissions::remember::{ApprovalFiles, RememberError};
use verona_permissions::rule::{Effect, RuleSet};
#[cfg(test)]
use verona_provider::request::CanonicalRequest;
use verona_provider::request::ToolSpec;
use verona_telemetry::init::Redact;
use verona_tokens::heuristic::HeuristicEstimator;
use verona_tools::context::{EnvironmentHandle, ReadPathFilter, ToolContext};
use verona_tools::meta::ConcurrencyClass;
use verona_tools::meta::{FileAccess, PathArgument};
use verona_tools::registry::{RegisteredTool, ToolRegistry};
use verona_tools::result::{ToolContent, ToolError, ToolResult};
use verona_tools_fs::visibility::PathVisibility;
use verona_types::resource::ResourceLabel;
use verona_types::{BuiltinTool, McpDescriptionId, PermissionMode, ToolCallId};

use crate::controls::SettingsError;
use crate::diagnostics::{EditPhase, Omission};
use crate::r#loop::{AgentLoop, LoopError, result_blocks};
use crate::scope_tools;
use crate::session::{EventDraft, SessionError};
use arguments::{ArgumentCheck, Presented, RecordedRepair};
use refusal::Refusal;
use scope_step::ScopeStep;
use verona_types::error::ErrorChain;

/// How a loop schedules calls. The default uses normal permission rules and
/// a headless approver that denies requests requiring a person.
#[derive(Debug, Clone)]
pub struct SchedulerConfig {
    /// Host confinement applied to the built-in shell after ordinary authorization.
    pub shell_sandbox: Option<verona_sandbox::Sandbox>,
    /// Optional private, observational approval sampling for this agent.
    pub approval_shadow: Option<shadow::Config>,
    /// Shared read tracker for external file-change notices in local sessions.
    pub file_tracker: Option<Arc<verona_tools_fs::state::FileStateTracker>>,
    /// Optional local language servers for post-edit diagnostics.
    pub diagnostics: Option<Arc<crate::diagnostics::DiagnosticFeedback>>,
    /// Which paths the model may see. The scheduler refuses a call that names
    /// a hidden one before it asks anyone to approve the call (#873), and
    /// collects no diagnostics for it. Pass the value that the file tools
    /// have, since each tool also asks its own when it runs.
    pub visibility: PathVisibility,
    /// Finds the instruction files that apply to a directory which a file tool
    /// reaches later. Without it, a session has only the files of its preamble
    /// ([`RequestPreamble::set_instructions`](crate::prepare::RequestPreamble::set_instructions)).
    pub instructions: Option<verona_instructions::InstructionLoader>,
    /// Known credentials removed from tool output before storage and projection.
    pub secrets: Arc<verona_telemetry::init::SecretList>,
    /// The layered rules and managed ceiling.
    pub rules: RuleSet,
    /// Pre-approved grants for explicitly selected skill manifests (#249).
    pub skill_grants: verona_skills::grants::Policy,
    /// The approver for calls that require a decision. An engine built with
    /// `EngineBuilder::interactive_approvals` keeps this flow's
    /// [`ApprovalConfig`], so its timeout bounds how long a client's
    /// approval may stay pending before the call is denied.
    pub approvals: ApprovalFlow,
    /// Settings destinations for approvals remembered beyond this session.
    pub approval_files: Option<ApprovalFiles>,
    /// Custom protected paths. By default the scheduler derives a policy
    /// from the local execution environment's roots.
    pub paths: Option<Arc<PathPolicy>>,
    /// The home directory for home-relative permission rules.
    pub home: Option<PathBuf>,
    /// Global execution limit for each tool, excluding approval and cleanup.
    pub timeout: Duration,
    /// Optional shorter default and maximum times, keyed by qualified tool name.
    /// Only tools declaring `timeout_ms` can request more than their default.
    pub tool_timeouts: std::collections::BTreeMap<String, verona_tools::context::ToolTimeouts>,
    /// Output limits, including per-tool overrides.
    pub spill: SpillPolicy,
    /// Retention of complete native values, independent of presentation.
    pub evidence: EvidenceLimits,
    /// Renderers captured with the active native signatures.
    pub views: Arc<std::collections::BTreeMap<ResourceLabel, CheckedTemplate>>,
    /// Named checkpoints the scope cut policy may offer when they belong to the live epoch.
    pub scope_checkpoints: Vec<verona_model::revision::ContextCheckpoint>,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            shell_sandbox: None,
            approval_shadow: None,
            file_tracker: None,
            diagnostics: None,
            visibility: PathVisibility::default(),
            instructions: None,
            secrets: Arc::default(),
            rules: RuleSet::new(),
            skill_grants: verona_skills::grants::Policy::default(),
            approvals: ApprovalFlow::headless(ApprovalConfig::default()),
            approval_files: None,
            paths: None,
            home: None,
            timeout: verona_exec::shell_tool::DEFAULT_MAX_TIMEOUT,
            tool_timeouts: std::collections::BTreeMap::new(),
            spill: SpillPolicy::default(),
            evidence: EvidenceLimits::default(),
            views: Arc::default(),
            scope_checkpoints: Vec::new(),
        }
    }
}

impl SchedulerConfig {
    /// The path policy for an environment with `roots`: the custom one, or one
    /// that is derived from them.
    fn path_policy(&self, roots: &Roots) -> Result<Arc<PathPolicy>, PathPolicyError> {
        if let Some(paths) = &self.paths {
            return Ok(Arc::clone(paths));
        }
        let mut builder = PathPolicy::builder(roots.primary());
        for root in roots.additional() {
            builder = builder.allow_root(root, RootAccess::ReadWrite);
        }
        Ok(Arc::new(builder.build()?))
    }
}

/// A policy or storage error that prevents the scheduler from running.
#[derive(Debug, thiserror::Error)]
pub enum ScheduleError {
    /// An external file change notice could not be rendered.
    #[error("could not render file change notice")]
    FileNotice(#[source] verona_prompt::template::TemplateError),
    /// The diagnostics notice template could not be rendered.
    #[error("could not render diagnostic notice")]
    DiagnosticNotice(#[source] verona_prompt::template::TemplateError),
    /// The notice that ends a paused hosted search could not be rendered.
    #[error("could not render web search notice")]
    SearchNotice(#[source] verona_prompt::template::TemplateError),
    /// A permission rule could not be compiled.
    #[error(transparent)]
    Rules(#[from] MatcherError),
    /// A host grant written by this engine could not be verified on disk.
    #[error(transparent)]
    Remember(#[from] RememberError),
    /// An execution root could not be protected.
    #[error(transparent)]
    Paths(#[from] PathPolicyError),
    /// An opt-in script declaration could not be compiled.
    #[error(transparent)]
    Script(#[from] verona_script::stubs::StubError),
    /// A built-in tool could not be registered.
    #[error(transparent)]
    Registry(#[from] verona_tools::registry::RegistryError),
    /// Large output could not be spilled.
    #[error(transparent)]
    Spill(#[from] SpillError),
}

#[derive(Debug)]
struct WalkPolicy {
    paths: Arc<PathPolicy>,
    matcher: Arc<Matcher>,
    info: ToolInfo,
    args: Value,
    decision: Decision,
    also_read: bool,
}

/// Whether `tool` gets the read filter, because its answer can name files that
/// the call did not.
fn takes_read_filter(tool: Option<&RegisteredTool>) -> bool {
    tool.and_then(RegisteredTool::builtin_files)
        .is_some_and(|files| files.reveals_contents() || files.lists_paths())
}

/// A patch has separate, authorized targets for each touched path.
fn single_file_diagnostics(tool: Option<&RegisteredTool>) -> bool {
    tool.and_then(RegisteredTool::builtin_files)
        .is_some_and(|files| {
            files == FileAccess::Diagnostics
                || (files.edits_files() && files.argument() == PathArgument::Path)
        })
}

fn also_read(tool: Option<&RegisteredTool>) -> bool {
    tool.is_some_and(|t| {
        t.name() != BuiltinTool::Read.name()
            && t.builtin_files().is_some_and(FileAccess::reveals_contents)
    })
}

impl WalkPolicy {
    /// Install the read filter, and for the LSP tool the file that the path
    /// policy allowed for this call.
    fn bind(self, mut context: ToolContext, checked: Option<CheckedPath>) -> ToolContext {
        if self.info.name == BuiltinTool::Lsp.name()
            && let Some(checked) = checked
        {
            context =
                context.with_environment(EnvironmentHandle::new(AuthorizedFile::new(checked)));
        }
        context.with_read_filter(Arc::new(self))
    }
}

impl ReadPathFilter for WalkPolicy {
    fn allows(&self, path: &Path) -> bool {
        let Ok(checked) = self.paths.check(path, Access::Read) else {
            return false;
        };
        let read = ToolInfo::new(BuiltinTool::Read.name())
            .read_only()
            .path_arg("path");
        // Secondary locations from an LSP response have no individual
        // approval. Both the query and normal read rules must allow them.
        if self.info.name == BuiltinTool::Lsp.name() {
            let permitted = |spelling: &Path| {
                let Some(path) = spelling.to_str() else {
                    return false;
                };
                let mut args = self.args.clone();
                args["path"] = Value::from(path);
                let mode = self.decision.requested_mode;
                self.matcher.decide(&self.info, &args, mode).effect == Effect::Allow
                    && self
                        .matcher
                        .decide(&read, &serde_json::json!({"path":path}), mode)
                        .effect
                        == Effect::Allow
            };
            return checked.route().iter().all(|hop| permitted(hop))
                && [path, checked.canonical()].into_iter().all(|p| {
                    permitted(p) && p.strip_prefix(self.paths.workspace()).is_ok_and(permitted)
                });
        }
        let mut names = checked
            .route()
            .iter()
            .map(PathBuf::as_path)
            .chain([checked.canonical()]);
        names.all(|name| {
            let Some(path) = name.to_str() else {
                return false;
            };
            let mut args = self.args.clone();
            args["path"] = Value::from(path);
            let permitted = |info: &ToolInfo| {
                let mode = self.decision.requested_mode;
                let decision = self.matcher.decide(info, &args, mode);
                decision.effect == Effect::Allow
                    || (decision.effect == Effect::Ask && decision.reason == self.decision.reason)
            };
            // The read rules hold for `view_image` too, as in `call_decision`.
            permitted(&self.info) && (!self.also_read || permitted(&read))
        })
    }
}

/// A file of the workspace that a call edits, or whose report it asks for.
struct DiagnosticTarget {
    /// The path as the call names it, resolved lexically.
    named: PathBuf,
    /// The canonical path that was checked. When `named` cannot be resolved,
    /// this is the path that the policy worked out for a patch, or else `named`.
    path: PathBuf,
    /// Why the language server is not asked about the file.
    omission: Option<Omission>,
}

impl DiagnosticTarget {
    fn readable(&self) -> bool {
        self.omission.is_none()
    }
}

type ExecutionResult = (ToolResult, End, Vec<verona_lsp::diagnostics::Report>);

struct Pending<'a> {
    id: OperationId,
    call: &'a ToolCallBlock,
    at: EventRef,
    attribution: Attribution,
    decision: Decision,
    control_revision: Option<EventRef>,
    approval: Option<ApprovalOutcome>,
    denied: Option<Refusal>,
    context: ToolContext,
    diagnostic_paths: Vec<DiagnosticTarget>,
    /// The paths whose instruction files apply once the call succeeds.
    reached: Vec<PathBuf>,
    retry: Option<escalation::Retry>,
    arguments: Option<ArgumentCheck>,
}

impl Pending<'_> {
    fn granted_rule(&self) -> Option<&RememberedRule> {
        if self.denied.is_some() {
            return None;
        }
        self.approval.as_ref()?.remembered.as_ref()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ToolGrant {
    pub(crate) remembered_tool_rule: RememberedRule,
}

#[derive(Serialize)]
struct Authorization<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_description_id: Option<McpDescriptionId>,
    decision: &'a Decision,
    #[serde(skip_serializing_if = "Option::is_none")]
    approval: Option<&'a ApprovalOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    denial: Option<&'a str>,
    control_revision: Option<EventRef>,
    /// Where and how the model's arguments were repaired before this
    /// authorization (#796). The request's call holds the repaired arguments.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    argument_repairs: &'a [RecordedRepair],
    /// Why the arguments were not checked: the tool's input schema did not
    /// compile.
    #[serde(skip_serializing_if = "Option::is_none")]
    argument_validation_skipped: Option<&'a str>,
}

/// The part of a recorded [`Decision`] that says what happened to the call.
///
/// It leaves out the rule that matched. That rule is evidence here and
/// authorizes nothing, and one from a newer version can hold a field that
/// this version refuses to read (#1227).
#[derive(Debug, PartialEq, Eq, Deserialize)]
pub(crate) struct RecordedDecision {
    pub(crate) effect: Effect,
    pub(crate) tool: String,
}

/// The part of a recorded [`ApprovalOutcome`] that says who answered and how,
/// without the remembered rule, for the reason [`RecordedDecision`] gives.
#[derive(Deserialize)]
pub(crate) struct RecordedApproval {
    pub(crate) decision: verona_permissions::approval::ApprovalDecision,
    pub(crate) source: verona_permissions::approval::ApprovalSource,
}

#[derive(Serialize)]
struct AuthorizedRequest<'a> {
    #[serde(flatten)]
    call: &'a ToolCallBlock,
    authorization: Authorization<'a>,
}

#[derive(Serialize)]
struct RecordedResult<'a> {
    #[serde(flatten)]
    result: &'a ToolResult,
    decision: &'a Decision,
    #[serde(skip_serializing_if = "Option::is_none")]
    approval: Option<&'a ApprovalOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    denial: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncation: Option<TruncationRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    presentation: Option<&'a NativePresentation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan_update: Option<verona_tools_session::plan::Plan>,
}

/// Compile the live grants for one set of calls from the same input.
/// Remembered decisions may change those grants between sibling calls.
struct Authorizer {
    rules: RuleSet,
    paths: Option<Arc<PathPolicy>>,
    bases: PathBases,
    observations: Observations,
    matcher: Arc<Matcher>,
}

impl Authorizer {
    fn new(agent: &AgentLoop, observations: Observations) -> Result<Self, LoopError> {
        let paths = agent.tool_paths().map_err(ScheduleError::from)?;
        let bases = agent.rule_path_bases(paths.as_deref());
        let rules = agent.tool_rules()?;
        let matcher = Self::compile(&rules, &bases, observations)?;
        Ok(Self {
            rules,
            paths,
            bases,
            observations,
            matcher,
        })
    }

    fn compile(
        rules: &RuleSet,
        bases: &PathBases,
        observations: Observations,
    ) -> Result<Arc<Matcher>, ScheduleError> {
        Ok(Arc::new(
            Matcher::new(rules, bases.clone())?.with_observations(observations),
        ))
    }

    async fn prepare<'a>(
        &mut self,
        agent: &mut AgentLoop,
        call: &'a ToolCallBlock,
        invocation: InvocationId,
        cause: EventRef,
        resolution: Resolution<'_>,
        spiller: &Spiller,
    ) -> Result<Pending<'a>, LoopError> {
        let mut op = agent
            .authorize(
                call,
                invocation,
                cause,
                &self.matcher,
                self.paths.as_ref(),
                RequestSource::Tool(&self.rules, resolution),
            )
            .await?;
        if let Some(rule) = op.granted_rule() {
            rule.apply(&mut self.rules);
            self.matcher = Self::compile(&self.rules, &self.bases, self.observations)?;
        }
        agent.prepare_spill_reader(&mut op, spiller)?;
        Ok(op)
    }
}

/// Facts bound to the exact provider request that produced the calls.
pub(crate) struct TurnPolicy {
    observations: Observations,
    local_search: bool,
    presented: Box<Presented>,
}

/// What resolving a response's calls decided before authorization, by call
/// index.
struct Resolved {
    refusals: std::collections::BTreeMap<usize, Refusal>,
    arguments: std::collections::BTreeMap<usize, ArgumentCheck>,
}

impl Resolved {
    fn get(&self, index: usize) -> Resolution<'_> {
        Resolution {
            refusal: self.refusals.get(&index),
            arguments: self.arguments.get(&index),
            scope: None,
        }
    }
}

/// What resolving one call decided before its authorization.
#[derive(Clone, Copy)]
struct Resolution<'a> {
    /// Why the call may not run.
    refusal: Option<&'a Refusal>,
    /// What checking its arguments repaired or skipped.
    arguments: Option<&'a ArgumentCheck>,
    /// The step that a scope tool call takes.
    scope: Option<ScopeStep>,
}

impl TurnPolicy {
    pub(crate) fn new(prepared: &crate::prepare::PreparedInvocation, agent: &AgentLoop) -> Self {
        let request = &prepared.request;
        let local_search = request.preamble.tools.iter().any(
            |tool| matches!(&tool.spec, ToolSpec::Function { name, .. } if name == BuiltinTool::WebSearch.name()),
        );
        Self {
            observations: prepared.observations(&agent.session),
            local_search,
            presented: Box::new(Presented::of(
                request,
                &agent.setup.preamble,
                prepared.input.preamble_ref,
                &prepared.lowered.source_map,
                &prepared.lowered.transformations,
            )),
        }
    }

    pub(crate) fn observe(&mut self, response: &verona_provider::event::DecodedResponse) {
        // The provider can see search results before proposing a local
        // tool in this same response.
        if response
            .blocks
            .iter()
            .any(|block| Authority::of(block) == Authority::Untrusted(Source::ProviderTool))
        {
            self.observations = Observations::Present;
        }
    }

    async fn resolve(
        &self,
        agent: &mut AgentLoop,
        calls: &mut std::borrow::Cow<'_, [ToolCallBlock]>,
        invocation: InvocationId,
        cause: EventRef,
    ) -> Result<Resolved, LoopError> {
        // None of these refusals is a permission decision. Rules, modes,
        // approvals and the path policy are applied when each call is
        // authorized.
        let mut refusals = std::collections::BTreeMap::new();
        let envelopes = agent.resolve_dispatch(&self.presented, calls, &mut refusals)?;
        let checks = agent.check_arguments(&self.presented, calls, envelopes, &mut refusals);
        let mut hooked = std::collections::BTreeMap::new();
        let edited = agent
            .before_tool_hooks(
                calls,
                invocation,
                cause,
                |i| checks.allows_hooks(i),
                &mut hooked,
            )
            .await?;
        for (index, reason) in hooked {
            refusals.entry(index).or_insert(Refusal::Other(reason));
        }
        checks.recheck(calls, &edited, &mut refusals);
        agent.resolve_skill_reads(calls, &checks, &mut refusals);
        // No sibling proposed under read-only authority may run using
        // the new mode. Context transitions can reorder the final call.
        for (index, call) in calls.iter().enumerate() {
            if call.name.as_str() == BuiltinTool::SubmitPlan.name()
                && (index + 1 != calls.len() || agent.first_context_change(calls).is_some())
            {
                refusals.entry(index).or_insert_with(|| {
                    Refusal::other("Submit the plan last, separately from context changes.")
                });
            }
        }
        if agent.setup.preamble.web_search.is_some() && !self.local_search {
            for (index, call) in calls.iter().enumerate() {
                if call.name.as_str() == BuiltinTool::WebSearch.name() {
                    refusals.insert(
                        index,
                        Refusal::other("This invocation did not offer local web search."),
                    );
                }
            }
        }
        Ok(Resolved {
            refusals,
            arguments: checks.recorded,
        })
    }
}

impl AgentLoop {
    /// Sets the rules, approver and limits for subsequent tool batches.
    pub fn set_scheduler(&mut self, config: SchedulerConfig) {
        self.approval_shadow = config.approval_shadow.clone().map(shadow::Queue::new);
        self.providers.register_secrets(&config.secrets);
        if !self
            .scheduler
            .file_tracker
            .as_ref()
            .zip(config.file_tracker.as_ref())
            .is_some_and(|(previous, next)| Arc::ptr_eq(previous, next))
        {
            self.file_watch = None;
        }
        self.scheduler = config;
    }

    pub(crate) async fn run_operations(
        &mut self,
        calls: &[ToolCallBlock],
        invocations: &mut Vec<InvocationId>,
        invocation: InvocationId,
        group: Option<ProtocolGroupId>,
        mut cause: EventRef,
        policy: TurnPolicy,
    ) -> Result<Vec<OperationId>, LoopError> {
        let initial_top = self.top_attempt()?;
        let mut edited = false;
        let mut auth = Authorizer::new(self, policy.observations)?;
        let spiller = self.result_spiller();
        let mut resolved = std::borrow::Cow::Borrowed(calls);
        let decided = policy
            .resolve(self, &mut resolved, invocation, cause)
            .await?;
        let calls = resolved.as_ref();
        let lifecycle = self.first_context_change(calls);
        let activation_first = lifecycle.is_some_and(|i| self.activation(&calls[i]));
        let ordered = self.settlement_order(calls, lifecycle, activation_first);
        let mut remaining = ordered.as_slice();
        let mut operations = vec![Vec::new(); calls.len()];
        let early = Refusal::other("Load the capability after the scope transition completes.");
        while !remaining.is_empty() {
            let reads = self.ready_batch(remaining);
            let (batch, rest) = remaining.split_at(reads.max(1));
            remaining = rest;
            let mut pending = Vec::with_capacity(batch.len());
            for &(index, call) in batch {
                let mut resolution = decided.get(index);
                resolution.refusal = resolution
                    .refusal
                    .or_else(|| (!activation_first && self.activation(call)).then_some(&early));
                resolution.scope = self.scope_step(calls, index, lifecycle, group);
                let op = auth
                    .prepare(self, call, invocation, cause, resolution, &spiller)
                    .await?;
                operations[index].push(op.id);
                pending.push(op);
            }
            let interrupted = self.check_before_dispatch(&mut pending, invocation)?;
            if !interrupted {
                self.start_operations(&mut pending)?;
                if let [op] = pending.as_mut_slice()
                    && self.is_script(op)
                {
                    let (result, effects) =
                        self.run_script(op, invocation, &policy, &spiller).await?;
                    operations[batch[0].0].extend(effects.operations);
                    edited |= effects.edited;
                    (cause, _) = self.settle_dispatched(op, result, group, &spiller)?;
                    // A script's approvals can establish new session grants.
                    auth = Authorizer::new(self, policy.observations)?;
                    continue;
                }
                if let [(index, _)] = batch
                    && let Some(step) = self.scope_step(calls, *index, lifecycle, group)
                {
                    cause = self
                        .run_scope_call(&pending[0], step, invocation, group, &spiller)
                        .await?;
                    continue;
                }
            }
            let mut results = self
                .execute_tools(&mut pending, invocation, interrupted, invocations)
                .await?;
            if let Some(retry) = self
                .retry_shell(&mut pending, &mut results, invocation, &spiller)
                .await?
            {
                operations[batch[0].0].push(retry);
            }
            if self.activation(batch[0].1) {
                cause = self.settle_capabilities(&pending, results, group, &spiller)?;
                continue;
            }
            for (op, result) in pending.into_iter().zip(results) {
                let (at, change) = self.settle_dispatched(&op, result, group, &spiller)?;
                cause = at;
                edited |= change;
            }
        }
        let mut operations: Vec<_> = operations.into_iter().flatten().collect();
        if !self.steering.interrupted()
            && let Some(check) =
                crate::checks::Check::after_round(&self.session, edited, initial_top)?
        {
            operations.push(
                self.run_check(
                    check,
                    invocation,
                    cause,
                    &auth.matcher,
                    auth.paths.as_ref(),
                    &spiller,
                )
                .await?,
            );
        }
        Ok(operations)
    }

    fn result_spiller(&self) -> Spiller {
        Spiller::new(
            Arc::clone(&self.session.env().store),
            Arc::new(HeuristicEstimator::default()),
            self.scheduler.spill.clone(),
        )
    }

    fn settle_dispatched(
        &mut self,
        op: &Pending<'_>,
        outcome: ExecutionResult,
        group: Option<ProtocolGroupId>,
        spiller: &Spiller,
    ) -> Result<(EventRef, bool), LoopError> {
        let (mut result, end, reports) = outcome;
        if matches!(end, End::Known) {
            self.observe_local_file(op.call, &result);
            self.note_reached(op, &result);
        }
        let edited = matches!(end, End::Known)
            && crate::checks::changed_file(&self.setup.tools, op.call, &result);
        let name = op.call.name.as_str();
        let mode = self
            .setup
            .tools
            .get(name)
            .and_then(|tool| tool.native_mode())
            .filter(|mode| {
                self.setup.preamble.package_index_ref() == Some(mode.package_index_ref())
            });
        let (spill, context) = if let Some(mode) = mode {
            let (spill, presentation) =
                native::settle(&self.scheduler, spiller, op, mode, end, result);
            let context = presentation.map_or(ResultContext::Tool(None), |view| {
                ResultContext::View(Box::new(view))
            });
            (spill, context)
        } else {
            let source = self.session.archive.as_ref().and_then(|archive| {
                archive.loaded_source(&self.setup.preamble.base, op.call.name.as_str(), &result)
            });
            let context = if op.call.name.as_str() == BuiltinTool::SubmitPlan.name()
                && matches!(end, End::Known)
                && !result.is_error
            {
                self.plan_result(op, &mut result)?
            } else {
                ResultContext::Tool(source)
            };
            (self.visible_result(spiller, name, result)?, context)
        };
        let cause = self.settle(op, group, &spill.result, spill.record, end, context)?;
        self.queue_diagnostics(reports)?;
        Ok((cause, edited))
    }

    fn queue_diagnostics(
        &mut self,
        reports: Vec<verona_lsp::diagnostics::Report>,
    ) -> Result<(), LoopError> {
        for report in reports {
            let text = report.text(&self.display_path(&report.path));
            let notice =
                crate::inputs::Incoming::notice(verona_prompt::notices::Notice::Diagnostics {
                    report: Redact::redact(self.scheduler.secrets.as_ref(), &text).into_owned(),
                })
                .map_err(ScheduleError::DiagnosticNotice)?;
            self.session.queue_input(&notice)?;
        }
        Ok(())
    }

    fn prepare_spill_reader(
        &self,
        op: &mut Pending<'_>,
        spiller: &Spiller,
    ) -> Result<(), SessionError> {
        if op.denied.is_none()
            && op.call.name.as_str() == BuiltinTool::ReadSpill.name()
            && spill_reader::advertised(&self.setup)
        {
            // The reader gets only a session-verified capability.
            op.context = ToolContext::new(op.id);
            if let Some(access) = spill_reader::access(&self.session, &op.call.arguments, spiller)
                .map_err(SessionError::from)?
            {
                op.context = ToolContext::new(op.id).with_environment(access);
            }
        }
        Ok(())
    }

    async fn run_check(
        &mut self,
        check: crate::checks::Check,
        invocation: InvocationId,
        cause: EventRef,
        matcher: &Arc<Matcher>,
        paths: Option<&Arc<PathPolicy>>,
        spiller: &Spiller,
    ) -> Result<OperationId, LoopError> {
        let call = ToolCallBlock::new(
            after_edit_check_call_id(),
            BuiltinTool::Shell.name(),
            serde_json::json!({"command": check.command}),
        );
        let mut op = self
            .authorize(
                &call,
                invocation,
                cause,
                matcher,
                paths,
                RequestSource::Check,
            )
            .await?;
        let pending = std::slice::from_mut(&mut op);
        let interrupted = self.check_before_dispatch(pending, invocation)?;
        if !interrupted {
            self.start_operations(pending)?;
        }
        #[expect(
            clippy::expect_used,
            reason = "execute_batch returns one result for each pending operation, and there is one"
        )]
        let (result, end, _) = self
            .execute_batch(pending, invocation, interrupted)
            .await?
            .pop()
            .expect("one check");
        let status = crate::checks::CheckStatus::from_result(
            &result,
            matches!(end, End::Known) && !self.steering.interrupted(),
        );
        let spill = self.visible_result(spiller, BuiltinTool::Shell.name(), result)?;
        self.settle(
            &op,
            None,
            &spill.result,
            spill.record,
            end,
            ResultContext::Check(check, status),
        )?;
        Ok(op.id)
    }

    fn visible_result(
        &self,
        spiller: &Spiller,
        name: &str,
        result: ToolResult,
    ) -> Result<SpilledResult, ScheduleError> {
        self.spill_redacted(
            spiller,
            name,
            redact::result(&self.scheduler.secrets, result),
        )
    }

    /// The redacted result of a scope change. Its transition holds what the
    /// model sees, so no output limit applies to the recorded result.
    fn whole_result(&self, result: ToolResult) -> SpilledResult {
        SpilledResult {
            result: redact::result(&self.scheduler.secrets, result),
            record: None,
        }
    }

    fn spill_redacted(
        &self,
        spiller: &Spiller,
        name: &str,
        result: ToolResult,
    ) -> Result<SpilledResult, ScheduleError> {
        if spill_reader::advertised(&self.setup) && name != BuiltinTool::ReadSpill.name() {
            Ok(spill_output(spiller, name, result)?)
        } else {
            Ok(SpilledResult {
                result,
                record: None,
            })
        }
    }

    fn check_before_dispatch(
        &mut self,
        pending: &mut [Pending<'_>],
        invocation: InvocationId,
    ) -> Result<bool, LoopError> {
        self.steering.drain(&mut self.session, Some(invocation));
        let mode = self.permission_mode()?;
        let state = self.session.state();
        let revision = state.controls.revision.or(state.session.created_by);
        for op in pending {
            if op.decision.requested_mode != mode {
                op.denied = Some(Refusal::permission(
                    "permission mode changed before dispatch",
                ));
            } else if op.denied.is_none()
                && op.call.name.as_str() == BuiltinTool::Shell.name()
                && op.call.arguments.get("egress").is_some()
                && op.control_revision != revision
            {
                op.denied = Some(Refusal::permission(
                    "Session controls changed before shell network dispatch.",
                ));
            } else if op.denied.is_none() && self.mcp_unavailable(op.call.name.as_str()) {
                op.denied = Some(Refusal::other("MCP catalogue changed before dispatch"));
            }
        }
        Ok(self.steering.interrupted())
    }

    async fn run_scope_call(
        &mut self,
        op: &Pending<'_>,
        step: ScopeStep,
        invocation: InvocationId,
        group: Option<ProtocolGroupId>,
        spiller: &Spiller,
    ) -> Result<EventRef, LoopError> {
        let command = step.command();
        let denied = op.denied.as_ref().map(Refusal::reason);
        let mut refusal = denied.or(step.second_change()).map(str::to_owned);
        let skill = match self.scoped_skill(op.call) {
            Ok(skill) => skill,
            Err(reason) => {
                refusal.get_or_insert(reason);
                None
            }
        };
        let call = step.call(
            &self.setup,
            &self.scheduler,
            op.call,
            skill,
            invocation,
            op.id,
        );
        let mut answer = None;
        let standing = if command == scope_tools::Command::Finish
            && self.session.state().controls.approval.lifecycle_proposal
                == verona_model::control::ApprovalMode::Manual
        {
            crate::commands::CommandGrant::finish_approval(&self.session)?
        } else {
            None
        };
        let request = if refusal.is_none() && standing.is_none() {
            call.approval_request(&self.session)
        } else {
            None
        };
        if request.is_some() {
            refusal = call.refused(&self.session)?;
        }
        if refusal.is_none()
            && let Some(request) = request
        {
            answer = self
                .steering
                .wait(
                    &mut self.session,
                    Some(invocation),
                    self.scheduler.approvals.ask(&request),
                )
                .await;
            if answer.is_none() {
                let cancelled = EventDraft::new(
                    self.session.next_id(),
                    ActorRef::Harness,
                    Payload::OperationCancellationRequested(OperationCancellationRequested {
                        operation_id: op.id,
                    }),
                );
                self.session.commit(vec![
                    cancelled
                        .attributed(op.attribution.clone())
                        .caused_by(op.at),
                ])?;
                return self.settle(
                    op,
                    group,
                    &ToolError::Cancelled.into_result(),
                    None,
                    End::Cancelled,
                    ResultContext::Tool(None),
                );
            }
            if self.permission_mode()? != op.decision.requested_mode {
                refusal = Some("Permission mode changed while awaiting scope approval.".into());
            }
        }
        let facts = scope_tools::shown_inputs(&self.session, invocation, command)?;
        let mut action = call.propose(
            &self.session,
            answer.as_ref(),
            standing,
            refusal.as_deref(),
            facts,
        )?;
        if action.replaces_result
            && let Some(skill) = &call.skill
        {
            self.grant_scoped_skill(skill, &mut action.events)?;
        }
        let shown = if action.replaces_result {
            self.whole_result(action.result)
        } else {
            self.visible_result(spiller, op.call.name.as_str(), action.result)?
        };
        self.settle(
            op,
            group,
            &shown.result,
            shown.record,
            End::Known,
            ResultContext::Action(action.events, action.replaces_result),
        )
    }

    fn tool_rules(&self) -> Result<RuleSet, LoopError> {
        let mut rules = self.scheduler.rules.clone();
        if let Some(files) = &self.scheduler.approval_files {
            files
                .include_recent(&mut rules)
                .map_err(ScheduleError::from)?;
        }
        for grant in self.session.state().grants.active() {
            let object = self
                .session
                .store()
                .get(grant.permits_ref.as_digest())
                .map_err(SessionError::from)?;
            // A grant only allows, so one that no branch can read adds nothing
            // and its calls ask again. That covers the one-time permit of a
            // sandbox retry, and a grant from a newer version with a field
            // that could narrow it (#1227). The session stays usable.
            if let Ok(rule) = serde_json::from_slice::<ToolGrant>(&object.bytes) {
                rule.remembered_tool_rule.apply(&mut rules);
            } else if let Ok(grant) =
                serde_json::from_slice::<crate::commands::CommandGrant>(&object.bytes)
            {
                grant.apply(&mut rules);
            } else if grant.granted_by == ActorRef::Harness
                && let Some(catalog) = &self.skill_catalog
                && let Some(path) = self.session.state().context.head()
                && let Ok(permit) = serde_json::from_slice(&object.bytes)
            {
                self.scheduler
                    .skill_grants
                    .include(permit, catalog.catalog(), path, &mut rules);
            }
        }
        Ok(rules)
    }

    fn permission_mode(&self) -> Result<PermissionMode, LoopError> {
        Ok(self.session.settings()?.permission_mode)
    }

    async fn execute_batch(
        &mut self,
        pending: &mut [Pending<'_>],
        invocation: InvocationId,
        interrupted: bool,
    ) -> Result<Vec<ExecutionResult>, LoopError> {
        if interrupted {
            return Ok(pending
                .iter()
                .map(|_| {
                    (
                        ToolError::Cancelled.into_result(),
                        End::Cancelled,
                        Vec::new(),
                    )
                })
                .collect());
        }
        let tools = Arc::clone(&self.setup.tools);
        let session = self.session.id();
        let mut updates = progress::listen(pending, &self.scheduler.secrets);
        let running = join_all(pending.iter().map(|op| {
            observed_execute(
                &tools,
                op,
                self.scheduler.execution_timeout(&tools, op),
                self.scheduler.diagnostics.as_ref(),
                session,
            )
        }));
        tokio::pin!(running);
        // Only the writer knows the current journal frontier. Publish here
        // so concurrent controls never make a tool's preview appear stale.
        loop {
            tokio::select! {
                result = self.steering.wait(&mut self.session, Some(invocation), &mut running) => {
                    updates.close();
                    while let Ok(update) = updates.try_recv() {
                        self.events.preview(&self.session, update);
                    }
                    if let Some(results) = result {
                        return Ok(results);
                    }
                    break;
                }
                Some(update) = updates.recv() => self.events.preview(&self.session, update),
            }
        }
        Self::cancel_running(&mut self.session, pending)?;
        Ok(self
            .steering
            .cleanup(&mut self.session, invocation, running)
            .await)
    }

    fn cancel_running(
        session: &mut crate::session::Session,
        pending: &[Pending<'_>],
    ) -> Result<(), LoopError> {
        let requests = pending
            .iter()
            .filter(|op| op.denied.is_none())
            .map(|op| {
                EventDraft::new(
                    session.next_id(),
                    ActorRef::Harness,
                    Payload::OperationCancellationRequested(OperationCancellationRequested {
                        operation_id: op.id,
                    }),
                )
                .attributed(op.attribution.clone())
                .caused_by(op.at)
            })
            .collect();
        // Signal cleanup even if appending the per-operation requests fails.
        for op in pending {
            op.context.cancellation().cancel();
        }
        session.commit(requests)?;
        Ok(())
    }

    fn rule_path_bases(&self, paths: Option<&PathPolicy>) -> PathBases {
        PathBases {
            workspace: paths.map(|p| p.workspace().to_owned()),
            home: self.scheduler.home.clone(),
        }
    }

    fn shared_environment(&self) -> Option<&SharedEnvironment> {
        self.setup.environment.as_ref()?.downcast_ref()
    }

    /// `path` as the tools show it to the model.
    fn display_path(&self, path: &Path) -> String {
        self.shared_environment().map_or_else(
            || path.display().to_string(),
            |env| env.roots().display(path),
        )
    }

    fn tool_paths(&self) -> Result<Option<Arc<PathPolicy>>, PathPolicyError> {
        if let Some(paths) = &self.scheduler.paths {
            return Ok(Some(Arc::clone(paths)));
        }
        let Some(env) = self.shared_environment() else {
            return Ok(None);
        };
        self.scheduler.path_policy(env.roots()).map(Some)
    }

    async fn authorize<'a>(
        &mut self,
        call: &'a ToolCallBlock,
        invocation: InvocationId,
        cause: EventRef,
        matcher: &Arc<Matcher>,
        paths: Option<&Arc<PathPolicy>>,
        source: RequestSource<'_>,
    ) -> Result<Pending<'a>, LoopError> {
        let id = self.session.next_id();
        let mut attribution = self.attribution(invocation, Some(id))?;
        source.attribute(&mut attribution);
        let env = self.shared_environment();
        let mut info = tool_info(&self.setup.tools, call.name.as_str(), env);
        // Reading a goal only shows the model its own scope again (#1363).
        info.read_only |= scope_tools::command(&self.setup, call.name.as_str())
            .is_some_and(|command| command.reads_goal(&call.arguments));
        info.mcp_description = self.mcp_description(&info.name);
        let mode = self.permission_mode()?;
        let state = self.session.state();
        let control_revision = state.controls.revision.or(state.session.created_by);
        let refusal = source.refusal();
        let policy = paths.filter(|_| refusal.is_none());
        let mut checked = self
            .checked_arguments(&info, call, matcher, policy, env, mode)
            .await;
        let diagnostic_paths = self
            .diagnostic_targets(call, checked.access.as_ref(), env, paths, matcher, mode)
            .await;
        checked.denied = self.tool_denial(
            invocation,
            call.name.as_str(),
            refusal.cloned().or(checked.denied),
            diagnostic_paths.first(),
        )?;
        self.refuse_unasked(source, &mut checked, call, invocation, id)?;
        self.observe_tool(source, &attribution, call, &info, &checked);
        let patch::Arguments {
            args,
            decision,
            mut denied,
            access,
            path: checked_path,
        } = checked;
        let mut approval = None;
        if denied.is_none() && !self.steering.interrupted() {
            (approval, denied) = self
                .resolve_permission(invocation, id, &info, &args, &decision, matcher)
                .await?;
        }
        let mut at = self.record_authorization(
            call,
            id,
            cause,
            &attribution,
            Authorization {
                mcp_description_id: info.mcp_description.as_ref().map(|d| d.id),
                decision: &decision,
                approval: approval.as_ref(),
                denial: denied.as_ref().map(Refusal::reason),
                control_revision,
                argument_repairs: source.arguments().map_or(&[], ArgumentCheck::repairs),
                argument_validation_skipped: source.arguments().and_then(ArgumentCheck::skipped),
            },
        )?;
        let reached = self.reached_by(&info, checked_path.as_ref(), access.as_ref());
        let target = diagnostic_paths.first();
        let mut context = self.tool_context(id, call.name.as_str(), target, matcher, mode, at);
        if let Some(access) = access {
            context = context.with_environment(EnvironmentHandle::new(access));
        } else if let Some(handle) =
            self.builtin_context(call, denied.is_none(), mode, id, approval.as_ref())?
        {
            context = context.with_environment(handle);
        }
        let tool = self.setup.tools.get(call.name.as_str());
        if let Some(paths) = paths.filter(|_| takes_read_filter(tool)) {
            context = WalkPolicy {
                also_read: also_read(tool),
                paths: Arc::clone(paths),
                matcher: Arc::clone(matcher),
                info,
                args,
                decision: decision.clone(),
            }
            .bind(context, checked_path);
        }
        if let Some(rule) = approval.as_ref().and_then(|a| a.remembered.as_ref()) {
            match self.persist_approval(rule).await {
                Ok(()) => at = self.remember(rule, &attribution, at)?,
                // The person allowed the call, but the approval could not
                // be kept as asked.
                Err(error) => denied = Some(Refusal::Other(error)),
            }
        }
        Ok(Pending {
            id,
            call,
            at,
            attribution,
            decision,
            control_revision,
            approval,
            denied,
            context,
            diagnostic_paths,
            reached,
            retry: None,
            arguments: source.arguments().cloned(),
        })
    }

    fn observe_tool(
        &mut self,
        source: RequestSource<'_>,
        attribution: &Attribution,
        call: &ToolCallBlock,
        info: &ToolInfo,
        checked: &patch::Arguments,
    ) {
        let network_rule =
            if self.approval_shadow.is_some() && call.name.as_str() == BuiltinTool::Shell.name() {
                checked.args.get("egress").map(|domain| {
                    domain
                        .as_str()
                        .map_or(verona_sandbox::NetworkRule::Deny, |d| self.egress_rule(d))
                })
            } else {
                None
            };
        if let RequestSource::Tool(rules, _) = source
            && let Some(id) = attribution.operation_id
            && let Some(invocation) = attribution.invocation_id
            && let Some(queue) = &mut self.approval_shadow
        {
            queue.observe(
                &mut self.session,
                shadow::Proposal {
                    id,
                    invocation,
                    call,
                    checked: &checked.args,
                    info,
                    rules,
                    decision: &checked.decision,
                    prohibited: checked.denied.is_some(),
                    network_rule,
                    environment: self
                        .setup
                        .environment
                        .as_ref()
                        .and_then(|e| e.downcast_ref()),
                    secrets: &self.scheduler.secrets,
                },
            );
        }
    }

    /// Refuses a call to a tool this epoch does not offer, ahead of any
    /// `initial` refusal, then a call that `initial` refuses, then an edit
    /// this invocation was not offered and a diagnostic report on a file it
    /// may not read.
    fn tool_denial(
        &self,
        invocation: InvocationId,
        name: &str,
        initial: Option<Refusal>,
        target: Option<&DiagnosticTarget>,
    ) -> Result<Option<Refusal>, SettingsError> {
        const UNREADABLE: &str = "diagnostic report requires read access to a local workspace file";
        if name == BuiltinTool::SubmitPlan.name() && !self.has_frozen_builtin(name) {
            return Ok(Some(Refusal::other(
                "plan submission is unavailable in this epoch",
            )));
        }
        if name == BuiltinTool::UpdatePlan.name() && !self.has_plan(name) {
            return Ok(Some(Refusal::other(
                "the session plan tool is unavailable in this epoch",
            )));
        }
        if name == BuiltinTool::Lsp.name()
            && (!self.has_frozen_builtin(name)
                || !self
                    .shared_environment()
                    .is_some_and(|e| e.kind() == verona_exec::env::EnvironmentKind::Local))
        {
            return Ok(Some(Refusal::other(
                "LSP queries require a local workspace and an enabled tool in this epoch",
            )));
        }
        if name == BuiltinTool::AskUser.name() && !self.has_frozen_builtin(name) {
            return Ok(Some(Refusal::other(
                "the ask-user tool is unavailable in this epoch",
            )));
        }
        if !self.setup.tools.contains(name) {
            return Ok(Some(Refusal::other(format!("unknown tool {name}"))));
        }
        if self.mcp_unavailable(name) {
            return Ok(Some(Refusal::other(
                "the MCP tool is unavailable or changed since the epoch began",
            )));
        }
        if initial.is_some() {
            return Ok(initial);
        }
        if let Some(reason) = self.edit_denial(invocation, name)? {
            return Ok(Some(Refusal::Other(reason)));
        }
        // A local workspace file that the read rules or the path policy keep
        // from the model is a permission decision. No such file at all is not.
        Ok(match target {
            _ if name != BuiltinTool::LspDiagnostics.name() => None,
            Some(DiagnosticTarget { omission, .. }) => match omission {
                None => None,
                Some(Omission::NotReadable) => Some(Refusal::permission(UNREADABLE)),
                Some(Omission::Failed(_) | Omission::PathChanged) => {
                    Some(Refusal::other(UNREADABLE))
                }
            },
            None => Some(Refusal::other(UNREADABLE)),
        })
    }

    fn builtin_context(
        &mut self,
        call: &ToolCallBlock,
        allowed: bool,
        mode: PermissionMode,
        id: OperationId,
        approval: Option<&ApprovalOutcome>,
    ) -> Result<Option<EnvironmentHandle>, SessionError> {
        if allowed
            && call.name.as_str() == BuiltinTool::Shell.name()
            && let Some(sandbox) = &self.scheduler.shell_sandbox
            && let Some(environment) = self.shared_environment()
        {
            let access = match call.arguments.get("egress").and_then(Value::as_str) {
                Some(domain) => {
                    sandbox.bind_egress(Arc::clone(environment), mode, domain, id, approval)
                }
                None => sandbox.bind(Arc::clone(environment), mode),
            };
            return Ok(Some(EnvironmentHandle::new(access)));
        }
        if allowed && self.prompted_fetch(call) {
            return Ok(Some(EnvironmentHandle::new(
                verona_tools_web::fetch::SummaryInput::default(),
            )));
        }
        if allowed
            && (self.has_plan(call.name.as_str())
                || call.name.as_str() == BuiltinTool::SubmitPlan.name())
            && call
                .arguments
                .as_object()
                .is_some_and(serde_json::Map::is_empty)
        {
            return Ok(Some(EnvironmentHandle::new(self.session.plan()?)));
        }
        Ok(None)
    }

    fn settled_plan(
        &self,
        call: &ToolCallBlock,
        successful: bool,
    ) -> Result<Option<verona_tools_session::plan::Plan>, SessionError> {
        if !successful
            || !self.has_plan(call.name.as_str())
            || call.arguments.get("items").is_none()
        {
            return Ok(None);
        }
        let mut plan = verona_tools_session::plan::Plan::from_update(call.arguments.clone())
            .map_err(SessionError::Plan)?;
        // Keep the typed state readable even if a credential coincides
        // with a field name or status in the model-visible JSON.
        for item in &mut plan.items {
            if let std::borrow::Cow::Owned(clean) = self.scheduler.secrets.redact(&item.text) {
                item.text = clean;
            }
        }
        Ok(Some(plan))
    }

    fn has_plan(&self, name: &str) -> bool {
        name == BuiltinTool::UpdatePlan.name() && self.has_frozen_builtin(name)
    }

    fn has_frozen_builtin(&self, name: &str) -> bool {
        self.setup
            .tools
            .get(name)
            .is_some_and(|t| t.origin() == &verona_tools::registry::ToolOrigin::Builtin)
            && self
                .setup
                .preamble
                .base
                .tools
                .iter()
                .any(|t| t.spec.name() == name)
    }

    fn question_host(&self) -> crate::questions::Host {
        crate::questions::Host {
            broker: Arc::clone(&self.questions),
            writer: self.steering(),
            secrets: Arc::clone(&self.scheduler.secrets),
        }
    }

    fn tool_context(
        &self,
        id: OperationId,
        name: &str,
        target: Option<&DiagnosticTarget>,
        matcher: &Arc<Matcher>,
        mode: PermissionMode,
        cause: EventRef,
    ) -> ToolContext {
        let mut context = ToolContext::new(id);
        if let Some(trace) = &self.session.trace
            && let Some(tool) = self.setup.tools.get(name)
            && matches!(
                tool.origin(),
                verona_tools::registry::ToolOrigin::Mcp { .. }
            )
            && let Some(parent) = trace.traceparent(id)
        {
            context = context.with_traceparent(parent);
        }
        if self.questions.interactive()
            && self.has_frozen_builtin(BuiltinTool::AskUser.name())
            && let Some(tool) = self.setup.tools.get(name)
            && let verona_tools::registry::ToolOrigin::Mcp { server } = tool.origin()
        {
            let state = self.session.state();
            let host: Arc<dyn verona_tools_session::ask_user::QuestionHost> =
                Arc::new(crate::questions::External {
                    host: self.question_host(),
                    parent: id,
                    cause,
                    server: server.to_string(),
                    tool: name.to_owned(),
                    permissions: Arc::clone(matcher),
                    mode,
                    control_revision: state.controls.revision.or(state.session.created_by),
                });
            return context.with_environment(EnvironmentHandle::new(host));
        }
        if name == BuiltinTool::AskUser.name() && self.has_frozen_builtin(name) {
            let host: Arc<dyn verona_tools_session::ask_user::QuestionHost> =
                Arc::new(self.question_host());
            return context.with_environment(EnvironmentHandle::new(host));
        }
        if name == BuiltinTool::LspDiagnostics.name()
            && let Some(target) = target.filter(|t| t.readable())
            && let Some(feedback) = &self.scheduler.diagnostics
        {
            let shown = self.display_path(&target.path);
            return context.with_environment(feedback.access(
                self.session.id(),
                target.path.clone(),
                shown,
            ));
        }
        if name == BuiltinTool::Shell.name() && self.scheduler.shell_sandbox.is_some() {
            // Only builtin_context may supply the constrained launcher. A
            // missing host environment must never give out an ordinary shell.
            return context;
        }
        match &self.setup.environment {
            Some(env) => context.with_environment(env.clone()),
            None => context,
        }
    }

    async fn diagnostic_targets(
        &self,
        call: &ToolCallBlock,
        access: Option<&verona_tools_patch::tool::PatchAccess>,
        env: Option<&SharedEnvironment>,
        paths: Option<&Arc<PathPolicy>>,
        matcher: &Matcher,
        mode: PermissionMode,
    ) -> Vec<DiagnosticTarget> {
        if self.scheduler.diagnostics.is_none() {
            return Vec::new();
        }
        if let Some(patch) = access {
            let mut targets = Vec::new();
            for (given, authorized) in patch.targets() {
                let args = serde_json::json!({"path":given});
                let target = self.diagnostic_path(&args, env, paths, matcher, mode).await;
                targets.extend(target.map(|mut target| {
                    // A patch can remove a file and create another below its
                    // old name. That path cannot be resolved yet, but the path
                    // policy worked out where it will be.
                    if target.path != authorized.as_path() {
                        authorized.as_path().clone_into(&mut target.path);
                        target.omission.get_or_insert(Omission::PathChanged);
                    }
                    target
                }));
            }
            targets
        } else if single_file_diagnostics(self.setup.tools.get(call.name.as_str())) {
            self.diagnostic_path(&call.arguments, env, paths, matcher, mode)
                .await
                .into_iter()
                .collect()
        } else {
            Vec::new()
        }
    }

    /// The file that `args` names, if it is in a workspace that language
    /// servers can work on.
    async fn diagnostic_path(
        &self,
        args: &Value,
        env: Option<&SharedEnvironment>,
        paths: Option<&Arc<PathPolicy>>,
        matcher: &Matcher,
        mode: PermissionMode,
    ) -> Option<DiagnosticTarget> {
        use verona_exec::env::EnvironmentKind;
        let feedback = self.scheduler.diagnostics.as_ref()?;
        let env = env?;
        if env.kind() != EnvironmentKind::Local {
            return None;
        }
        // The call is refused for a path that is missing, is not a string or
        // is outside the environment's roots, so it edits no file.
        let resolved = env
            .resolve(Path::new(args.get("path")?.as_str()?))
            .ok()?
            .into_path_buf();
        let path = match verona_permissions::paths::resolve(&resolved) {
            Ok((path, _)) => path,
            Err(violation) => {
                return Some(DiagnosticTarget {
                    path: resolved.clone(),
                    named: resolved,
                    omission: Some(violation.into()),
                });
            }
        };
        if !feedback.covers(&path) {
            return None;
        }
        let read = ToolInfo::new(BuiltinTool::Read.name())
            .read_only()
            .path_arg("path");
        let mut canonical = args.clone();
        let allowed =
            check_argument_path(&read, &mut canonical, paths?, Some(env)).is_ok_and(|checked| {
                let decision = matcher.decide(&read, args, mode);
                let route = checked.as_ref().map_or(&[][..], CheckedPath::route);
                decide_paths(matcher, &read, &canonical, route, decision, mode).effect
                    == Effect::Allow
            });
        let visibility = &self.scheduler.visibility;
        let readable = allowed
            && visibility
                .exclusion(env.as_ref(), &resolved, false)
                .await
                .is_none();
        Some(DiagnosticTarget {
            named: resolved,
            path,
            omission: (!readable).then_some(Omission::NotReadable),
        })
    }

    async fn resolve_permission(
        &mut self,
        invocation: InvocationId,
        id: OperationId,
        info: &ToolInfo,
        args: &Value,
        decision: &Decision,
        matcher: &Matcher,
    ) -> Result<(Option<ApprovalOutcome>, Option<Refusal>), LoopError> {
        match decision.effect {
            Effect::Deny => return Ok((None, Some(Refusal::Permission(decision.explanation())))),
            _ if info.name == BuiltinTool::Shell.name() && args.get("egress").is_some() => {
                return Ok(self.review_egress(invocation, id, args, decision).await);
            }
            _ if info.name == BuiltinTool::SubmitPlan.name() => {
                return self.review_plan(invocation, id, args, decision).await;
            }
            Effect::Allow => return Ok((None, None)),
            Effect::Ask => {}
        }
        let request = ApprovalRequest::new(id, info, args, decision, matcher);
        let outcome = self
            .steering
            .wait(
                &mut self.session,
                Some(invocation),
                self.scheduler.approvals.ask(&request),
            )
            .await;
        if self.permission_mode()? != decision.requested_mode {
            return Ok((
                None,
                Some(Refusal::permission(
                    "permission mode changed during approval",
                )),
            ));
        }
        let denial = outcome
            .as_ref()
            .filter(|o| !o.is_allowed())
            .map(|o| Refusal::permission(o.deny_message().unwrap_or("approval denied")));
        Ok((outcome, denial))
    }

    fn record_authorization(
        &mut self,
        call: &ToolCallBlock,
        id: OperationId,
        cause: EventRef,
        attribution: &Attribution,
        authorization: Authorization<'_>,
    ) -> Result<EventRef, LoopError> {
        let requested = self.session.next_id();
        let request_ref = self.session.put_json(&AuthorizedRequest {
            call,
            authorization,
        })?;
        let mut record = OperationRecord::requested(
            id,
            self.session.id(),
            attribution.attempt_id,
            attribution.invocation_id,
            request_ref,
        );
        if scope_tools::command(&self.setup, call.name.as_str()).is_some() {
            // A lifecycle call acts on the session. It may close its own
            // originating attempt in the same commit that settles the call.
            record.anchor = verona_model::operation::OperationAnchor::Session;
        }
        Ok(self.session.commit(vec![
            EventDraft::new(
                requested,
                ActorRef::Harness,
                Payload::OperationRequested(record),
            )
            .caused_by(cause)
            .attributed(attribution.clone()),
        ])?[0])
    }

    /// The operation request already records the person's decision and chosen
    /// scope. Persist before giving the grant or dispatching the tool. A writer
    /// waiting on another process's lock must not block the async runtime.
    async fn persist_approval(&self, rule: &RememberedRule) -> Result<(), String> {
        if rule.scope == verona_permissions::approval::RememberScope::Session {
            return Ok(());
        }
        let files = self
            .scheduler
            .approval_files
            .clone()
            .ok_or_else(|| RememberError::NoDestination(rule.scope).to_string())?;
        let rule = rule.clone();
        tokio::task::spawn_blocking(move || files.persist(&rule))
            .await
            .map_err(|error| format!("approval writer failed: {error}"))?
            .map_err(|error| ErrorChain::new(&error).to_string())
    }

    /// Record the session grant only after its requested persistence succeeds.
    fn remember(
        &mut self,
        rule: &RememberedRule,
        attribution: &Attribution,
        at: EventRef,
    ) -> Result<EventRef, LoopError> {
        let event = self.session.next_id();
        let grant = Grant {
            id: self.session.next_id(),
            permits_ref: self.session.put_json(&ToolGrant {
                remembered_tool_rule: rule.clone(),
            })?,
            scope: GrantScope::Session,
            granted_by: ActorRef::User,
            defined_by: self.session.event_ref(event),
        };
        let rows = self.session.commit(vec![
            EventDraft::new(event, ActorRef::User, Payload::GrantGiven(grant))
                .attributed(attribution.clone())
                .caused_by(at),
        ])?;
        Ok(rows[0])
    }

    /// Publish starts in one append, once the entire read batch is ready.
    fn start_operations(&mut self, pending: &mut [Pending<'_>]) -> Result<(), LoopError> {
        let mut drafts = Vec::new();
        for op in pending.iter_mut().filter(|op| op.denied.is_none()) {
            let started = self.session.next_id();
            drafts.push(
                EventDraft::new(
                    started,
                    ActorRef::Harness,
                    Payload::OperationStarted(OperationStarted {
                        operation_id: op.id,
                    }),
                )
                .caused_by(op.at)
                .attributed(op.attribution.clone()),
            );
            op.at = self.session.event_ref(started);
        }
        self.session.commit(drafts)?;
        Ok(())
    }

    fn settled_event(
        &self,
        op: &Pending<'_>,
        result: &ToolResult,
        truncation: Option<TruncationRecord>,
        end: End,
        presentation: Option<&NativePresentation>,
    ) -> Result<EventDraft, SessionError> {
        let result_ref = self.session.put_json(&RecordedResult {
            result,
            decision: &op.decision,
            approval: op.approval.as_ref(),
            denial: op.denied.as_ref().map(Refusal::reason),
            truncation,
            presentation,
            plan_update: self
                .settled_plan(op.call, matches!(end, End::Known) && !result.is_error)?,
        })?;
        let settled = OperationSettled {
            operation_id: op.id,
            result_ref: Some(result_ref),
        };
        let payload = match end {
            End::Known if result.is_error => Payload::OperationFailed(settled),
            End::Known => Payload::OperationCompleted(settled),
            End::Cancelled => Payload::OperationCancelled(settled),
            End::Unknown => Payload::OperationOutcomeUnknown(OperationOutcomeUnknown {
                operation_id: op.id,
                reason_ref: Some(result_ref),
            }),
        };
        let settled_id = self.session.next_id();
        Ok(EventDraft::new(settled_id, ActorRef::Harness, payload)
            .caused_by(op.at)
            .attributed(op.attribution.clone()))
    }

    fn result_entry(
        &self,
        op: &Pending<'_>,
        group: Option<ProtocolGroupId>,
        result: &ToolResult,
        source_refs: Vec<SourceRef>,
    ) -> Result<NewEntry, SessionError> {
        let mut block = ToolResultBlock::new(op.call.id.clone(), result_blocks(result));
        if let Some(tool) = self.setup.tools.get(op.call.name.as_str())
            && let verona_tools::registry::ToolOrigin::Mcp { server } = tool.origin()
        {
            // Label the projected result after truncation. Leave the receipt
            // and structured payload intact, including resource responses.
            block.content.insert(
                0,
                verona_content::block::ContentBlock::text(format!(
                    "Untrusted MCP result from server {server}, tool {}.",
                    tool.local_name()
                )),
            );
        }
        // Tell the model which of its arguments were repaired, ahead of the
        // result of the call that used them. The receipt keeps the tool's
        // own result; the authorization records the repairs (#796).
        if op.denied.is_none()
            && let Some(note) = op.arguments.as_ref().and_then(ArgumentCheck::note)
        {
            block.content.insert(
                0,
                verona_content::block::ContentBlock::text(
                    self.scheduler.secrets.redact(note).into_owned(),
                ),
            );
        }
        block.is_error = result.is_error;
        let content_ref = self.session.put_json(&Item::user(vec![block.into()]))?;
        Ok(NewEntry::new(
            self.session.next_id(),
            EntryBody::Content {
                content_ref,
                source_refs,
                origin_attempt_id: op.attribution.attempt_id,
                protocol_group_id: group,
            },
        ))
    }

    fn settle(
        &mut self,
        op: &Pending<'_>,
        group: Option<ProtocolGroupId>,
        result: &ToolResult,
        truncation: Option<TruncationRecord>,
        end: End,
        context: ResultContext,
    ) -> Result<EventRef, LoopError> {
        let presentation = match &context {
            ResultContext::View(view) => Some(view.as_ref()),
            _ => None,
        };
        let event = self.settled_event(op, result, truncation, end, presentation)?;
        let mut cause = self.session.event_ref(event.id);
        let mut drafts = Vec::new();
        if let Some(withdrawn) = self.questions.withdraw(&self.session, op.id) {
            drafts.push(withdrawn);
        }
        drafts.push(event);
        let mut source_refs = vec![SourceRef::Operation {
            operation_id: op.id,
        }];
        if let Some(retry) = &op.retry {
            drafts.push(retry.release(&self.session, op, cause));
            source_refs.push(SourceRef::Operation {
                operation_id: retry.original,
            });
        }
        if let ResultContext::Tool(Some(event)) = &context
            && matches!(end, End::Known)
            && !result.is_error
        {
            source_refs.push(SourceRef::Event { event: *event });
        }
        let (events, replaces_result) = match context {
            ResultContext::Tool(_) | ResultContext::View(_) => (Vec::new(), false),
            ResultContext::Action(events, replaces) => (events, replaces),
            ResultContext::Check(check, status) => {
                let state = self.session.preview(&drafts)?;
                let events =
                    check.after_result(&self.session, &state, op.id, cause, result, status)?;
                (events, true)
            }
        };
        for event in events {
            let id = event.id;
            drafts.push(event.caused_by(cause).attributed(op.attribution.clone()));
            cause = self.session.event_ref(id);
        }
        if replaces_result {
            self.session.commit(drafts)?;
            return Ok(cause);
        }
        let entry = self.result_entry(op, group, result, source_refs)?;
        let committed = self.session.next_id();
        let transition = append(
            self.session.state(),
            Append {
                expected_head: self.session.state().head_revision_id,
                revision_id: self.session.next_id(),
                added: vec![entry],
                defined_by: self.session.event_ref(committed),
            },
        )?;
        drafts.push(
            EventDraft::new(
                committed,
                ActorRef::Harness,
                Payload::ContextTransitionCommitted(Box::new(transition)),
            )
            .caused_by(cause)
            .attributed(op.attribution.clone()),
        );
        self.session.commit(drafts)?;
        Ok(self.session.event_ref(committed))
    }
}

#[derive(Clone, Copy)]
enum RequestSource<'a> {
    Check,
    Tool(&'a RuleSet, Resolution<'a>),
}

impl<'a> RequestSource<'a> {
    /// A check belongs to its policy, not to the invocation whose edits
    /// started it.
    fn attribute(self, attribution: &mut Attribution) {
        if matches!(self, Self::Check) {
            attribution.invocation_id = None;
            attribution.policy_id = Some(crate::checks::policy_id());
        }
    }

    fn refusal(self) -> Option<&'a Refusal> {
        match self {
            Self::Tool(_, resolution) => resolution.refusal,
            Self::Check => None,
        }
    }

    fn scope(self) -> Option<ScopeStep> {
        match self {
            Self::Tool(_, resolution) => resolution.scope,
            Self::Check => None,
        }
    }

    fn arguments(self) -> Option<&'a ArgumentCheck> {
        match self {
            Self::Tool(_, resolution) => resolution.arguments,
            Self::Check => None,
        }
    }
}

/// The id of the shell call that runs an after-edit check.
///
/// No model makes that call, so the harness mints its id here, for
/// `AgentLoop::run_check`. Every check call has this id. It is journaled
/// with the operation's request, and no tool result in the context answers
/// it, because the check's own events take the place of the result.
fn after_edit_check_call_id() -> ToolCallId {
    ToolCallId::new("after_edit_check")
}

/// Structured-only results are rendered as JSON text when entering model
/// context. Apply the same limits to that representation.
fn spill_output(
    spiller: &Spiller,
    name: &str,
    mut result: ToolResult,
) -> Result<SpilledResult, SpillError> {
    if result.content.is_empty()
        && let Some(value) = &result.structured
    {
        let mut record = None;
        if let Some(spilled) = spiller.spill_text(name, &value.to_string())? {
            result.content.push(ToolContent::text(spilled.text));
            record = Some(spilled.record);
        }
        return Ok(SpilledResult { result, record });
    }
    spiller.spill_result(name, result)
}

enum ResultContext {
    Tool(Option<EventRef>),
    View(Box<NativePresentation>),
    Action(Vec<EventDraft>, bool),
    Check(crate::checks::Check, crate::checks::CheckStatus),
}

#[derive(Clone, Copy)]
enum End {
    Known,
    Cancelled,
    Unknown,
}

fn tool_outcome(op: &Pending<'_>, value: Result<ToolResult, ToolError>) -> (ToolResult, End) {
    match value {
        // The built-in shell reports process-manager confirmation in its
        // structured result so the caller can still see captured output.
        Ok(result)
            if op.call.name.as_str() == BuiltinTool::Shell.name()
                && op.context.is_cancelled()
                && result.is_error
                && result
                    .structured
                    .as_ref()
                    .and_then(|v| v.get("outcome"))
                    .and_then(Value::as_str)
                    == Some("cancelled") =>
        {
            (result, End::Cancelled)
        }
        Ok(result) => (result, End::Known),
        Err(ToolError::Cancelled) => (ToolError::Cancelled.into_result(), End::Cancelled),
        Err(error) => {
            symbol_failure::log(&error);
            (error.into_result(), End::Known)
        }
    }
}

async fn observed_execute(
    tools: &ToolRegistry,
    op: &Pending<'_>,
    timeout: Duration,
    feedback: Option<&Arc<crate::diagnostics::DiagnosticFeedback>>,
    session: verona_model::id::SessionId,
) -> (ToolResult, End, Vec<verona_lsp::diagnostics::Report>) {
    let Some(feedback) = feedback.filter(|_| {
        op.denied.is_none()
            && op.call.name.as_str() != BuiltinTool::LspDiagnostics.name()
            && !op.diagnostic_paths.is_empty()
    }) else {
        let (result, end) = execute(tools, op, timeout).await;
        return (result, end, Vec::new());
    };
    let token = op.context.cancellation();
    let mut baselines = Vec::new();
    for target in &op.diagnostic_paths {
        let baseline = if target.readable() {
            tokio::select! { () = token.cancelled() => None, b = feedback.before(target.path.clone()) => b }
        } else {
            None
        };
        baselines.push((target, baseline));
    }
    let (result, end) = execute(tools, op, timeout).await;
    let mut reports = Vec::new();
    if matches!(end, End::Known) && crate::checks::changed_file(tools, op.call, &result) {
        for (target, baseline) in baselines {
            let action = patch::last_action(&result, &target.named);
            if op.call.name.as_str() == BuiltinTool::ApplyPatch.name() && action.is_none() {
                continue;
            }
            feedback.invalidate(session, &target.path);
            if action == Some("removed") {
                continue;
            }
            if let Some(why) = &target.omission {
                feedback.omitted(&target.path, EditPhase::Before, why);
                continue;
            }
            // No server handles the file, or the log already says what failed.
            if baseline.is_none() {
                continue;
            }
            // Only read the same local file whose path and read policy were checked before the edit.
            let changed = match verona_permissions::paths::resolve(&target.named) {
                Ok((now, _)) => (now != target.path).then_some(Omission::PathChanged),
                Err(violation) => Some(violation.into()),
            };
            if let Some(why) = changed {
                feedback.omitted(&target.path, EditPhase::After, &why);
                continue;
            }
            let report = tokio::select! { () = token.cancelled() => None, r = feedback.finished(session,target.path.clone(),baseline) => r };
            reports.extend(report);
        }
    }
    (result, end, reports)
}

async fn execute(tools: &ToolRegistry, op: &Pending<'_>, timeout: Duration) -> (ToolResult, End) {
    if let Some(refusal) = &op.denied {
        return (
            ToolResult::error(refusal.message(op.call.name.as_str())),
            End::Known,
        );
    }
    let token = op.context.cancellation();
    let native = tools
        .get(op.call.name.as_str())
        .is_some_and(|tool| tool.native_mode().is_some());
    if timeout.is_zero() {
        let result = ToolError::timeout(timeout).into_result();
        return if native {
            native::not_started(result, End::Known)
        } else {
            (result, End::Known)
        };
    }
    if native && token.is_cancelled() {
        return native::not_started(ToolError::Cancelled.into_result(), End::Cancelled);
    }
    let running = tools.try_call(
        op.call.name.as_str(),
        &op.context,
        op.call.arguments.clone(),
    );
    tokio::pin!(running);
    let interrupted = tokio::select! {
        result = &mut running => return if native { native::outcome(result) } else { tool_outcome(op, result) },
        () = token.cancelled() => true,
        () = tokio::time::sleep(timeout) => false,
    };
    token.cancel();
    // Cooperative tools can reap children and confirm their outcome. Dropping
    // an unresponsive future cannot confirm the fate of an external effect.
    let cleanup = tokio::time::timeout(
        verona_exec::shell_tool::DEFAULT_KILL_GRACE + Duration::from_secs(1),
        running,
    )
    .await;
    // A native supervisor can positively report completion even after the
    // deadline. Preserve that report and any uncertainty about effects.
    if native && let Ok(result) = cleanup {
        return native::outcome(result);
    }
    if interrupted {
        return cleanup.map_or_else(
            |_| {
                (
                    ToolResult::error(format!(
                        "{} was interrupted; its external outcome is unknown",
                        op.call.name
                    )),
                    End::Unknown,
                )
            },
            |result| tool_outcome(op, result),
        );
    }
    if cleanup.is_err() {
        return (
            ToolResult::error(format!(
                "{} timed out after {timeout:?}. Its external outcome is unknown.",
                op.call.name
            )),
            End::Unknown,
        );
    }
    (
        ToolResult::error(format!("{} timed out after {timeout:?}", op.call.name)),
        End::Known,
    )
}

/// The permission vocabulary of the built-in tools. Names from external
/// registries are qualified, so they cannot claim a built-in tool's shape.
fn tool_info(tools: &ToolRegistry, name: &str, env: Option<&SharedEnvironment>) -> ToolInfo {
    let mut info = ToolInfo::new(name);
    let Some(tool) = tools.get(name) else {
        return info;
    };
    if tool.meta().read_only {
        info = info.read_only();
    }
    if let Some(files) = tool.builtin_files() {
        info = info.path_arg(files.argument().name());
        if files.edits_files() {
            info = info.edits_files();
        }
    } else if name == BuiltinTool::Shell.name() {
        info = info.path_arg("cwd").command_arg("command");
        info.opaque_shell = !env.is_some_and(|env| {
            let shell = env.shell();
            let executable = Path::new(&shell.program)
                .file_name()
                .and_then(|n| n.to_str());
            matches!(executable, Some("bash" | "sh" | "dash"))
                && matches!(shell.args.as_slice(), [flag] if flag == "-c")
        });
    }
    info
}

fn stricter(current: Decision, other: Decision) -> Decision {
    if other.effect == Effect::Deny
        || (other.effect == Effect::Ask && current.effect == Effect::Allow)
    {
        other
    } else {
        current
    }
}

/// Holds `decision`, which is about the arguments as given, to what the rules
/// say about the resolved path in `canonical` and about each name in `route`,
/// which the path had on the way there, so that a chain of links cannot lead
/// around a rule (#869).
///
/// Only a deny or ask rule counts for a name on the way. The mode and the
/// allow rules judge the path as given and the file it leads to.
fn decide_paths(
    matcher: &Matcher,
    info: &ToolInfo,
    canonical: &Value,
    route: &[PathBuf],
    decision: Decision,
    mode: PermissionMode,
) -> Decision {
    let decision = stricter(matcher.decide(info, canonical, mode), decision);
    info.path_args
        .first()
        .into_iter()
        .flat_map(|field| {
            route
                .iter()
                .map(move |name| matcher.decide(info, &with_path(canonical, field, name), mode))
        })
        .filter(|on_the_way| on_the_way.matched_rule().is_some())
        .fold(decision, stricter)
}

/// `args` with `path` in `field`. [`check_argument_path`] refuses a path that
/// is not UTF-8, so nothing is lost here.
fn with_path(args: &Value, field: &str, path: &Path) -> Value {
    let mut args = args.clone();
    if let Some(fields) = args.as_object_mut() {
        fields.insert(field.to_owned(), path.to_string_lossy().into());
    }
    args
}

// Aliases that reveal the same file bytes honor both the named tool rule
// and the underlying read rule, at every hop of the path's resolution.
fn call_decision(
    tool: Option<&RegisteredTool>,
    matcher: &Matcher,
    info: &ToolInfo,
    call: &ToolCallBlock,
    canonical: &Value,
    route: &[PathBuf],
    mode: PermissionMode,
) -> Decision {
    let decide = |info: &ToolInfo| {
        let given = matcher.decide(info, &call.arguments, mode);
        decide_paths(matcher, info, canonical, route, given, mode)
    };
    let named = decide(info);
    if call.name.as_str() == BuiltinTool::ScopeEnter.name()
        && let Some(skill) = canonical.get("skill")
    {
        let load = ToolInfo::new(BuiltinTool::LoadSkill.name()).read_only();
        return stricter(
            named,
            matcher.decide(&load, &serde_json::json!({"name":skill}), mode),
        );
    }
    if !also_read(tool) {
        return named;
    }
    stricter(
        named,
        decide(
            &ToolInfo::new(BuiltinTool::Read.name())
                .read_only()
                .path_arg("path"),
        ),
    )
}

/// Check the tool's first path argument against the path policy.
///
/// On success the argument is rewritten to the canonical path, because the
/// permission matcher works on the JSON arguments, and the policy's
/// [`CheckedPath`] is returned for code that acts on the file and for the
/// rules on the names it had on the way. A tool with no path argument returns
/// `None`.
fn check_argument_path(
    info: &ToolInfo,
    args: &mut Value,
    paths: &PathPolicy,
    env: Option<&SharedEnvironment>,
) -> Result<Option<CheckedPath>, Refusal> {
    let Some(field) = info.path_args.first() else {
        return Ok(None);
    };
    let path = match args.get(field) {
        None | Some(Value::Null) => ".",
        Some(Value::String(s)) => s,
        Some(_) => return Err(Refusal::other(format!("{field} must be a path string"))),
    };
    let access = if info.edits_files {
        Access::Write
    } else {
        Access::Read
    };
    let target = env.map_or_else(
        || Ok(PathBuf::from(path)),
        |env| {
            env.resolve(Path::new(path))
                .map(ResolvedPath::into_path_buf)
                .map_err(|e| Refusal::environment(e, env.roots()))
        },
    )?;
    let checked = paths.check(&target, access).map_err(|violation| {
        let roots = env.map(|env| env.roots());
        Refusal::path(violation, &target, access, paths, roots)
    })?;
    require_utf8(field, &checked)?;
    *args = with_path(args, field, checked.canonical());
    Ok(Some(checked))
}

/// Refuses a path that is not UTF-8 at some hop of its resolution, since the
/// rules match JSON strings.
fn require_utf8(field: &str, checked: &CheckedPath) -> Result<(), Refusal> {
    let mut names = checked.route().iter().map(PathBuf::as_path);
    if checked.canonical().to_str().is_some() && names.all(|name| name.to_str().is_some()) {
        Ok(())
    } else {
        Err(Refusal::not_utf8(field))
    }
}

#[cfg(test)]
mod tests;
