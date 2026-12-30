//! Static mode declarations and immutable call bindings (#1588).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_model::id::ObjectRef;
use verona_types::resource::{ManualSelection, ResourceLabel, ResourceName};
use verona_types::{Blake3Digest, BuiltinTool, ToolName};

use super::Tool;
use crate::context::ToolContext;
use crate::meta::ToolMeta;
use crate::registry::ToolOrigin;
use crate::result::{ToolError, ToolResult};
use crate::validate::{NativeSchema, SchemaBoundary};

const DEFAULT: &str = "default";

/// The tool and implementation a request selected, independent of alias,
/// provider spelling, input schema identity and model-specific variants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeIdentity {
    /// The canonical tool export.
    pub tool: ResourceLabel,
    /// The static name selected by the caller, including `default`.
    pub mode: ResourceName,
    /// The package revision covering the tool, implementation and dependencies.
    pub revision: Blake3Digest,
}

/// A checked renderer's identity and input, without any rendering code.
#[derive(Clone, Debug)]
pub struct ViewBinding {
    /// The selected view export.
    pub label: ResourceLabel,
    /// The immutable template and context contract.
    pub revision: Blake3Digest,
    /// The view's expected success schema.
    pub input: NativeSchema,
}

/// The two schema names, help and exposure for a single signature.
#[derive(Clone, Debug)]
pub struct ModeDeclaration {
    /// A short local name. The mode named `default` gets the bare spelling.
    pub name: ResourceName,
    /// Short instructions, falling back to the family's at manifest binding.
    pub description: String,
    /// Name in the family's argument schema map.
    pub input: ResourceName,
    /// Name in the family's success schema map.
    pub output: ResourceName,
    /// Optional static help, independent of call authorization.
    pub manual: Option<ManualSelection>,
    /// Optional presentation, checked against the selected result contract.
    pub view: Option<ViewBinding>,
    /// Whether the author requests loading only on demand.
    pub deferred: bool,
}

/// A static declaration. Registration checks the whole family before
/// publishing any callable. No model argument or mutable current mode exists.
#[derive(Clone, Debug)]
pub struct ToolFamily {
    /// The exact alias and implementation inventory for this declaration.
    pub package_index_ref: ObjectRef,
    /// Resolved tool export.
    pub label: ResourceLabel,
    /// The package and its dependencies, including the selected implementation.
    pub revision: Blake3Digest,
    /// The host's binding in the current scope.
    pub alias: ResourceName,
    /// Named argument contracts.
    pub input_schemas: BTreeMap<ResourceName, NativeSchema>,
    /// Named success contracts. Several modes may select the same one.
    pub output_schemas: BTreeMap<ResourceName, NativeSchema>,
    /// The full set of callable signatures.
    pub modes: Vec<ModeDeclaration>,
}

/// The installation policy for an existing built-in's default surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FamilyDefault {
    /// Install the default like every other native mode.
    Register,
    /// Keep the existing trusted built-in and its result path unchanged.
    /// The argument schema must match. Only the new named modes are native.
    KeepBuiltin,
}

/// A declaration cannot be published under the supplied host binding.
#[derive(Clone, Copy, Debug, thiserror::Error, PartialEq, Eq)]
pub enum FamilyError {
    /// A package cannot claim a built-in or MCP identity.
    #[error("incompatible native tool origin")]
    Origin,
    /// The bare name must have exactly the two default schemas.
    #[error("the default mode must select both default schemas")]
    Default,
    /// A named mode must have exactly one signature.
    #[error("duplicate native tool mode")]
    Duplicate,
    /// All schema pairs must be declared and bound in the right direction.
    #[error("unknown or incompatible native tool schema")]
    Schema,
    /// A renderer may consume exactly its bound result contract.
    #[error("the selected view has a different result contract")]
    View,
    /// Only a previously registered built-in with the same input can stay.
    #[error("the default mode does not match an existing built-in")]
    Existing,
}

/// A callable signature fixed at registration.
#[derive(Clone, Debug)]
pub struct NativeMode {
    package_index_ref: ObjectRef,
    identity: ModeIdentity,
    alias: ResourceName,
    qualified: ToolName,
    local: String,
    description: String,
    input: NativeSchema,
    success: NativeSchema,
    manual: Option<ManualSelection>,
    view: Option<ViewBinding>,
    deferred: bool,
}

impl NativeMode {
    /// The frozen alias and implementation inventory this mode belongs to.
    #[must_use]
    pub const fn package_index_ref(&self) -> ObjectRef {
        self.package_index_ref
    }
    /// The exact implementation and mode for this call.
    #[must_use]
    pub const fn identity(&self) -> &ModeIdentity {
        &self.identity
    }
    /// The canonical tool export.
    #[must_use]
    pub const fn label(&self) -> &ResourceLabel {
        &self.identity.tool
    }
    /// The tool package revision, including the implementation.
    #[must_use]
    pub const fn revision(&self) -> Blake3Digest {
        self.identity.revision
    }
    /// The scoped alias selected before mode lookup.
    #[must_use]
    pub const fn alias(&self) -> &ResourceName {
        &self.alias
    }
    /// The selected mode, including `default`.
    #[must_use]
    pub const fn mode(&self) -> &ResourceName {
        &self.identity.mode
    }
    /// Whether this mode is exposed on the bare tool name.
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.mode().as_str() == DEFAULT
    }
    /// The complete callable name in the registry.
    #[must_use]
    pub const fn qualified(&self) -> &ToolName {
        &self.qualified
    }
    /// The contract for the final arguments.
    #[must_use]
    pub const fn input(&self) -> &NativeSchema {
        &self.input
    }
    /// The contract for successful results.
    #[must_use]
    pub const fn success(&self) -> &NativeSchema {
        &self.success
    }
    /// The static reference manual when one was selected.
    #[must_use]
    pub const fn manual(&self) -> Option<&ManualSelection> {
        self.manual.as_ref()
    }
    /// The selected view when one was declared.
    #[must_use]
    pub fn view(&self) -> Option<&ResourceLabel> {
        self.view.as_ref().map(|view| &view.label)
    }
    /// The renderer revision checked during registration.
    #[must_use]
    pub fn view_revision(&self) -> Option<Blake3Digest> {
        self.view.as_ref().map(|view| view.revision)
    }
    /// Whether the declaration requests deferred exposure.
    #[must_use]
    pub const fn deferred(&self) -> bool {
        self.deferred
    }
}

