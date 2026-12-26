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

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Serialize;
use verona_hooks::HandlerName;
use verona_provider::request::{CanonicalRequest, ToolSpec};
use verona_tools::validate::{ArgumentErrors, Checked, CompiledSchema, RepairKind};
use verona_types::BuiltinTool;

use super::{AgentLoop, Refusal, ToolCallBlock, Value};
use crate::scope_tools;

/// The input schemas one provider request presented, by tool name.
///
/// These are the function definitions in the request's preamble, with any
/// model-specific variant already applied, and the definitions loaded by a
/// tool search earlier on the path. A provider's native tool has no schema
/// here, so it is not checked locally.
#[derive(Debug, Default)]
pub(super) struct Presented(BTreeMap<String, Value>);

impl Presented {
    pub(super) fn of(request: &CanonicalRequest) -> Self {
        let mut schemas = BTreeMap::new();
        for tool in &request.preamble.tools {
            if let ToolSpec::Function {
                name, input_schema, ..
            } = &tool.spec
            {
                schemas.insert(name.clone(), input_schema.clone());
            }
        }
        for load in request
            .items
            .iter()
            .filter_map(|item| item.tool_load.as_ref())
        {
            schemas.insert(load.name.clone(), load.input_schema.clone());
        }
        Self(schemas)
    }

    /// The input schema presented for `name`, if any.
    pub(super) fn get(&self, name: &str) -> Option<&Value> {
        self.0.get(name)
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

/// The checks made on one response's calls, by call index.
#[derive(Debug, Default)]
pub(super) struct Checks {
    /// Repairs and skipped checks, for the authorization records.
    pub(super) recorded: BTreeMap<usize, ArgumentCheck>,
    /// The compiled schema of each call that passed.
    passed: BTreeMap<usize, Arc<CompiledSchema>>,
}

impl Checks {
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
                && let Err(errors) = schema.validate(&calls[index].arguments)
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
    /// `presented` for `call_tool`, repairing them where that makes them
    /// pass, before the dispatch reads its target (#912). Repaired arguments
    /// replace the call's own and are recorded in `envelopes`. Arguments that
    /// still fail are refused.
    pub(super) fn check_envelope(
        &self,
        presented: &Presented,
        index: usize,
        calls: &mut Cow<'_, [ToolCallBlock]>,
        envelopes: &mut BTreeMap<usize, ArgumentCheck>,
    ) -> Result<(), Refusal> {
        let name = BuiltinTool::CallTool.name();
        let Some(schema) = presented.get(name) else {
            return Ok(());
        };
        match self.verdict(schema, &calls[index].arguments) {
            Verdict::Passed { repaired, .. } => {
                if let Some(checked) = repaired {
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
        for index in 0..calls.len() {
            let call = &calls[index];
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
                    checks.passed.insert(index, schema);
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
