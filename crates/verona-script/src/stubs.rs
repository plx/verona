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

use std::{collections::BTreeMap, fmt, str::FromStr};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use verona_tools::{
    registry::{ToolOrigin, ToolRegistry},
    schema::SchemaError,
    validate::CompiledSchema,
};
use verona_types::{Blake3Digest, ParseDigestError, ToolName};

use crate::RuntimeError;

/// Ask for one level of the tool tree. Reuse an origin returned by
/// [`Query::Origins`] verbatim when asking for its names or a leaf.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Query {
    /// List only the nonempty groups.
    Origins,
    /// List local names in a single group.
    Names {
        /// Selected group from the root listing.
        origin: ToolOrigin,
    },
    /// Inspect one declaration and its untrusted documentation.
    Tool {
        /// Selected group from the root listing.
        origin: ToolOrigin,
        /// Local name from the group listing.
        name: String,
    },
}

/// A single browsable leaf in a [`ToolStubs`] tree.
#[derive(Debug)]
pub struct Stub {
    tool: ToolName,
    function: String,
    declaration: String,
    description: String,
    schema: CompiledSchema,
}

impl Stub {
    /// The original qualified name used for host validation and dispatch.
    #[must_use]
    pub const fn tool(&self) -> &ToolName {
        &self.tool
    }

    /// The collision-free identifier to call from Python.
    #[must_use]
    pub fn function(&self) -> &str {
        &self.function
    }

    /// The type declarations and async function signature for this tool.
    #[must_use]
    pub fn declaration(&self) -> &str {
        &self.declaration
    }

    /// Original tool documentation. Treat remote descriptions as untrusted.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }
}

/// Browsable registry snapshot for typed scripts. No tool handles are retained.
#[derive(Debug)]
pub struct ToolStubs {
    // Origin -> local name -> Python function. Registry names are already
    // unique. Using the actual origin avoids parsing ambiguous separators.
    tree: BTreeMap<ToolOrigin, BTreeMap<String, String>>,
    functions: BTreeMap<String, Stub>,
    // Bind a suspended typed script to the same host tool definitions.
    // The declarations alone omit constraints such as minLength.
    binding: StubFingerprint,
}

/// BLAKE3 of consecutive compact JSON tuples in registry order. Each tuple
/// contains the origin, local name, complete definition and generated
/// declaration of one selected tool. Epoch sources use bare lowercase hex.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StubFingerprint(Blake3Digest);

impl StubFingerprint {
    /// The digest whose bytes bind a suspended runtime to its tool selection.
    #[must_use]
    pub const fn as_digest(&self) -> &Blake3Digest {
        &self.0
    }
}

impl fmt::Display for StubFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for StubFingerprint {
    type Err = ParseDigestError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Blake3Digest::from_hex(text).map(Self)
    }
}

/// An input or output schema could not be prepared for a typed script.
#[derive(Debug, thiserror::Error)]
#[error("cannot describe {tool}")]
pub struct StubError {
    /// Qualified tool whose definition could not be prepared.
    pub tool: ToolName,
    /// The underlying validation or local reference error.
    #[source]
    pub source: SchemaError,
}

impl ToolStubs {
    /// Snapshot the default definitions of the host-selected tools.
    /// A native mode needs its own result handling. Leave it out of both
    /// the Python declarations and the fingerprint. The host decides access.
    ///
    /// # Errors
    /// Returns the offending tool name and schema error for malformed
    /// definitions or references that cannot be resolved locally.
    pub fn from_registry(registry: &ToolRegistry) -> Result<Self, StubError> {
        let mut tree = BTreeMap::<_, BTreeMap<_, _>>::new();
        let mut functions = BTreeMap::new();
        let mut binding = blake3::Hasher::new();
        for registered in registry.iter_without_modes() {
            let definition = registered.definition();
            let function = identifier(&definition.name);
            let error = |source| StubError {
                tool: definition.name.clone(),
                source,
            };
            let schema = CompiledSchema::compile(&definition.input_schema).map_err(error)?;
            if let Some(output) = &definition.output_schema {
                CompiledSchema::compile(output).map_err(error)?;
            }
            let declaration = render::declaration(&function, definition).map_err(error)?;
            serde_json::to_writer(
                &mut binding,
                &(
                    registered.origin(),
                    registered.local_name(),
                    registered.legacy_definition().as_ref(),
                    &declaration,
                ),
            )
            .map_err(|e| error(SchemaError::Invalid(e.to_string())))?;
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
        Ok(Self {
            tree,
            functions,
            binding: StubFingerprint(binding.finalize().into()),
        })
    }

    /// Content identity of this registry selection, including original
    /// schemas and generated declarations. Hosts can freeze it in the
    /// epoch to detect drift when reopening an existing session.
    #[must_use]
    pub const fn fingerprint(&self) -> StubFingerprint {
        self.binding
    }

    /// Return one JSON page for a model, or `None` for an unknown path.
    /// A listing omits descriptions, signatures and schemas. The selected
    /// leaf contains its declaration and separate untrusted description.
    #[must_use]
    pub fn browse(&self, query: &Query) -> Option<Value> {
        Some(match query {
            Query::Origins => json!({"origins":self.origins().collect::<Vec<_>>()}),
            Query::Names { origin } => {
                let group = self.tree.get(origin)?;
                json!({"names":group.keys().collect::<Vec<_>>()})
            }
            Query::Tool { origin, name } => {
                let stub = self.get(origin, name)?;
                json!({
                    "tool":stub.tool,
                    "function":stub.function,
                    "declaration":stub.declaration,
                    "description":stub.description,
                })
            }
        })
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
        // The worker targets Python 3.14. Its typing_extensions stubs
        // include the PEP 728 backport used for open dictionaries.
        let mut source = String::from(
            "from typing import Any, Literal, Never, NotRequired\nfrom typing_extensions import TypedDict\n",
        );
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
    pub fn checked_name(
        &self,
        function: &str,
        arguments: &Value,
    ) -> Result<&ToolName, RuntimeError> {
        let stub = self
            .functions
            .get(function)
            .ok_or_else(|| RuntimeError::Script(format!("unknown tool function {function}")))?;
        stub.schema
            .validate(arguments)
            .map_err(|error| RuntimeError::Script(format!("{function}: {error}")))?;
        Ok(&stub.tool)
    }

    /// Verify the final, qualified host request after any argument rewrites.
    ///
    /// # Errors
    /// Rejects names outside this selection and invalid arguments.
    pub fn check_call(&self, name: &ToolName, arguments: &Value) -> Result<(), RuntimeError> {
        self.checked_name(&identifier(name), arguments).map(|_| ())
    }
}

/// Encode a qualified tool name as a Python function identifier.
/// Keep ordinary names legible. This escape doubles each underscore before
/// encoding hyphens, independently of the namespace separator.
fn identifier(name: &ToolName) -> String {
    let name = name.as_str();
    if name.contains('-') {
        format!("toolx_{}", name.replace('_', "__").replace('-', "_d"))
    } else {
        format!("tool_{name}")
    }
}
