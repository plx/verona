//! Tool selection for an immutable epoch and receipts for individual requests (#246).
//!
//! The registry determines order. A host chooses which definitions to defer once,
//! before storing the epoch (spec 4.3). Only declared definitions participate in
//! cache placement. A deferred definition, including its model variants, stays
//! available to the host for a later capability load (spec 11.1).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use verona_model::{id::ObjectRef, invocation::InvocationRecord};
use verona_provider::{
    adapter::SourceMap,
    request::{PreambleSource, ToolDefinition as DeclaredTool},
};
use verona_store::objects::{Digest, ObjectError, ObjectStore};
use verona_tools::{
    registry::{RegisteredTool, ToolRegistry},
    tool::ToolDefinition,
};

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
        self.0.iter().find(|tool| tool.name == name)
    }

    /// Apply a child scope's tool restrictions before storing its epoch.
    pub fn retain(&mut self, allows: impl Fn(&str) -> bool) {
        self.0.retain(|tool| allows(&tool.name));
    }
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
    /// Prepared definitions confirmed by provider acknowledgement or response.
    /// Unknown until receipt is established, including after a transport error.
    pub sent: Option<Vec<String>>,
}

/// Failure reading a recorded catalog or source map.
#[derive(Debug, thiserror::Error)]
pub enum ReceiptError {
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
        let read = |reference: ObjectRef| store.get(&Digest::from_bytes(*reference.digest()));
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
        let available = included
            .iter()
            .cloned()
            .chain(
                snapshot
                    .deferred_tools
                    .definitions()
                    .iter()
                    .map(|tool| tool.name.clone()),
            )
            .collect();
        let prepared = mappings.as_ref().map(|map| {
            let sources: BTreeSet<_> = map
                .mappings()
                .iter()
                .map(|mapping| &mapping.source)
                .collect();
            let mut names: Vec<_> = snapshot
                .tools
                .iter()
                .filter(|tool| sources.contains(&tool.source))
                .map(|tool| tool.spec.name().to_owned())
                .collect();
            for name in map
                .mappings()
                .iter()
                .filter_map(|mapping| mapping.loaded_tool.as_ref())
            {
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
            names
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
            sent,
        })
    }
}
