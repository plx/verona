//! Check tool arguments against the schema each invocation presented (#796).
//!
//! The scheduler checks a response's local tool calls while it resolves
//! them, after fallback dispatch and before the `BeforeTool` hooks, so hooks
//! and permission rules see the arguments the tool will receive. A call
//! whose arguments still fail after repair is refused with the
//! [`ArgumentErrors`](verona_tools::validate::ArgumentErrors) text. A
//! repaired call runs with the repaired arguments, its authorization records
//! each repair, and the model reads a note about them with the result. A
//! hook's rewrite is checked again without repair.
//!
//! A `call_tool` call's own arguments, the envelope that names the target
//! and holds its arguments, are checked the same way before the dispatch
//! reads them (#912). Its target's arguments are then checked as the
//! target's own.
//!
//! Native calls (#1582) require their original epoch, projection and
//! registered contract. Never repair these calls or pass a rejected
//! proposal to a hook.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde::Serialize;
use verona_context::tool_catalog::complete_sources;
use verona_hooks::HandlerName;
use verona_model::id::ObjectRef;
use verona_provider::adapter::{SourceMap, Transformation};
use verona_provider::request::{CanonicalRequest, RequestSourceRef, ToolSpec};
use verona_tools::validate::{ArgumentErrors, Checked, CompiledSchema, NativeSchema, RepairKind};
use verona_types::BuiltinTool;

use super::{AgentLoop, Refusal, ToolCallBlock, Value};
use crate::prepare::RequestPreamble;
use crate::scope_tools;

/// The input schemas one provider request presented, by tool name.
///
/// These are the function definitions in the request's preamble, with any
/// model-specific variant already applied, and the definitions loaded by a
/// tool search earlier on the path. A provider's native tool has no schema
/// here, so it is not checked locally.
#[derive(Debug, Default)]
pub(super) struct Presented {
    schemas: BTreeMap<String, Arc<Value>>,
    // Keep all native names, including deferred ones. A reply naming a tool
    // absent from the actual request must fail closed.
    native: BTreeSet<String>,
    // A refresh can remove fallback dispatch while a reply is in flight.
    pub(super) dispatch: bool,
    preamble: Option<ObjectRef>,
    // The generating epoch owns the reverse map. Only a mapped definition
    // also present in schemas can be invoked by this response.
    modes: BTreeMap<String, String>,
}

impl Presented {
    pub(super) fn of(
        request: &CanonicalRequest,
        epoch: &RequestPreamble,
        preamble: ObjectRef,
        sources: &SourceMap,
        changes: &[Transformation],
    ) -> Self {
        let modes: BTreeMap<_, _> = epoch
            .modes()
            .map(|(name, mode)| (mode.spelling(name).to_owned(), name.to_owned()))
            .collect();
        let complete = (!modes.is_empty()).then(|| complete_sources(sources, changes));
        let mut schemas = BTreeMap::new();
        let mut offer = |source: &RequestSourceRef, name: &str, schema: &Value| {
            let mode = modes.get(name);
            if (mode.is_some() || name == BuiltinTool::CallTool.name())
                && complete
                    .as_ref()
                    .is_some_and(|mapped| !mapped.contains(source))
            {
                return;
            }
            let logical = mode.map_or(name, String::as_str);
            schemas.insert(logical.to_owned(), Arc::new(schema.clone()));
        };
        for tool in &request.preamble.tools {
            if let ToolSpec::Function {
                name, input_schema, ..
            } = &tool.spec
            {
                offer(&tool.source, name, input_schema);
            }
        }
        for item in &request.items {
            if let Some(load) = &item.tool_load {
                offer(&item.source, &load.name, &load.input_schema);
            }
        }
        Self {
            schemas,
            native: epoch.native_names().chain(modes.keys()).cloned().collect(),
            dispatch: verona_context::tool_search::installed(
                &epoch.base,
                BuiltinTool::CallTool.name(),
            ),
            preamble: Some(preamble),
            modes,
        }
    }

    /// Never infer a target by replacing punctuation on an incoming name.
    /// The same rule applies to native calls and fallback envelopes.
    pub(super) fn resolve_mode<'a>(&'a self, name: &'a str) -> Result<&'a str, Refusal> {
        if let Some(logical) = self.modes.get(name) {
            if self.schemas.contains_key(logical) {
                return Ok(logical);
            }
        } else if !self.native.contains(name) || !self.modes.values().any(|logical| logical == name)
        {
            return Ok(name);
        }
        Err(Refusal::other(
            "the mode was not advertised under that name",
        ))
    }

