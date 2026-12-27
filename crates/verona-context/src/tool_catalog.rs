//! Tool selection for an immutable epoch and receipts for individual requests (#246).
//!
//! The registry determines order. A host chooses which definitions to defer once,
//! before storing the epoch (spec 4.3). Only declared definitions participate in
//! cache placement. A deferred definition, including its model variants, stays
//! available to the host for a later capability load (spec 11.1).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use verona_model::{id::ObjectRef, invocation::InvocationRecord};
use verona_provider::{
    adapter::{Change, SourceMap, Transformation},
    request::{PreambleSource, RequestSourceRef, ToolDefinition as DeclaredTool},
};
use verona_store::objects::{ObjectError, ObjectStore};
use verona_tools::{
    registry::{RegisteredTool, ToolRegistry},
    tool::{ModeIdentity, NativeMode, ToolDefinition},
};
use verona_types::{Blake3Digest, ToolName};

/// Definitions retained in the epoch object, outside the model-visible preamble.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeferredTools(Vec<ToolDefinition>);

impl DeferredTools {
    /// Partition frozen definitions under their qualified names. Both sequences
    /// preserve registry order regardless of discovery order or the size of the
    /// other partition. No implementation is called or queried again.
    pub fn select(
        tools: &ToolRegistry,
        defer: impl Fn(&RegisteredTool) -> bool,
    ) -> (Vec<ToolDefinition>, Self) {
        let mut declared = Vec::new();
        let mut deferred = Vec::new();
        for tool in tools.iter() {
            let destination = if defer(tool) {
                &mut deferred
            } else {
                &mut declared
            };
            destination.push(tool.definition().clone());
        }
        (declared, Self(deferred))
    }

    /// A single index line for hosts offering an on-demand catalog. The
    /// wording is independent of the inventory, even when currently empty.
    pub const INDEX: &str =
        "Optional tools may be available via tool_search. Search before calling a deferred tool.";

    /// The source of the system block that holds [`DeferredTools::INDEX`],
    /// `preamble:optional-tools`. Its presence marks an epoch that offers
    /// the catalog.
    pub const INDEX_SOURCE: PreambleSource<'static> = PreambleSource::Block("optional-tools");

    /// Whether the epoch has no deferred tools.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Immutable definitions, in registry order.
    #[must_use]
    pub fn definitions(&self) -> &[ToolDefinition] {
        &self.0
    }

    /// Look up an exact qualified name in this snapshot.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&ToolDefinition> {
        self.0.iter().find(|tool| tool.name.as_str() == name)
    }

    /// Apply a child scope's tool restrictions before storing its epoch.
    pub fn retain(&mut self, allows: impl Fn(&str) -> bool) {
        self.0.retain(|tool| allows(tool.name.as_str()));
    }
}

/// Sources for which the adapter placed a complete declaration or manual
/// (#1593). A cache or format change alone does not hide the source. Both
/// dispatch and inspection use the adapter's record of the same request.
#[must_use]
pub fn complete_sources<'a>(
    map: &'a SourceMap,
    changes: &[Transformation],
) -> BTreeSet<&'a RequestSourceRef> {
    let mut sources: BTreeSet<_> = map.mappings().iter().map(|m| &m.source).collect();
    for change in changes {
        match change.change {
            Change::Truncated { .. } | Change::Omitted { .. } | Change::OmittedBound => {
                sources.remove(&change.source);
            }
            Change::CacheBreakpointDropped { .. } | Change::Converted { .. } => {}
        }
    }
    sources
}

/// The name and exact implementation of a native mode in a frozen epoch
/// (#1593). Only registered modes get a provider spelling. Ordinary tools,
/// including external names, keep their existing grammar.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenMode {
    /// Which export, signature and package revision this binding names.
    #[serde(flatten)]
    identity: ModeIdentity,
    // Older epochs stored the bare ModeIdentity. Every new binding records
    // a name, even when the provider uses the logical name unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_name: Option<ToolName>,
}

impl FrozenMode {
    /// Select a spelling supported by both inline and fallback adapters.
    /// The caller checks for collisions against the entire epoch. Never
    /// attempt to recover the logical name by editing an incoming string.
    #[must_use]
    pub fn bind(mode: &NativeMode) -> Self {
        let logical = mode.qualified().as_str();
        let spelling = if logical.len() > 64 {
            Blake3Digest::of(logical.as_bytes()).to_hex()
        } else {
            logical.replace('.', "_")
        };
        Self {
            identity: mode.identity().clone(),
            provider_name: Some(spelling.into()),
        }
    }

    /// The export and implementation selected before projection.
    #[must_use]
    pub const fn identity(&self) -> &ModeIdentity {
        &self.identity
    }

    /// Identity attached to a scoped load. An older epoch stored the
    /// association only in its preamble. Keep that format on resume so
    /// its original loads still match their immutable object references.
    #[must_use]
    pub const fn load_identity(&self) -> Option<&ModeIdentity> {
        if self.provider_name.is_some() {
            Some(&self.identity)
        } else {
            None
        }
    }

