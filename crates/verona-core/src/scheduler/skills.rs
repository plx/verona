//! Install and route the built-in skill tool using the session's frozen catalog (#236).
use super::arguments::Checks;
use super::{
    ActorRef, AgentLoop, Append, Arc, ConcurrencyClass, End, EventDraft, EventRef, ExecutionResult,
    Grant, GrantScope, LoopError, Path, Payload, Pending, ProtocolGroupId, Refusal, ScheduleError,
    SourceRef, Spiller, ToolCallBlock, Value, append,
};
use crate::{
    capabilities::{ManualBindingError, ManualRecords, visible_manuals},
    controls::read_object,
    r#loop::LoopSetup,
    session::Session,
};
use std::collections::{BTreeMap, BTreeSet};
use verona_model::{
    capability,
    id::{AttemptId, EntryId, ObjectRef},
};
use verona_provider::request::{PreambleSource, SystemBlock, ToolDefinition, ToolSpec};
use verona_skills::{
    load::{LoadSkill, parse_resource_uri, resolve_resource},
    scope::{ManualReferences, ScopedSkill, extend_schema},
    skill::SkillName,
    snapshot::{Available, DEFAULT_LISTING_BYTES, Snapshot},
};
use verona_tools::registry::ToolOrigin;
use verona_tools::tool::Tool;
use verona_types::BuiltinTool;
use verona_types::resource::{ResourceKind, ResourceName};

const SOURCE: PreambleSource<'static> = PreambleSource::Builtin(BuiltinTool::LoadSkill.name());
const MANUAL_INDEX: PreambleSource<'static> = PreambleSource::Block("package-manual-index");

/// Only selected aliases are public. Hold references in the installed
/// dispatcher, independent of a tool receipt or any tool output (#1586).
#[derive(Default)]
struct Manuals {
    aliases: BTreeMap<ResourceName, Arc<ManualReferences>>,
    listing: String,
}

impl Manuals {
    fn register(
        session: &Session,
        setup: &LoopSetup,
        catalog: &Snapshot,
    ) -> Result<Self, ManualBindingError> {
        let mut registered = Self::default();
        let Some(packages) = setup.preamble.load_packages(session.store())? else {
            return Ok(registered);
        };
        let index = setup.preamble.capability_index();
        let used = if index.is_empty() {
            0
        } else {
            capability::Index::HEADING.len() + index.lines().len()
        };
        let limit = catalog.max_listing_bytes.saturating_sub(used);
        let mut recorded = ManualRecords::new(session, &packages, None);
        for (alias, label) in packages.prepared().bindings().aliases() {
            if alias.kind != ResourceKind::Manual {
                continue;
            }
            let (references, summary) = recorded.register(label)?;
            registered
                .aliases
                .insert(alias.name.clone(), Arc::clone(references));
            let prefix = if registered.listing.is_empty() {
                "Available static manuals:\n"
            } else {
                "\n"
            };
            let line = format!("{prefix}{}: {summary}", alias.name);
            if line.len() <= limit.saturating_sub(registered.listing.len()) {
                registered.listing.push_str(&line);
            }
        }
        Ok(registered)
    }
}

