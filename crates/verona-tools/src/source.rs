//! Namespaced tool sources that can connect, change their catalogue and disconnect (#172).
//!
//! The host assigns each source its origin and trust. Remote catalogues supply
//! local names and definitions. The registry qualifies names before advertising
//! them and dispatches calls using the original local name.

use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use serde_json::Value;
use thiserror::Error;
use tokio::sync::watch;
use verona_catalog::family::ModelFamily;

use crate::{
    context::ToolContext,
    meta::ToolMeta,
    registry::{RegistryError, ToolOrigin, ToolRegistry},
    result::{ToolError, ToolResult},
    tool::{Tool, ToolDefinition, ToolVariant},
};

/// Default number of tools to declare inline for each configured or editor
/// MCP server. Hosts can select a different policy when assembling an epoch.
pub const MCP_INLINE_LIMIT: usize = 64;

/// Whether the host accepts a source's behavioral hints for scheduling and permissions.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SourceTrust {
    /// Ignore advertised behavioral hints. Calls receive conservative metadata.
    #[default]
    Untrusted,
    /// Accept the source's tool metadata. Ordinary permission checks still apply.
    Trusted,
}

/// A single catalogue read and its optional record for the session journal (#232).
/// A source that filters tools before registration can retain what was offered
/// in the record. Neither credentials nor transport state belong in that record.
#[derive(Debug)]
pub struct SourceListing {
    /// Definitions approved by the host's source filters, under local names.
    pub tools: Vec<ToolDefinition>,
    /// Source-specific catalogue facts from the same read, before registration.
    pub snapshot: Option<Value>,
}

/// A built-in, MCP, extension, or client tool provider.
#[async_trait]
pub trait ToolSource: Send + Sync {
    /// List the complete current catalogue under local names.
    ///
    /// # Errors
    /// Returns the source's listing or transport error.
    async fn list(&self) -> Result<Vec<ToolDefinition>, ToolError>;

    /// Obtain definitions and an optional journal snapshot atomically.
    ///
    /// # Errors
    /// Returns the source's listing or transport error.
    async fn list_with_snapshot(&self) -> Result<SourceListing, ToolError> {
        Ok(SourceListing {
            tools: self.list().await?,
            snapshot: None,
        })
    }

    /// Call a listed local name, preserving the operation's context and cancellation.
    ///
    /// # Errors
    /// Returns a typed tool failure, including unknown names or lost connections.
    async fn call(
        &self,
        name: &str,
        ctx: &ToolContext,
        args: Value,
    ) -> Result<ToolResult, ToolError>;

    /// Subscribe to catalogue invalidations. Send a unit value on each change.
    /// Closing all senders signals disconnection. Fixed sources need no channel.
    fn subscribe(&self) -> Option<watch::Receiver<()>> {
        None
    }
}

/// A host-built registry can supply a fixed set of tools through the same interface.
#[async_trait]
impl ToolSource for ToolRegistry {
    async fn list(&self) -> Result<Vec<ToolDefinition>, ToolError> {
        // Re-exporting would lose the pinned implementation and mode.
        Ok(self
            .iter()
            .filter(|entry| entry.native_mode().is_none())
            .map(|entry| entry.definition().clone())
            .collect())
    }

    async fn call(
        &self,
        name: &str,
        ctx: &ToolContext,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        if self
            .get(name)
            .is_some_and(|entry| entry.native_mode().is_some())
        {
            return Err(ToolError::failed(
                "a native mode requires its own registered binding",
            ));
        }
        self.try_call(name, ctx, args).await
    }
}

/// Outcome of processing a source's pending catalogue notifications.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceUpdate {
    /// No notification was pending.
    Unchanged,
    /// A complete fresh catalogue was installed.
    Refreshed,
    /// The source disconnected and its tools were removed.
    Disconnected,
}