    /// A script uses logical names and its own stubs. Carry the same native
    /// evidence as its generating request, including unexposed names.
    /// Keep provider repair and fallback dispatch out of the stub path.
    pub(super) fn for_script(&self) -> Self {
        let schemas = self
            .native
            .iter()
            .filter_map(|name| {
                let schema = self.schemas.get(name)?;
                Some((name.clone(), Arc::clone(schema)))
            })
            .collect();
        Self {
            schemas,
            native: self.native.clone(),
            preamble: self.preamble,
            ..Self::default()
        }
    }

    /// The input schema presented for `name`, if any.
    pub(super) fn get(&self, name: &str) -> Option<&Value> {
        self.schemas.get(name).map(AsRef::as_ref)
    }

    fn is_native(&self, agent: &AgentLoop, name: &str) -> bool {
        self.native.contains(name)
            || agent.setup.preamble.native_projection(name).is_some()
            || agent
                .setup
                .tools
                .get(name)
                .is_some_and(|tool| tool.native_mode().is_some())
    }

    fn native_envelope(&self, agent: &AgentLoop, envelope: &Value) -> bool {
        envelope
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| self.is_native(agent, name))
    }

    fn is_current(&self, agent: &AgentLoop) -> bool {
        agent.session.epoch().map(|epoch| epoch.preamble_ref) == self.preamble
            // If encoding fails there is no proof of identity. Refuse.
            && agent.setup.preamble.object_ref().is_ok_and(|id| Some(id) == self.preamble)
    }

    fn check_native(
        &self,
        agent: &AgentLoop,
        call: &ToolCallBlock,
        current: &mut Option<bool>,
    ) -> Result<NativeSchema, Refusal> {
        let stale = || Refusal::other("the native input is unavailable for this request");
        let name = call.name.as_str();
        let epoch = &agent.setup.preamble;
        let offered = epoch.native_projection(name).ok_or_else(stale)?;
        // Require exactly the frozen preamble and an active tool in the
        // generating request. Even a change hidden by projection matters.
        if !self.native.contains(name)
            || self.get(name) != Some(&offered.schema)
            || !*current.get_or_insert_with(|| self.is_current(agent))
        {
            return Err(stale());
        }
        let live = agent.setup.tools.get(name).ok_or_else(stale)?;
        let schema = epoch
            .native_contract(
                name,
                &live.definition().input_schema,
                live.native_mode(),
                &agent.argument_schemas,
            )
            .map_err(|error| Refusal::Other(error.to_string()))?;
        schema
            .validate(&call.arguments)
            .map_err(|error| Refusal::Other(error.to_string()))?;
        Ok(schema)
    }
}

/// One repair as an authorization records it: where and what kind. The
/// received and repaired values are left out because they can hold anything
/// the model sent.
#[derive(Debug, Clone, Serialize)]
pub(super) struct RecordedRepair {
    /// `call_tool` for a repair to a `call_tool` call's own arguments, the
    /// envelope that names a deferred tool and holds its arguments (#912).
    /// `pointer` then points into the envelope. Absent for a repair to the
    /// named tool's arguments.
    #[serde(skip_serializing_if = "Option::is_none")]
    envelope: Option<&'static str>,
    pointer: String,
    kind: RepairKind,
}

/// What checking one call's arguments changed, or why it could not check
/// them. A call that passed as sent has none.
#[derive(Debug, Clone, Default)]
pub(super) struct ArgumentCheck {
    /// An invalid native proposal must not reach a before-tool handler.
    block_hooks: bool,
    /// Each repair kept, the envelope's before the target's.
    repairs: Vec<RecordedRepair>,
    /// What the model reads about the repairs.
    note: Option<String>,
    /// Why the call runs unchecked: a presented schema did not compile.
    skipped: Option<String>,
}

impl ArgumentCheck {
    pub(super) fn repairs(&self) -> &[RecordedRepair] {
        &self.repairs
    }

    pub(super) fn skipped(&self) -> Option<&str> {
        self.skipped.as_deref()
    }

    pub(super) fn note(&self) -> Option<&str> {
        self.note.as_deref()
    }

