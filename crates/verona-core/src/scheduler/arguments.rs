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

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Serialize;
use verona_provider::request::{CanonicalRequest, ToolSpec};
use verona_tools::validate::{CompiledSchema, RepairKind};

use super::{AgentLoop, ToolCallBlock, Value};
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
}

/// One repair as an authorization records it: where and what kind. The
/// received and repaired values are left out because they can hold anything
/// the model sent.
#[derive(Debug, Clone, Serialize)]
pub(super) struct RecordedRepair {
    pointer: String,
    kind: RepairKind,
}

/// What checking one call's arguments changed, or why it could not check
/// them. A call that passed as sent has none.
#[derive(Debug, Clone)]
pub(super) enum ArgumentCheck {
    /// The arguments passed after these repairs. `note` tells the model what
    /// changed.
    Repaired {
        repairs: Vec<RecordedRepair>,
        note: String,
    },
    /// The presented schema did not compile, for this reason, so the call
    /// runs unchecked.
    Skipped(String),
}

impl ArgumentCheck {
    pub(super) fn repairs(&self) -> &[RecordedRepair] {
        match self {
            Self::Repaired { repairs, .. } => repairs,
            Self::Skipped(_) => &[],
        }
    }

    pub(super) fn skipped(&self) -> Option<&str> {
        match self {
            Self::Skipped(reason) => Some(reason),
            Self::Repaired { .. } => None,
        }
    }

    pub(super) fn note(&self) -> Option<&str> {
        match self {
            Self::Repaired { note, .. } => Some(note),
            Self::Skipped(_) => None,
        }
    }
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
        edited: &BTreeMap<usize, String>,
        refusals: &mut BTreeMap<usize, String>,
    ) {
        for (&index, hook) in edited {
            if let Some(schema) = self.passed.get(&index)
                && let Err(errors) = schema.validate(&calls[index].arguments)
            {
                refusals
                    .entry(index)
                    .or_insert_with(|| format!("Hook {hook} changed the tool arguments. {errors}"));
            }
        }
    }
}

impl AgentLoop {
    /// Validates the arguments of each call not already refused against the
    /// schema `presented` for its tool, repairing them where that makes them
    /// pass. Repaired arguments replace the call's own, as a hook's do.
    pub(super) fn check_arguments(
        &self,
        presented: &Presented,
        calls: &mut Cow<'_, [ToolCallBlock]>,
        refusals: &mut BTreeMap<usize, String>,
    ) -> Checks {
        let mut checks = Checks::default();
        for index in 0..calls.len() {
            let call = &calls[index];
            // Scope tools check their own arguments when they propose a
            // change. A name with no presented function is refused or run
            // by the provider elsewhere.
            if refusals.contains_key(&index)
                || scope_tools::command(&self.setup, &call.name).is_some()
            {
                continue;
            }
            let Some(schema) = presented.0.get(&call.name) else {
                continue;
            };
            // An MCP server can send a schema that does not compile. Its
            // calls run unchecked, as they did before validation.
            let schema = match self.argument_schemas.get_or_compile(schema) {
                Ok(schema) => schema,
                Err(error) => {
                    checks
                        .recorded
                        .insert(index, ArgumentCheck::Skipped(error.to_string()));
                    continue;
                }
            };
            match schema.validate_or_repair(call.arguments.clone()) {
                Ok(checked) => {
                    if let Some(note) = checked.note() {
                        let repairs = checked
                            .repairs
                            .iter()
                            .map(|repair| RecordedRepair {
                                pointer: repair.pointer.clone(),
                                kind: repair.kind,
                            })
                            .collect();
                        calls.to_mut()[index].arguments = checked.arguments;
                        checks
                            .recorded
                            .insert(index, ArgumentCheck::Repaired { repairs, note });
                    }
                    checks.passed.insert(index, schema);
                }
                Err(errors) => {
                    refusals.insert(index, errors.to_string());
                }
            }
        }
        checks
    }
}
