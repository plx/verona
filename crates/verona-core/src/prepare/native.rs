//! Freeze a native tool argument contract with its provider projection (#1582).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_context::tool_catalog::FrozenMode;
use verona_model::id::ObjectRef;
use verona_provider::request::{Preamble, ToolLoad, ToolSpec};
use verona_tools::schema::{FilteredSchema, NativeProjectionError, SchemaSubset};
use verona_tools::tool::{ModeIdentity, NativeMode};
use verona_tools::validate::{NativeSchema, NativeSchemaError, SchemaBoundary, SchemaCache};
use verona_types::resource::ResourceLabel;
use verona_types::{Blake3Digest, BuiltinTool};

use super::RequestPreamble;

/// The host could not bind an unambiguous native provider declaration.
#[derive(Debug, thiserror::Error)]
pub enum NativeInputError {
    /// The name, variant selection or registered input is incompatible.
    #[error("the native input needs one matching registered definition without variants")]
    Definition,
    /// More than one callable could answer to a provider spelling.
    #[error("ambiguous provider name for a native mode")]
    Collision,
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
    mode: Option<FrozenMode>,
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
        if !self.unbound_modes.contains(name)
            || self.package_index_ref() != Some(mode.package_index_ref())
            || (mode.deferred() && self.deferred_tools.get(name).is_none())
        {
            return Err(NativeInputError::Definition);
        }
        let mut bound = self.with_native_input(name, mode.input(), subset)?;
        bound
            .native_inputs
            .get_mut(name)
            .ok_or(NativeInputError::Definition)?
            .mode = Some(FrozenMode::bind(mode));
        bound.unbound_modes.remove(name);
        if !bound.distinct_modes() {
            return Err(NativeInputError::Collision);
        }
        Ok(bound)
    }

    /// Mode bindings are kept outside the provider's schema and description.
    pub(crate) fn modes(&self) -> impl Iterator<Item = (&str, &FrozenMode)> {
        self.native_inputs
            .iter()
            .filter_map(|(name, input)| Some((name.as_str(), input.mode.as_ref()?)))
    }

    pub(super) fn mode_cues(&self, preamble: &mut Preamble) {
        let modes = self.deferred_tools.definitions().iter().filter_map(|tool| {
            let name = tool.name.as_str();
            // Keep the original system prefix when continuing an older epoch.
            self.mode(name)?.load_identity()?;
            Some((name, tool.description.as_str()))
        });
        verona_context::tool_search::mode_cues(preamble, modes);
    }

    fn mode(&self, name: &str) -> Option<&FrozenMode> {
        self.native_inputs.get(name)?.mode.as_ref()
    }

    pub(super) fn project_name(&self, name: &mut String) {
        if let Some(mode) = self.mode(name) {
            let spelling = mode.spelling(name);
            if spelling != name {
                *name = spelling.to_owned();
            }
        }
    }

    // Check the full inventory, including deferred and host-added tools.
    // A collision with an unloaded name would make dispatch depend on order.
    pub(super) fn distinct_modes(&self) -> bool {
        if self.native_inputs.is_empty() {
            return true;
        }
        let mut names: BTreeSet<_> = self
            .tool_names()
            .chain(
                self.deferred_tools
                    .definitions()
                    .iter()
                    .map(|tool| tool.name.as_str()),
            )
            .collect();
        self.modes().all(|(name, mode)| {
            let spelling = mode.spelling(name);
            spelling == name
                || (BuiltinTool::from_name(spelling).is_none() && names.insert(spelling))
        })
    }

    /// Tag new mode loads with the selected revision. Ordinary tools and
    /// pre-existing epochs keep their original bytes. Never put the host
    /// identity in the provider-visible definition.
    pub(crate) fn recorded_load<'a>(&'a self, load: &'a ToolLoad) -> impl Serialize + 'a {
        #[derive(Serialize)]
        struct Recorded<'a> {
            #[serde(flatten)]
            load: &'a ToolLoad,
            #[serde(skip_serializing_if = "Option::is_none")]
            mode: Option<&'a ModeIdentity>,
        }
        Recorded {
            load,
            mode: self.mode(&load.name).and_then(FrozenMode::load_identity),
        }
    }

    pub(crate) fn bound_load(
        &self,
        load: &ToolLoad,
        reference: ObjectRef,
    ) -> Result<bool, serde_json::Error> {
        // An ordinary replacement must reject a tagged mode load, just
        // as a mode must reject an untagged load of the same definition.
        let bytes = serde_json::to_vec(&self.recorded_load(load))?;
        Ok(ObjectRef::of(&bytes) == reference)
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
        if bound.mode.as_ref().map(FrozenMode::identity) != mode.map(NativeMode::identity)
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