    /// Adds the repairs `checked` kept, made to the arguments of `envelope`
    /// or, without one, to the call's own.
    fn repaired(&mut self, checked: &Checked, envelope: Option<&'static str>) {
        self.repairs
            .extend(checked.repairs.iter().map(|repair| RecordedRepair {
                envelope,
                pointer: repair.pointer.clone(),
                kind: repair.kind,
            }));
        if let Some(note) = checked.note() {
            match &mut self.note {
                Some(notes) => {
                    notes.push('\n');
                    notes.push_str(&note);
                }
                None => self.note = Some(note),
            }
        }
    }

    fn skip(&mut self, reason: String) {
        self.skipped.get_or_insert(reason);
    }
}

/// The result of checking one set of arguments against a presented schema.
enum Verdict {
    /// The arguments pass, after `repaired` replaces them if it is given.
    Passed {
        schema: Arc<CompiledSchema>,
        repaired: Option<Checked>,
    },
    /// The schema did not compile, for this reason.
    Skipped(String),
    /// The arguments fail, even after repair.
    Failed(ArgumentErrors),
}

#[derive(Debug)]
enum Passed {
    Legacy(Arc<CompiledSchema>),
    Native(NativeSchema),
}

impl Passed {
    fn failure(&self, value: &Value) -> Option<String> {
        match self {
            Self::Legacy(schema) => schema.validate(value).err().map(|e| e.to_string()),
            Self::Native(schema) => schema.validate(value).err().map(|e| e.to_string()),
        }
    }
}

/// The checks made on one response's calls, by call index.
#[derive(Debug, Default)]
pub(super) struct Checks {
    /// Repairs and skipped checks, for the authorization records.
    pub(super) recorded: BTreeMap<usize, ArgumentCheck>,
    /// The compiled schema of each call that passed.
    passed: BTreeMap<usize, Passed>,
}

impl Checks {
    /// A host-side transformation after the hooks must preserve the same
    /// strict contract as a hook edit.
    pub(super) fn native_input(&self, index: usize) -> Option<&NativeSchema> {
        match self.passed.get(&index) {
            Some(Passed::Native(schema)) => Some(schema),
            Some(Passed::Legacy(_)) | None => None,
        }
    }

    pub(super) fn allows_hooks(&self, index: usize) -> bool {
        !self
            .recorded
            .get(&index)
            .is_some_and(|check| check.block_hooks)
    }

    /// Refuses each call whose arguments a hook rewrote into a shape its
    /// schema rejects. A hook's arguments are not repaired.
    pub(super) fn recheck(
        &self,
        calls: &[ToolCallBlock],
        edited: &BTreeMap<usize, HandlerName>,
        refusals: &mut BTreeMap<usize, Refusal>,
    ) {
        for (&index, hook) in edited {
            if let Some(schema) = self.passed.get(&index)
                && let Some(errors) = schema.failure(&calls[index].arguments)
            {
                refusals.entry(index).or_insert_with(|| {
                    Refusal::Other(format!("Hook {hook} changed the tool arguments. {errors}"))
                });
            }
        }
    }
}

