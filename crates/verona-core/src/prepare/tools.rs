//! Bind the static modes of one captured tool to the registry (#1588).

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Map, Value};
use verona_config::packages::{PackageError, PackageFile, decode_manifest};
use verona_config::resources::{BindingError, ResourceAlias};
use verona_prompt::template::{RenderProfile, TemplateDigest};
use verona_tools::registry::{RegistryError, ToolOrigin, ToolRegistry};
use verona_tools::tool::{FamilyDefault, ModeDeclaration, NativeTool, ToolFamily, ViewBinding};
use verona_tools::validate::{NativeSchema, SchemaBoundary, SchemaCache};
use verona_types::ToolName;
use verona_types::resource::{
    ManualSelection, ResourceKind, ResourceLabel, ResourceName, ResourceRef,
};

use super::packages::{DependencyError, FreezeError, FrozenPackages, PackageImplementation};
use super::render::CheckedTemplate;
use super::schemas::{SchemaBindingError, SchemaSource};
use crate::capabilities::ManualBindingError;

/// Host decisions for a single alias. A manifest cannot choose its own origin.
#[derive(Debug)]
pub struct ToolBinding<'a> {
    /// Scoped entry in the typed tool alias table.
    pub alias: ResourceName,
    /// Source qualification and trust decided by the host.
    pub origin: ToolOrigin,
    /// Preserve an existing compatible default only when explicitly requested.
    pub default: FamilyDefault,
    /// Views checked against the same capture before registration.
    pub views: &'a BTreeMap<ResourceLabel, CheckedTemplate>,
}

