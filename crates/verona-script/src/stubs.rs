//! Typed Python functions for an immutable selection of registered tools (#211).
//!
//! Browse [`ToolStubs::origins`], then [`ToolStubs::names`] within one
//! origin, then [`ToolStubs::get`] for the selected declaration. The model
//! need not see every tool. The worker gets the full type environment.
//! A tool's description stays separate from Python syntax and remains
//! untrusted data. No implementation or permission travels with a stub.

mod render;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use serde_json::Value;
use verona_tools::{
    registry::{ToolOrigin, ToolRegistry},
    schema::SchemaError,
    validate::CompiledSchema,
};

use crate::RuntimeError;

/// A single browsable leaf in a [`ToolStubs`] tree.
#[derive(Debug)]
pub struct Stub {
    /// The original qualified name used for host validation and dispatch.
    pub tool: String,
    /// The collision-free identifier to call from Python.
    pub function: String,
    /// The type declarations and async function signature for this tool.
    pub declaration: String,
    /// Original tool documentation. Treat remote descriptions as untrusted.
    pub description: String,
    schema: CompiledSchema,
}

/// Browsable registry snapshot for typed scripts. No tool handles are retained.
#[derive(Debug)]
pub struct ToolStubs {
    // Origin -> local name -> Python function. Registry names are already
    // unique. Using the actual origin avoids parsing ambiguous separators.
    tree: BTreeMap<ToolOrigin, BTreeMap<String, String>>,
    functions: BTreeMap<String, Stub>,
}

/// An input or output schema could not be prepared for a typed script.
#[derive(Debug, thiserror::Error)]
#[error("cannot describe {tool}: {source}")]
pub struct StubError {
    /// Qualified tool whose definition could not be prepared.
    pub tool: String,
    /// The underlying validation or local reference error.
    #[source]
    pub source: SchemaError,
}

impl ToolStubs {
    /// Snapshot the default definitions of the host-selected tools.
    /// Families and access decisions are the host's responsibility.
    ///
    /// # Errors
    /// Returns the offending tool name and schema error for malformed
    /// definitions or references that cannot be resolved locally.
    pub fn from_registry(registry: &ToolRegistry) -> Result<Self, StubError> {
        let mut tree = BTreeMap::<_, BTreeMap<_, _>>::new();
        let mut functions = BTreeMap::new();
        for registered in registry.iter() {
            let definition = registered.definition();
            let function = identifier(&definition.name);
            let error = |source| StubError {
                tool: definition.name.clone(),
                source,
            };
            let schema = CompiledSchema::compile(&definition.input_schema).map_err(error)?;
            let declaration = render::declaration(&function, definition).map_err(error)?;
            tree.entry(registered.origin().clone())
                .or_default()
                .insert(registered.local_name().to_owned(), function.clone());
            functions.insert(
                function.clone(),
                Stub {
                    tool: definition.name.clone(),
                    function,
                    declaration,
                    description: definition.description.clone(),
                    schema,
                },
            );
        }
        Ok(Self { tree, functions })
    }

    /// List nonempty built-in, extension and MCP groups in registry order.
    pub fn origins(&self) -> impl Iterator<Item = &ToolOrigin> {
        self.tree.keys()
    }

    /// List just the local tool names in one origin, in lexical order.
    /// Unknown origins yield no entries.
    pub fn names(&self, origin: &ToolOrigin) -> impl Iterator<Item = &str> {
        self.tree
            .get(origin)
            .into_iter()
            .flat_map(|tools| tools.keys().map(String::as_str))
    }

    /// Read the declaration and description for one local tool.
    #[must_use]
    pub fn get(&self, origin: &ToolOrigin, local_name: &str) -> Option<&Stub> {
        let function = self.tree.get(origin)?.get(local_name)?;
        self.functions.get(function)
    }

    /// Python declarations for the checker. These are never executed.
    #[must_use]
    pub fn declarations(&self) -> String {
        let mut source =
            String::from("from typing import Any, Literal, Never, NotRequired, TypedDict\n");
        for stub in self.functions.values() {
            source.push_str(&stub.declaration);
        }
        source
    }

    /// Resolve a checked Python call back to its qualified tool name.
    /// Validate against the full original schema, including constraints
    /// the type checker cannot express. This does not authorize a call.
    ///
    /// # Errors
    /// Unknown functions and invalid arguments fail without repair.
    pub fn checked_name(&self, function: &str, arguments: &Value) -> Result<&str, RuntimeError> {
        let stub = self
            .functions
            .get(function)
            .ok_or_else(|| RuntimeError::Script(format!("unknown tool function {function}")))?;
        stub.schema
            .validate(arguments)
            .map_err(|error| RuntimeError::Script(format!("{function}: {error}")))?;
        Ok(&stub.tool)
    }
}

// The registry accepts ASCII letters, digits, underscores and hyphens.
// Keep ordinary names legible. A separate prefix and an unambiguous escape
// for each punctuation character distinguish e.g. read-file and read_file.
fn identifier(name: &str) -> String {
    if name.contains('-') {
        format!("toolx_{}", name.replace('_', "__").replace('-', "_d"))
    } else {
        format!("tool_{name}")
    }
}