pub(crate) fn install_skill_tool(
    session: &Session,
    setup: &mut LoopSetup,
    allowed: bool,
) -> Result<Option<Arc<LoadSkill>>, LoopError> {
    let reference = setup.preamble.skill_catalog_ref();
    if reference.is_none() && setup.preamble.package_index_ref().is_none() {
        return Ok(None);
    }
    // Apply the child's limit before reading native aliases or adding any
    // new guidance. Recorded epochs keep their original listing and schema.
    if !allowed {
        if session.epoch().is_none() {
            setup
                .preamble
                .base
                .system
                .retain(|block| block.source.as_preamble() != Some(MANUAL_INDEX));
            if let Some(reference) = reference {
                let catalog = read_object(session, reference)?;
                setup.preamble.omit_skills(&catalog);
            }
        }
        return Ok(None);
    }
    let recorded = setup.preamble.base.tools.iter().any(|t| {
        t.source.as_preamble() == Some(SOURCE) && t.spec.name() == BuiltinTool::LoadSkill.name()
    });
    if !recorded
        && (session.epoch().is_some()
            || setup.tools.contains(BuiltinTool::LoadSkill.name())
            || setup
                .preamble
                .base
                .tools
                .iter()
                .any(|t| t.spec.name() == BuiltinTool::LoadSkill.name()))
    {
        return Ok(None);
    }
    let catalog = match reference {
        Some(reference) => read_object(session, reference)?,
        None => Snapshot {
            max_listing_bytes: DEFAULT_LISTING_BYTES,
            available: Vec::new(),
        },
    };
    let native = !recorded
        || setup.preamble.base.tools.iter().any(|t| {
            t.source.as_preamble() == Some(SOURCE)
                && matches!(&t.spec,
            ToolSpec::Function { name, input_schema, .. }
            if name == BuiltinTool::LoadSkill.name() && input_schema["properties"].get("manual").is_some())
        });
    let manuals = if native {
        Manuals::register(session, setup, &catalog)?
    } else {
        Manuals::default()
    };
    if catalog.available.is_empty() && manuals.aliases.is_empty() {
        return Ok(None);
    }
    let tool = Arc::new(LoadSkill::new(Arc::new(catalog)).with_manuals(manuals.aliases));
    if !recorded {
        if !manuals.listing.is_empty() {
            setup
                .preamble
                .base
                .system
                .push(SystemBlock::new(MANUAL_INDEX, manuals.listing));
        }
        if !tool.catalog().available.is_empty()
            && crate::scope_tools::command(setup, BuiltinTool::ScopeEnter.name()).is_some()
            && crate::scope_tools::command(setup, BuiltinTool::ScopeFinish.name()).is_some()
        {
            for tool in &mut setup.preamble.base.tools {
                if let ToolSpec::Function {
                    name, input_schema, ..
                } = &mut tool.spec
                    && name == BuiltinTool::ScopeEnter.name()
                {
                    extend_schema(input_schema);
                }
            }
        }
        setup.preamble.base.tools.push(ToolDefinition::function(
            SOURCE,
            BuiltinTool::LoadSkill.name(),
            tool.description(),
            tool.input_schema(),
        ));
    }
    let registry = Arc::make_mut(&mut setup.tools);
    registry.unregister(BuiltinTool::LoadSkill.name());
    registry
        .register(ToolOrigin::Builtin, Arc::<LoadSkill>::clone(&tool))
        .map_err(ScheduleError::from)?;
    Ok(Some(tool))
}

impl AgentLoop {
    /// An old epoch or a restricted child must not gain a new route to an
    /// unavailable tool by guessing an argument.
    pub(super) fn scoped_skill(&self, call: &ToolCallBlock) -> Result<Option<ScopedSkill>, String> {
        let Some(skill) = call
            .arguments
            .get("skill")
            .filter(|_| call.name.as_str() == BuiltinTool::ScopeEnter.name())
        else {
            return Ok(None);
        };
        let offered = self.setup.preamble.base.tools.iter().any(|tool| {
            matches!(&tool.spec, ToolSpec::Function {name, input_schema,..}
                if name == BuiltinTool::ScopeEnter.name() && input_schema["properties"].get("skill").is_some())
        });
        let Some(catalog) = self.skill_catalog.as_deref().filter(|_| {
            offered
                && self.has_frozen_builtin(BuiltinTool::LoadSkill.name())
                && crate::scope_tools::command(&self.setup, BuiltinTool::ScopeFinish.name())
                    .is_some()
        }) else {
            return Err("Scoped skill activation is unavailable in this session.".into());
        };
        let path = self
            .session
            .state()
            .context
            .head()
            .ok_or("No active context.")?;
        let name = skill.as_str().ok_or("Expected a skill name.")?;
        let name = SkillName::new(name).map_err(|error| error.to_string())?;
        ScopedSkill::resolve(catalog.catalog(), path, &name, self.session.next_id())
            .map(Some)
            .map_err(|error| error.to_string())
    }

    pub(super) fn first_context_change(&self, calls: &[ToolCallBlock]) -> Option<usize> {
        calls.iter().position(|call| {
            self.activation(call)
                || crate::scope_tools::command(&self.setup, call.name.as_str())
                    .is_some_and(|c| c.changes_context(&call.arguments))
        })
    }

    pub(super) fn native_skill(&self, call: &ToolCallBlock) -> bool {
        call.name.as_str() == BuiltinTool::LoadSkill.name()
            && self.skill_catalog.is_some()
            && self.setup.tools.contains(BuiltinTool::LoadSkill.name())
    }