impl AgentLoop {
    /// Validates a `call_tool` call's own arguments against the schema
    /// `presented` for `call_tool`, repairing legacy calls where that makes them
    /// pass, before the dispatch reads its target (#912). Repaired arguments
    /// replace the call's own and are recorded in `envelopes`. Arguments that
    /// still fail are refused.
    pub(super) fn check_envelope(
        &self,
        presented: &Presented,
        dispatch: bool,
        index: usize,
        calls: &mut Cow<'_, [ToolCallBlock]>,
        envelopes: &mut BTreeMap<usize, ArgumentCheck>,
    ) -> Result<(), Refusal> {
        let name = BuiltinTool::CallTool.name();
        let refused = |envelopes: &mut BTreeMap<usize, ArgumentCheck>| {
            envelopes.entry(index).or_default().block_hooks = true;
            Refusal::other("a native dispatch needs an exact name and arguments object")
        };
        let envelope = &calls[index].arguments;
        if let Some(text) = envelope.as_str()
            // Recognize a native target even when the rest of its quoted
            // envelope is invalid. A parse failure leaves no target and the
            // ordinary envelope validator below reports the malformed call.
            && serde_json::from_str::<Value>(text.trim())
                .is_ok_and(|value| presented.native_envelope(self, &value))
        {
            return Err(refused(envelopes));
        }
        if presented.native_envelope(self, envelope) {
            // Do not echo invalid arguments via a legacy validation error.
            let checked = dispatch
                && envelope
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|target| {
                        presented.resolve_mode(target).is_ok_and(|logical| {
                            self.setup.preamble.deferred_tools().get(logical).is_some()
                        })
                    })
                && presented.get(name).is_some_and(|schema| {
                    self.argument_schemas
                        .get_or_compile(schema)
                        .is_ok_and(|schema| schema.validate(envelope).is_ok())
                });
            return if checked {
                Ok(())
            } else {
                Err(refused(envelopes))
            };
        }
        if !dispatch {
            return Ok(());
        }
        let Some(schema) = presented.get(name) else {
            return Ok(());
        };
        match self.verdict(schema, &calls[index].arguments) {
            Verdict::Passed { repaired, .. } => {
                if let Some(checked) = repaired {
                    // Future repair rules must also leave native targets alone.
                    if presented.native_envelope(self, &checked.arguments) {
                        return Err(refused(envelopes));
                    }
                    envelopes
                        .entry(index)
                        .or_default()
                        .repaired(&checked, Some(name));
                    calls.to_mut()[index].arguments = checked.arguments;
                }
                Ok(())
            }
            Verdict::Skipped(reason) => {
                envelopes.entry(index).or_default().skip(reason);
                Ok(())
            }
            Verdict::Failed(errors) => Err(Refusal::Other(errors.to_string())),
        }
    }

    /// Validates the arguments of each call not already refused against the
    /// schema `presented` for its tool, repairing them where that makes them
    /// pass. Repaired arguments replace the call's own, as a hook's do. The
    /// checks start from what checking the `call_tool` envelopes recorded.
    pub(super) fn check_arguments(
        &self,
        presented: &Presented,
        calls: &mut Cow<'_, [ToolCallBlock]>,
        envelopes: BTreeMap<usize, ArgumentCheck>,
        refusals: &mut BTreeMap<usize, Refusal>,
    ) -> Checks {
        let mut checks = Checks {
            recorded: envelopes,
            ..Checks::default()
        };
        // Hash a potentially large preamble at most once per response.
        let mut current = None;
        for index in 0..calls.len() {
            let call = &calls[index];
            if presented.is_native(self, call.name.as_str()) {
                if let std::collections::btree_map::Entry::Vacant(entry) = refusals.entry(index) {
                    match presented.check_native(self, call, &mut current) {
                        Ok(schema) => {
                            checks.passed.insert(index, Passed::Native(schema));
                            continue;
                        }
                        Err(reason) => {
                            entry.insert(reason);
                        }
                    }
                }
                checks.recorded.entry(index).or_default().block_hooks = true;
                continue;
            }
            // Scope tools check their own arguments, before a person is asked
            // (`refuse_unasked`) and when they propose a change.
            // A name with no presented function is refused or run by the
            // provider elsewhere.
            if refusals.contains_key(&index)
                || scope_tools::command(&self.setup, call.name.as_str()).is_some()
            {
                continue;
            }
            let Some(schema) = presented.get(call.name.as_str()) else {
                continue;
            };
            match self.verdict(schema, &call.arguments) {
                Verdict::Passed { schema, repaired } => {
                    if let Some(checked) = repaired {
                        checks
                            .recorded
                            .entry(index)
                            .or_default()
                            .repaired(&checked, None);
                        calls.to_mut()[index].arguments = checked.arguments;
                    }
                    checks.passed.insert(index, Passed::Legacy(schema));
                }
                // An MCP server can send a schema that does not compile. Its
                // calls run unchecked, as they did before validation.
                Verdict::Skipped(reason) => {
                    checks.recorded.entry(index).or_default().skip(reason);
                }
                Verdict::Failed(errors) => {
                    refusals.insert(index, Refusal::Other(errors.to_string()));
                }
            }
        }
        checks
    }

    /// Checks `arguments` against `schema` with repair, compiling the schema
    /// once per agent loop.
    fn verdict(&self, schema: &Value, arguments: &Value) -> Verdict {
        let schema = match self.argument_schemas.get_or_compile(schema) {
            Ok(schema) => schema,
            Err(error) => return Verdict::Skipped(error.to_string()),
        };
        match schema.validate_or_repair(arguments.clone()) {
            Ok(checked) => Verdict::Passed {
                schema,
                repaired: checked.was_repaired().then_some(checked),
            },
            Err(errors) => Verdict::Failed(errors),
        }
    }
}