    /// The exact name sent in a definition or fallback manual.
    #[must_use]
    pub fn spelling<'a>(&'a self, logical: &'a str) -> &'a str {
        self.provider_name
            .as_ref()
            .map_or(logical, ToolName::as_str)
    }
}

/// The reverse lookup for one provider name in a particular request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExposedMode {
    /// The registered tool and source, with its qualified logical name.
    pub qualified: ToolName,
    /// The export, mode and revision of the advertised implementation.
    pub identity: ModeIdentity,
}

/// The logical names of tools in one frozen invocation (spec 13.1).
/// Provider-specific spellings and exact schemas live in the request body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolReceipt {
    /// All available names, including deferred ones, in lexical order.
    pub available: BTreeSet<String>,
    /// Ordered tools included in the epoch's preamble before model selection.
    pub included: Vec<String>,
    /// Ordered definitions that have locations in the lowered request, including
    /// scoped tool loads. Unknown for older invocations with no source map.
    pub prepared: Option<Vec<String>>,
    /// Prepared native modes, keyed by their exact provider spelling.
    /// Unknown if this invocation did not capture a source map.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modes: Option<BTreeMap<ToolName, ExposedMode>>,
    /// Prepared definitions confirmed by provider acknowledgement or response.
    /// Unknown until receipt is established, including after a transport error.
    pub sent: Option<Vec<String>>,
}

/// Failure reading a recorded catalog or source map.
#[derive(Debug, thiserror::Error)]
pub enum ReceiptError {
    /// One provider spelling names more than one callable.
    #[error("ambiguous provider tool name in the frozen request")]
    Collision,
    /// A required object was missing or unreadable.
    #[error(transparent)]
    Store(#[from] ObjectError),
    /// A recorded object had an invalid shape.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

// Read only the tool fields of the epoch. The rest belongs to verona-core.
#[derive(Deserialize)]
struct Snapshot {
    #[serde(default)]
    tools: Vec<DeclaredTool>,
    #[serde(default)]
    deferred_tools: DeferredTools,
    #[serde(default)]
    native_inputs: BTreeMap<String, Input>,
}

// Only the mode association is needed to interpret the source map.
#[derive(Deserialize)]
struct Input {
    mode: Option<FrozenMode>,
}

impl ToolReceipt {
    /// Join the epoch and source map named by the invocation without consulting
    /// today's registry. Mappings use source identities, so provider renaming and
    /// multiple locations per tool do not introduce duplicates.
    ///
    /// # Errors
    /// If a referenced snapshot or source map is missing or malformed.
    pub fn read(
        store: &dyn ObjectStore,
        invocation: &InvocationRecord,
    ) -> Result<Self, ReceiptError> {
        let read = |reference: ObjectRef| store.get(reference.as_digest());
        let snapshot: Snapshot =
            serde_json::from_slice(&read(invocation.input.preamble_ref)?.bytes)?;
        let map = invocation.input.source_map_ref.map(read).transpose()?;
        let mappings = map
            .as_ref()
            .map(|object| serde_json::from_slice::<SourceMap>(&object.bytes))
            .transpose()?;
        let included: Vec<_> = snapshot
            .tools
            .iter()
            .map(|tool| tool.spec.name().to_owned())
            .collect();
        let available: BTreeSet<String> = included
            .iter()
            .cloned()
            .chain(
                snapshot
                    .deferred_tools
                    .definitions()
                    .iter()
                    .map(|tool| tool.name.to_string()),
            )
            .collect();
        let mut logical = BTreeMap::new();
        for (name, input) in &snapshot.native_inputs {
            if let Some(mode) = &input.mode {
                let wire = mode.spelling(name);
                if (name != wire && available.contains(wire))
                    || logical.insert(wire, name).is_some()
                {
                    return Err(ReceiptError::Collision);
                }
            }
        }
        let changes: Vec<Transformation> = if !logical.is_empty()
            && mappings.is_some()
            && let Some(reference) = invocation.input.reported_transformations_ref
        {
            serde_json::from_slice(&read(reference)?.bytes)?
        } else {
            Vec::new()
        };
        let prepared = mappings.as_ref().map(|map| {
            let sources = complete_sources(map, &changes);
            let mut names: Vec<_> = snapshot
                .tools
                .iter()
                .filter(|tool| sources.contains(&tool.source))
                .map(|tool| tool.spec.name().to_owned())
                .collect();
            for name in map
                .mappings()
                .iter()
                .filter(|mapping| sources.contains(&mapping.source))
                .filter_map(|mapping| mapping.loaded_tool.as_ref())
            {
                let name = logical.get(name.as_str()).copied().unwrap_or(name);
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
            names
        });
        let modes = prepared.as_ref().map(|names| {
            names
                .iter()
                .filter_map(|name| {
                    let mode = snapshot.native_inputs.get(name)?.mode.as_ref()?;
                    Some((
                        mode.spelling(name).into(),
                        ExposedMode {
                            qualified: name.as_str().into(),
                            identity: mode.identity.clone(),
                        },
                    ))
                })
                .collect()
        });
        let sent = if invocation.model_received() {
            prepared.clone()
        } else {
            None
        };
        Ok(Self {
            available,
            included,
            prepared,
            modes,
            sent,
        })
    }
}