/// No callable is published if any part of its family failed.
#[derive(Debug, thiserror::Error)]
pub enum ToolBindingError {
    /// No tool binding in this scope.
    #[error(transparent)]
    Binding(#[from] BindingError),
    /// A declaration could not be decoded.
    #[error(transparent)]
    Package(#[from] PackageError),
    /// The host has no unambiguous implementation under this origin.
    #[error("the native tool has no matching implementation")]
    Implementation,
    /// The captured inventory could not be identified.
    #[error(transparent)]
    Capture(#[from] FreezeError),
    /// A schema could not be checked.
    #[error(transparent)]
    Schema(#[from] SchemaBindingError),
    /// A manual or view is outside this declaration's dependencies.
    #[error(transparent)]
    Dependency(#[from] DependencyError),
    /// Static reference material was absent or invalid.
    #[error(transparent)]
    Manual(#[from] ManualBindingError),
    /// The requested view is absent or belongs to a different capture.
    #[error("the selected view is unavailable for this tool revision")]
    View,
    /// The signature or its spelling conflicts with the registry.
    #[error(transparent)]
    Registry(#[from] RegistryError),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    name: ResourceName,
    description: String,
    manual: Option<ResourceRef>,
    input_schemas: BTreeMap<ResourceName, Schema>,
    output_schemas: BTreeMap<ResourceName, Schema>,
    modes: BTreeMap<ResourceName, Mode>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Schema {
    Reference(ResourceRef),
    File(PackageFile),
    Inline(Map<String, Value>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mode {
    description: Option<String>,
    input: ResourceName,
    output: ResourceName,
    manual: Option<ResourceRef>,
    view: Option<ResourceRef>,
    #[serde(default)]
    exposure: Exposure,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Exposure {
    #[default]
    Inline,
    Deferred,
}

impl FrozenPackages {
    /// Install the complete family of a frozen tool. Resolve every schema,
    /// including those only used by deferred modes. Discovery and registration
    /// run no code from the declaration and open no live files.
    ///
    /// # Errors
    ///
    /// Refuses missing or ambiguous selections, invalid references and any
    /// duplicate callable. On error, the registry remains unchanged.
    pub fn register_tool(
        &self,
        cache: &SchemaCache,
        registry: &mut ToolRegistry,
        binding: ToolBinding<'_>,
        implementation: Arc<dyn NativeTool>,
    ) -> Result<Vec<ToolName>, ToolBindingError> {
        let alias = ResourceAlias {
            kind: ResourceKind::Tool,
            name: binding.alias,
        };
        let prepared = self.prepared();
        let label = prepared.bindings().lookup(&alias)?;
        let source = prepared
            .inventory()
            .source(label)
            .ok_or(PackageError::Missing)?;
        let tool: Declaration = decode_manifest(source)?;
        let revision = self
            .revision(&label.package)
            .ok_or(ToolBindingError::Implementation)?;
        let launch = self
            .implementation(label)
            .ok_or(ToolBindingError::Implementation)?;
        match (&binding.origin, launch) {
            (ToolOrigin::Builtin, PackageImplementation::Builtin { .. })
                if label.package.root.is_builtin() && alias.name == tool.name => {}
            (ToolOrigin::Extension { .. }, _) => {}
            _ => return Err(ToolBindingError::Implementation),
        }
        let input_schemas =
            self.schemas(cache, label, SchemaBoundary::Arguments, tool.input_schemas)?;
        let output_schemas =
            self.schemas(cache, label, SchemaBoundary::Success, tool.output_schemas)?;
        let manual = |reference: ResourceRef| -> Result<ManualSelection, ToolBindingError> {
            let target = reference
                .expand(Some(&label.package))
                .map_err(BindingError::from)?;
            self.manual_dependency(label, &target)?;
            Ok(ManualSelection {
                label: target,
                section: None,
            })
        };
        let default_manual = tool.manual.map(manual).transpose()?;
        let mut modes = Vec::with_capacity(tool.modes.len());
        for (name, mode) in tool.modes {
            let view = mode
                .view
                .map(|reference| self.tool_view(label, reference, binding.views))
                .transpose()?;
            modes.push(ModeDeclaration {
                name,
                description: mode.description.unwrap_or_else(|| tool.description.clone()),
                input: mode.input,
                output: mode.output,
                manual: mode
                    .manual
                    .map(manual)
                    .transpose()?
                    .or_else(|| default_manual.clone()),
                view,
                deferred: matches!(mode.exposure, Exposure::Deferred),
            });
        }
        let family = ToolFamily {
            package_index_ref: self.index_ref()?,
            label: label.clone(),
            revision,
            alias: alias.name,
            input_schemas,
            output_schemas,
            modes,
        };
        Ok(registry.register_family(binding.origin, family, binding.default, implementation)?)
    }

    fn schemas(
        &self,
        cache: &SchemaCache,
        owner: &ResourceLabel,
        boundary: SchemaBoundary,
        declarations: BTreeMap<ResourceName, Schema>,
    ) -> Result<BTreeMap<ResourceName, NativeSchema>, SchemaBindingError> {
        let mut bound = BTreeMap::new();
        for (name, schema) in declarations {
            let inline;
            let source = match schema {
                Schema::Reference(reference) => SchemaSource::Reference(reference),
                Schema::File(ref file) => SchemaSource::File(file),
                Schema::Inline(document) => {
                    inline = Value::Object(document).to_string();
                    SchemaSource::Inline(inline.as_bytes())
                }
            };
            let contract =
                self.prepared()
                    .bind_schema(cache, owner, boundary, source, |package| {
                        self.revision(package)
                    })?;
            bound.insert(name, contract);
        }
        Ok(bound)
    }

    fn tool_view(
        &self,
        owner: &ResourceLabel,
        reference: ResourceRef,
        views: &BTreeMap<ResourceLabel, CheckedTemplate>,
    ) -> Result<ViewBinding, ToolBindingError> {
        let label = self
            .prepared()
            .resolve_dependency(owner, reference, ResourceKind::View)?;
        let checked = views.get(&label).ok_or(ToolBindingError::View)?;
        let template = checked.template();
        let source = self
            .prepared()
            .inventory()
            .source(&label)
            .ok_or(PackageError::Missing)?;
        // A malformed template source can contain private package text.
        let Ok(text) = std::str::from_utf8(source) else {
            return Err(ToolBindingError::View);
        };
        if template.profile() != RenderProfile::View
            || template.label() != &label
            || Some(template.revision()) != self.revision(&label.package)
            || template.template_ref().digest != TemplateDigest::of(text)
        {
            return Err(ToolBindingError::View);
        }
        Ok(ViewBinding {
            label,
            revision: checked.revision(),
            input: checked.input().clone(),
        })
    }
}

#[cfg(test)]
pub(crate) mod tests;