/// Attaching or refreshing a source failed.
#[derive(Debug, Error)]
pub enum SourceError {
    /// The host already attached a source under this origin.
    #[error("tool source {0} is already attached")]
    Attached(ToolOrigin),
    /// The host requested a source which is absent.
    #[error("tool source {0} is not attached")]
    Absent(ToolOrigin),
    /// A source lost its connection during attachment.
    #[error("tool source disconnected before attachment")]
    Disconnected,
    /// Built-in names are reserved for host-trusted implementations.
    #[error("untrusted sources require a namespace")]
    NamespaceRequired,
    /// A catalogue entry is invalid or collides with another tool.
    #[error(transparent)]
    Registry(#[from] RegistryError),
    /// The source could not produce its catalogue.
    #[error(transparent)]
    Listing(#[from] ToolError),
}

#[derive(Clone)]
pub(crate) struct Mounted {
    source: Arc<dyn ToolSource>,
    trust: SourceTrust,
    changes: Option<watch::Receiver<()>>,
    dirty: bool,
    snapshot: Option<Arc<Value>>,
}

impl Mounted {
    fn disconnected(&self) -> bool {
        self.changes
            .as_ref()
            .is_some_and(|rx| rx.has_changed().is_err())
    }

    async fn snapshot(
        &self,
        origin: &ToolOrigin,
    ) -> Result<(ToolRegistry, Option<Arc<Value>>), SourceError> {
        let mut staged = ToolRegistry::new();
        let listing = self.source.list_with_snapshot().await?;
        for mut definition in listing.tools {
            if self.trust == SourceTrust::Untrusted {
                definition.meta = ToolMeta::conservative();
            }
            let tool = SourceTool {
                definition,
                source: Arc::clone(&self.source),
            };
            staged.insert(origin.clone(), Arc::new(tool), Some(self.trust))?;
        }
        Ok((staged, listing.snapshot.map(Arc::new)))
    }
}

impl ToolRegistry {
    /// Attach one source, subscribing before its first list so a racing update survives.
    ///
    /// # Errors
    /// Invalid catalogues, duplicate origins and listing failures leave the registry intact.
    pub async fn attach_source(
        &mut self,
        origin: ToolOrigin,
        trust: SourceTrust,
        source: Arc<dyn ToolSource>,
    ) -> Result<(), SourceError> {
        if self.sources.contains_key(&origin) {
            return Err(SourceError::Attached(origin));
        }
        if origin == ToolOrigin::Builtin && trust == SourceTrust::Untrusted {
            return Err(SourceError::NamespaceRequired);
        }
        let mut mounted = Mounted {
            changes: source.subscribe(),
            source,
            trust,
            dirty: false,
            snapshot: None,
        };
        let (staged, snapshot) = mounted.snapshot(&origin).await?;
        if mounted.disconnected() {
            return Err(SourceError::Disconnected);
        }
        self.install_snapshot(&origin, staged)?;
        mounted.snapshot = snapshot;
        self.sources.insert(origin, mounted);
        Ok(())
    }

    /// The attached origins, including sources with empty catalogues.
    pub fn source_origins(&self) -> impl Iterator<Item = &ToolOrigin> {
        self.sources.keys()
    }

    /// Catalogue facts for the last successfully registered listing, if supplied.
    #[must_use]
    pub fn source_snapshot(&self, origin: &ToolOrigin) -> Option<&Value> {
        self.sources.get(origin)?.snapshot.as_deref()
    }

    /// Snapshot-bearing sources with pending notifications or failed refreshes.
    /// Each registry clone tracks the notifications it has consumed independently.
    pub fn pending_snapshots(&self) -> impl Iterator<Item = &ToolOrigin> {
        self.sources.iter().filter_map(|(origin, mounted)| {
            (mounted.snapshot.is_some()
                && (mounted.dirty
                    || mounted
                        .changes
                        .as_ref()
                        .is_some_and(|changes| changes.has_changed().unwrap_or(true))))
            .then_some(origin)
        })
    }

    /// Process any pending change for one source. Changes may coalesce. Listing
    /// errors keep the last good snapshot and remain pending for the next call.
    ///
    /// # Errors
    /// Returns an absent source, a listing failure or an invalid catalogue.
    pub async fn refresh_source(
        &mut self,
        origin: &ToolOrigin,
    ) -> Result<SourceUpdate, SourceError> {
        let mounted = self
            .sources
            .get_mut(origin)
            .ok_or_else(|| SourceError::Absent(origin.clone()))?;
        let Some(changes) = &mut mounted.changes else {
            return Ok(SourceUpdate::Unchanged);
        };
        match changes.has_changed() {
            Err(_) => {
                self.detach_source(origin);
                return Ok(SourceUpdate::Disconnected);
            }
            Ok(false) if !mounted.dirty => return Ok(SourceUpdate::Unchanged),
            Ok(_) => {}
        }
        changes.borrow_and_update();
        mounted.dirty = true;
        let staged = mounted.snapshot(origin).await;
        if mounted.disconnected() {
            self.detach_source(origin);
            return Ok(SourceUpdate::Disconnected);
        }
        let (staged, snapshot) = staged?;
        self.install_snapshot(origin, staged)?;
        let mounted = self
            .sources
            .get_mut(origin)
            .ok_or_else(|| SourceError::Absent(origin.clone()))?;
        mounted.snapshot = snapshot;
        mounted.dirty = false;
        Ok(SourceUpdate::Refreshed)
    }

    /// Detach a source and remove its listed tools. Independent host registrations survive.
    pub fn detach_source(&mut self, origin: &ToolOrigin) -> bool {
        if self.sources.remove(origin).is_none() {
            return false;
        }
        self.clear_source_tools(origin);
        true
    }
}

struct SourceTool {
    definition: ToolDefinition,
    source: Arc<dyn ToolSource>,
}

#[async_trait]
impl Tool for SourceTool {
    fn definition(&self) -> ToolDefinition {
        // Preserve source metadata that is not part of a provider schema.
        self.definition.clone()
    }
    fn name(&self) -> &str {
        self.definition.name.as_str()
    }
    fn description(&self) -> &str {
        &self.definition.description
    }
    fn input_schema(&self) -> Value {
        self.definition.input_schema.clone()
    }
    fn output_schema(&self) -> Option<Value> {
        self.definition.output_schema.clone()
    }
    fn variants(&self) -> BTreeMap<ModelFamily, ToolVariant> {
        self.definition.variants.clone()
    }
    fn meta(&self) -> ToolMeta {
        self.definition.meta
    }
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        self.source.call(self.name(), ctx, args).await
    }
}