impl ToolFamily {
    pub(crate) fn bind(self, origin: &ToolOrigin) -> Result<Vec<NativeMode>, FamilyError> {
        match origin {
            ToolOrigin::Builtin
                if self.label.package.root.is_builtin()
                    && BuiltinTool::from_name(self.alias.as_str()).is_some() => {}
            ToolOrigin::Extension { .. } => {}
            ToolOrigin::Builtin | ToolOrigin::Mcp { .. } => return Err(FamilyError::Origin),
        }
        if !self.input_schemas.contains_key(DEFAULT) || !self.output_schemas.contains_key(DEFAULT) {
            return Err(FamilyError::Default);
        }
        if self
            .input_schemas
            .values()
            .any(|schema| schema.boundary() != SchemaBoundary::Arguments)
            || self
                .output_schemas
                .values()
                .any(|schema| schema.boundary() != SchemaBoundary::Success)
        {
            return Err(FamilyError::Schema);
        }
        let mut names = BTreeSet::new();
        let mut bound = Vec::with_capacity(self.modes.len());
        for declaration in self.modes {
            if !names.insert(declaration.name.clone()) {
                return Err(FamilyError::Duplicate);
            }
            let local = if declaration.name.as_str() == DEFAULT {
                if declaration.input.as_str() != DEFAULT || declaration.output.as_str() != DEFAULT {
                    return Err(FamilyError::Default);
                }
                self.alias.to_string()
            } else {
                format!("{}.{}", self.alias, declaration.name)
            };
            let input = self
                .input_schemas
                .get(&declaration.input)
                .ok_or(FamilyError::Schema)?;
            let success = self
                .output_schemas
                .get(&declaration.output)
                .ok_or(FamilyError::Schema)?;
            if let Some(view) = &declaration.view
                && (view.input.boundary() != success.boundary()
                    || view.input.label() != success.label()
                    || view.input.revision() != success.revision()
                    || view.input.canonical() != success.canonical())
            {
                return Err(FamilyError::View);
            }
            bound.push(NativeMode {
                package_index_ref: self.package_index_ref,
                identity: ModeIdentity {
                    tool: self.label.clone(),
                    mode: declaration.name,
                    revision: self.revision,
                },
                alias: self.alias.clone(),
                qualified: origin.qualify(&local),
                local,
                description: declaration.description,
                input: input.clone(),
                success: success.clone(),
                manual: declaration.manual,
                view: declaration.view,
                deferred: declaration.deferred,
            });
        }
        if !names.contains(DEFAULT) {
            return Err(FamilyError::Default);
        }
        Ok(bound)
    }
}

/// A host-supplied implementation. Every call receives its own immutable
/// binding. An untrusted origin always gets conservative metadata.
#[async_trait]
pub trait NativeTool: Send + Sync {
    /// File policy and scheduling hints for a trusted built-in family.
    fn meta(&self) -> ToolMeta {
        ToolMeta::conservative()
    }
    /// Execute a single mode with its checked final arguments.
    ///
    /// # Errors
    ///
    /// Return a typed error if execution cannot complete.
    async fn call(
        &self,
        mode: &NativeMode,
        ctx: &ToolContext,
        args: Value,
    ) -> Result<ToolResult, ToolError>;
}

pub(crate) struct ModeTool {
    pub(crate) mode: Arc<NativeMode>,
    pub(crate) implementation: Arc<dyn NativeTool>,
    pub(crate) meta: ToolMeta,
    pub(crate) preserved: Option<Arc<dyn Tool>>,
}

#[async_trait]
impl Tool for ModeTool {
    fn name(&self) -> &str {
        &self.mode.local
    }
    fn description(&self) -> &str {
        &self.mode.description
    }
    fn input_schema(&self) -> Value {
        self.mode.input.canonical().clone()
    }
    fn output_schema(&self) -> Option<Value> {
        Some(self.mode.success.canonical().clone())
    }
    fn meta(&self) -> ToolMeta {
        self.meta
    }
    fn missing_path_text(&self, given: &str, displayed: &str) -> Option<String> {
        // The preserved implementation owns the words for a path below a
        // protected file. A mode must not reveal a difference by guessing.
        self.preserved.as_ref()?.missing_path_text(given, displayed)
    }
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        self.mode
            .input
            .validate(&args)
            .map_err(|error| ToolError::invalid_arguments(error.to_string()))?;
        self.implementation.call(&self.mode, ctx, args).await
    }
}
