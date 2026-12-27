//! Freeze a native tool argument contract with its provider projection (#1582).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_provider::request::ToolSpec;
use verona_tools::schema::{FilteredSchema, NativeProjectionError, SchemaSubset};
use verona_tools::tool::{ModeIdentity, NativeMode};
use verona_tools::validate::{NativeSchema, NativeSchemaError, SchemaBoundary, SchemaCache};
use verona_types::Blake3Digest;
use verona_types::resource::ResourceLabel;

use super::RequestPreamble;

/// The host could not bind an unambiguous native provider declaration.
#[derive(Debug, thiserror::Error)]
pub enum NativeInputError {
    /// The name, variant selection or registered input is incompatible.
    #[error("the native input needs one matching registered definition without variants")]
    Definition,
    /// The selected provider cannot express the structure.
    #[error(transparent)]
    Projection(#[from] NativeProjectionError),
    /// A saved contract failed strict registration.
    #[error(transparent)]
    Contract(#[from] NativeSchemaError),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct NativeInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mode: Option<ModeIdentity>,
    label: ResourceLabel,
    revision: Blake3Digest,
    subset: String,
    offered: FilteredSchema,
}

impl RequestPreamble {
    /// Bind one registered callable to a native input. Choose a subset
    /// supported by the eligible providers in this epoch. A mode may be
    /// inline or deferred. Its registry definition must carry the canonical
    /// input and may not also choose a model-specific schema variant.
    ///
    /// # Errors
    ///
    /// Returns [`NativeInputError`] if the declaration or projection cannot
    /// be used. No unchecked preamble is returned on failure.
    pub fn with_native_input(
        mut self,
        name: &str,
        input: &NativeSchema,
        subset: &SchemaSubset,
    ) -> Result<Self, NativeInputError> {
        if self.native_inputs.contains_key(name)
            || self.registered_input(name) != Some(input.canonical())
            || self.mcp_description_id(name).is_some()
            || verona_context::tool_search::NAMES.contains(&name)
        {
            return Err(NativeInputError::Definition);
        }
        let offered = subset.project_native(input)?;
        self.native_inputs.insert(
            name.to_owned(),
            NativeInput {
                mode: None,
                label: input.label().clone(),
                revision: input.revision(),
                subset: subset.name().to_owned(),
                offered,
            },
        );
        Ok(self)
    }

    /// Bind the captured implementation as well as the selected input.
    /// Pin the package inventory before calling this method.
    ///
    /// # Errors
    ///
    /// Refuses an unpinned or incompatible declaration.
    pub fn with_native_mode(
        self,
        mode: &NativeMode,
        subset: &SchemaSubset,
    ) -> Result<Self, NativeInputError> {
        let name = mode.qualified().as_str();
        if self.package_index_ref() != Some(mode.package_index_ref())
            || (mode.deferred() && self.deferred_tools.get(name).is_none())
        {
            return Err(NativeInputError::Definition);
        }
        let mut bound = self.with_native_input(name, mode.input(), subset)?;
        bound
            .native_inputs
            .get_mut(name)
            .ok_or(NativeInputError::Definition)?
            .mode = Some(mode.identity().clone());
        Ok(bound)
    }

    /// The provider input and losses. Presence in this host inventory
    /// alone does not make a deferred tool callable.
    #[must_use]
    pub fn native_projection(&self, name: &str) -> Option<&FilteredSchema> {
        Some(&self.native_inputs.get(name)?.offered)
    }

    pub(crate) fn native_names(&self) -> impl Iterator<Item = &String> {
        self.native_inputs.keys()
    }

    fn registered_input(&self, name: &str) -> Option<&Value> {
        if let Some(tool) = self.deferred_tools.get(name) {
            return tool.variants.is_empty().then_some(&tool.input_schema);
        }
        if self.variants.contains_key(name) {
            return None;
        }
        self.base.tools.iter().find_map(|tool| match &tool.spec {
            ToolSpec::Function {
                name: registered,
                input_schema,
                ..
            } if registered == name => Some(input_schema),
            _ => None,
        })
    }

    // The registry check prevents a replacement implementation with a
    // changed contract from taking over this name on resume.
    pub(crate) fn native_contract(
        &self,
        name: &str,
        live: &Value,
        mode: Option<&NativeMode>,
        cache: &SchemaCache,
    ) -> Result<NativeSchema, NativeInputError> {
        let bound = self
            .native_inputs
            .get(name)
            .ok_or(NativeInputError::Definition)?;
        if bound.mode.as_ref() != mode.map(NativeMode::identity)
            || mode.is_some_and(|mode| {
                self.package_index_ref() != Some(mode.package_index_ref())
                    || mode.qualified().as_str() != name
                    || mode.input().label() != &bound.label
                    || mode.input().revision() != bound.revision
            })
        {
            return Err(NativeInputError::Definition);
        }
        let canonical = self
            .registered_input(name)
            .filter(|document| *document == live)
            .ok_or(NativeInputError::Definition)?;
        Ok(cache.native(
            &bound.label,
            bound.revision,
            SchemaBoundary::Arguments,
            canonical.to_string().as_bytes(),
        )?)
    }
}
