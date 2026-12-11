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
    registry::{RegistryError, ToolOrigin, ToolRegistry, validate_namespace},
    result::{ToolError, ToolResult},
    tool::{Tool, ToolDefinition, ToolVariant},
};

/// Whether the host accepts a source's behavioral hints for scheduling and permissions.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SourceTrust {
    /// Ignore advertised behavioral hints. Calls receive conservative metadata.
    #[default]
    Untrusted,
    /// Accept the source's tool metadata. Ordinary permission checks still apply.
    Trusted,
}

/// A built-in, MCP, extension, or client tool provider.
#[async_trait]
pub trait ToolSource: Send + Sync {
    /// List the complete current catalogue under local names.
    ///
    /// # Errors
    /// Returns the source's listing or transport error.
    async fn list(&self) -> Result<Vec<ToolDefinition>, ToolError>;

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
        Ok(self.definitions())
    }

    async fn call(
        &self,
        name: &str,
        ctx: &ToolContext,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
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
}

impl Mounted {
    fn disconnected(&self) -> bool {
        self.changes
            .as_ref()
            .is_some_and(|rx| rx.has_changed().is_err())
    }

    async fn snapshot(&self, origin: &ToolOrigin) -> Result<ToolRegistry, SourceError> {
        let mut staged = ToolRegistry::new();
        for mut definition in self.source.list().await? {
            if self.trust == SourceTrust::Untrusted {
                definition.meta = ToolMeta::conservative();
            }
            let tool = SourceTool {
                definition,
                source: self.source.clone(),
            };
            staged.insert(origin.clone(), Arc::new(tool), Some(self.trust))?;
        }
        Ok(staged)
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
        if let Some(namespace) = origin.namespace() {
            validate_namespace(namespace)?;
        } else if trust == SourceTrust::Untrusted {
            return Err(SourceError::NamespaceRequired);
        }
        let mounted = Mounted {
            changes: source.subscribe(),
            source,
            trust,
            dirty: false,
        };
        let staged = mounted.snapshot(&origin).await?;
        if mounted.disconnected() {
            return Err(SourceError::Disconnected);
        }
        self.install_snapshot(&origin, staged)?;
        self.sources.insert(origin, mounted);
        Ok(())
    }

    /// The attached origins, including sources with empty catalogues.
    pub fn source_origins(&self) -> impl Iterator<Item = &ToolOrigin> {
        self.sources.keys()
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
        self.install_snapshot(origin, staged?)?;
        self.sources
            .get_mut(origin)
            .ok_or_else(|| SourceError::Absent(origin.clone()))?
            .dirty = false;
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
    fn name(&self) -> &str {
        &self.definition.name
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