    /// A scope move can cut away its siblings. A batch of compatible activations can
    /// share one final transition, after all ordinary tool results.
    pub(super) fn settlement_order<'a>(
        &self,
        calls: &'a [ToolCallBlock],
        first: Option<usize>,
        activation_first: bool,
    ) -> Vec<(usize, &'a ToolCallBlock)> {
        let mut ordered: Vec<_> = calls.iter().enumerate().collect();
        ordered.sort_by_key(|(index, call)| {
            if activation_first {
                self.activation(call)
            } else {
                Some(*index) == first
            }
        });
        ordered
    }

    pub(super) fn ready_batch(&self, remaining: &[(usize, &ToolCallBlock)]) -> usize {
        let activation_batch = self.activation(remaining[0].1);
        remaining
            .iter()
            .take_while(|(_, call)| {
                self.activation(call) == activation_batch
                    && self
                        .setup
                        .tools
                        .get(call.name.as_str())
                        .is_some_and(|tool| tool.meta().concurrency == ConcurrencyClass::Read)
            })
            .count()
    }

    pub(super) fn resolve_skill_reads(
        &self,
        calls: &mut std::borrow::Cow<'_, [ToolCallBlock]>,
        checks: &Checks,
        refusals: &mut BTreeMap<usize, Refusal>,
    ) {
        if !self
            .setup
            .tools
            .get(BuiltinTool::Read.name())
            .is_some_and(|entry| matches!(entry.origin(), ToolOrigin::Builtin))
        {
            return;
        }
        for index in 0..calls.len() {
            let call = &calls[index];
            if call.name.as_str() != BuiltinTool::Read.name() {
                continue;
            }
            let native = checks.native_input(index);
            if !checks.allows_hooks(index) || (native.is_some() && refusals.contains_key(&index)) {
                continue;
            }
            let Some(path) = call.arguments.get("path").and_then(Value::as_str) else {
                continue;
            };
            let resolved = (|| {
                let Some((name, relative)) =
                    parse_resource_uri(path).map_err(|error| error.to_string())?
                else {
                    return Ok(None);
                };
                let skill = self
                    .skill_catalog
                    .as_ref()
                    .and_then(|c| c.catalog().package(&name))
                    .ok_or("unknown skill in the frozen catalog")?;
                if !self
                    .session
                    .state()
                    .context
                    .head()
                    .is_some_and(|path| capability::active(path).contains(&skill.manual_ref))
                {
                    return Err("load the skill before reading its bundled files".to_owned());
                }
                #[expect(
                    clippy::map_err_ignore,
                    reason = "the error is the path itself, which is not valid text"
                )]
                resolve_resource(skill, Path::new(relative))
                    .map_err(|error| error.to_string())?
                    .into_os_string()
                    .into_string()
                    .map(Some)
                    .map_err(|_| "skill resource path is not UTF-8".to_owned())
            })();
            match resolved {
                Ok(None) => {}
                Ok(Some(path)) => {
                    // Resolving a URI changes the final arguments after the
                    // hooks. Never authorize a value outside the native
                    // contract or record a rejected private path (#1582).
                    let args = &mut calls.to_mut()[index].arguments;
                    let supplied = std::mem::replace(&mut args["path"], Value::String(path));
                    if let Some(schema) = native
                        && let Err(error) = schema.validate(args)
                    {
                        args["path"] = supplied;
                        refusals.insert(index, Refusal::Other(error.to_string()));
                    }
                }
                Err(message) => {
                    refusals.insert(index, Refusal::Other(message));
                }
            }
        }
    }

    /// The scheduler's current top is the parent until this transaction
    /// commits. A grant for the new entry belongs to the opened attempt.
    pub(super) fn grant_scoped_skill(
        &self,
        skill: &ScopedSkill,
        events: &mut Vec<EventDraft>,
    ) -> Result<(), LoopError> {
        if let Some(Payload::ContextTransitionCommitted(change)) = events.last().map(|e| &e.payload)
            && let [opened] = change.opened.as_slice()
            && let Some(grant) = self.skill_grant(&skill.skill, skill.entry_id, Some(opened.id))?
        {
            events.push(grant);
        }
        Ok(())
    }

    /// A grant is control state. Commit it with the exact successful load,
    /// leaving attempt closure and unwind to the common revocation path.
    fn skill_grant(
        &self,
        skill: &Available,
        entry: EntryId,
        attempt: Option<AttemptId>,
    ) -> Result<Option<EventDraft>, LoopError> {
        let policy = &self.scheduler.skill_grants;
        if !policy.authorizes(skill) {
            return Ok(None);
        }
        let manual = read_object(&self.session, skill.manual_ref)?;
        let Some(permit) = policy.activate(skill, &manual, entry) else {
            return Ok(None);
        };
        let id = self.session.next_id();
        let scope = attempt.map_or(GrantScope::Session, |attempt_id| GrantScope::Attempt {
            attempt_id,
        });
        let grant = Grant {
            id: self.session.next_id(),
            permits_ref: self.session.put_json(&permit)?,
            scope,
            granted_by: ActorRef::Harness,
            defined_by: self.session.event_ref(id),
        };
        Ok(Some(EventDraft::new(
            id,
            ActorRef::Harness,
            Payload::GrantGiven(grant),
        )))
    }

    /// Resolve the exact arguments that succeeded in the installed dispatcher.
    /// Only a new skill activation is eligible for a grant. Retrying an
    /// omitted body must leave the original activation entry in force.
    fn skill_load(
        &self,
        args: &Value,
        active: &BTreeSet<ObjectRef>,
        visible: &BTreeSet<ObjectRef>,
    ) -> Result<(Vec<ObjectRef>, Option<&Available>), ManualBindingError> {
        let dispatcher = self
            .skill_catalog
            .as_ref()
            .ok_or(ManualBindingError::Unavailable)?;
        if let Some(selection) = dispatcher.manual(args)? {
            return Ok((selection.to_vec(), None));
        }
        let raw = args["name"]
            .as_str()
            .ok_or(ManualBindingError::Unavailable)?;
        let name = SkillName::new(raw)?;
        let origin = dispatcher
            .catalog()
            .package(&name)
            .ok_or(ManualBindingError::Inconsistent)?;
        if !active.contains(&origin.manual_ref) {
            return Ok((vec![origin.manual_ref], Some(origin)));
        }
        if visible.contains(&origin.manual_ref) {
            return Ok((Vec::new(), None));
        }
        let missing = self.session.missing_consultation(&name, visible)?;
        Ok((missing.into_iter().collect(), None))
    }

    /// Complete the operation receipts, native tool-result blocks and fresh capability
    /// entries in one append. A lost writer cannot leave a successful activation without
    /// its manual, or an unresolved call with a manual already loaded.
    pub(super) fn settle_capabilities(
        &mut self,
        pending: &[Pending<'_>],
        results: Vec<ExecutionResult>,
        group: Option<ProtocolGroupId>,
        spiller: &Spiller,
    ) -> Result<EventRef, LoopError> {
        use verona_model::entry::{CapabilityAction, Retention};
        let mut active = self
            .session
            .state()
            .context
            .head()
            .map_or_default(capability::active);
        let mut visible = if pending.iter().any(|op| self.native_skill(op.call)) {
            visible_manuals(&self.session)?
        } else {
            BTreeSet::new()
        };
        let mut loads = Vec::new();
        let mut grants = Vec::new();
        let mut loaded = self.active_tools()?;
        let mut entries = Vec::new();
        let mut drafts = Vec::new();
        let mut causes = Vec::new();
        for (op, (result, end, _)) in pending.iter().zip(results) {
            if matches!(end, End::Known) && !result.is_error && op.denied.is_none() {
                let (references, skill, covered) = if self.native_skill(op.call) {
                    let (refs, skill) = self.skill_load(&op.call.arguments, &active, &visible)?;
                    (refs, skill, &mut visible)
                } else {
                    (
                        self.tool_loads(op.call, &result, &mut loaded)?,
                        None,
                        &mut active,
                    )
                };
                for reference in references {
                    if covered.insert(reference) {
                        let id = self.session.next_id();
                        if let Some(skill) = skill {
                            grants.extend(self.skill_grant(skill, id, self.top_attempt()?)?);
                        }
                        loads.push(capability::entry(
                            id,
                            reference,
                            CapabilityAction::Add,
                            Retention::Region,
                        ));
                    }
                }
            }
            let spill = self.visible_result(spiller, op.call.name.as_str(), result)?;
            let event = self.settled_event(op, &spill.result, spill.record, end, None)?;
            causes.push(self.session.event_ref(event.id));
            drafts.push(event);
            entries.push(self.result_entry(
                op,
                group,
                &spill.result,
                vec![SourceRef::Operation {
                    operation_id: op.id,
                }],
            )?);
        }
        entries.extend(loads);
        let at = self.session.event_ref(self.session.next_id());
        let change = append(
            self.session.state(),
            Append {
                expected_head: self.session.state().head_revision_id,
                revision_id: self.session.next_id(),
                added: entries,
                defined_by: at,
            },
        )?;
        let mut event = EventDraft::new(
            at.event_id,
            ActorRef::Harness,
            Payload::ContextTransitionCommitted(Box::new(change)),
        );
        event.caused_by = causes;
        let mut attribution = pending[0].attribution.clone();
        attribution.operation_id = None;
        drafts.push(event.attributed(attribution));
        drafts.extend(grants.into_iter().map(|event| event.caused_by(at)));
        self.session.commit(drafts)?;
        Ok(at)
    }
}
