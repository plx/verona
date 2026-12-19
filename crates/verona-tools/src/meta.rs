//! Tool metadata: behavior hints that drive permissions and scheduling.
//!
//! Owned by #61: Tool trait, registry, metadata, and result model.
//!
//! The four hints follow the MCP tool annotations (`readOnlyHint`,
//! `destructiveHint`, `idempotentHint`, `openWorldHint`) and use the same
//! conservative defaults, so a tool from any source can be described the same
//! way. The concurrency class is Verona's own: it tells the scheduler whether
//! calls may run alongside each other.

use serde::{Deserialize, Serialize};

/// Whether calls to a tool may run concurrently with other calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConcurrencyClass {
    /// The call may run alongside other `Read` calls.
    Read,
    /// The call needs exclusive access: it runs alone.
    Write,
}

/// Behavior hints for a tool.
///
/// The default is the conservative reading of an unannotated tool: it may
/// modify its environment, the change may be destructive, repeating it is not
/// safe, it reaches an open world, and it runs alone. Built-in tools state
/// their real behavior with [`ToolMeta::read_only`] or the `with_*` methods.
///
/// ```
/// use verona_tools::meta::{ConcurrencyClass, ToolMeta};
///
/// let fetch = ToolMeta::read_only().with_open_world(true);
/// assert!(fetch.read_only && fetch.open_world);
/// assert_eq!(fetch.concurrency, ConcurrencyClass::Read);
/// assert!(!fetch.is_destructive());
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the hints are independent yes-or-no answers, as in MCP tool annotations"
)]
// Forces construction through `ToolMeta::conservative` or `ToolMeta::read_only`
// outside this crate.
#[non_exhaustive]
pub struct ToolMeta {
    /// The tool does not modify its environment.
    pub read_only: bool,
    /// A modification may be destructive rather than additive. Meaningful
    /// only when `read_only` is false; see [`ToolMeta::is_destructive`].
    pub destructive: bool,
    /// Calling again with the same arguments has no further effect.
    pub idempotent: bool,
    /// The tool reaches an open set of external entities, such as the web.
    pub open_world: bool,
    /// How calls may be scheduled relative to other calls.
    pub concurrency: ConcurrencyClass,
}

impl ToolMeta {
    /// The conservative hints assumed for an unannotated tool. Same as
    /// [`ToolMeta::default`].
    #[must_use]
    pub const fn conservative() -> Self {
        Self {
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
            concurrency: ConcurrencyClass::Write,
        }
    }

    /// Hints for a tool that only reads a closed, local world: not
    /// destructive, idempotent, and free to run alongside other reads.
    #[must_use]
    pub const fn read_only() -> Self {
        Self {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
            concurrency: ConcurrencyClass::Read,
        }
    }

    /// Sets whether a modification may be destructive.
    #[must_use]
    pub const fn with_destructive(mut self, destructive: bool) -> Self {
        self.destructive = destructive;
        self
    }

    /// Sets whether repeating a call is safe.
    #[must_use]
    pub const fn with_idempotent(mut self, idempotent: bool) -> Self {
        self.idempotent = idempotent;
        self
    }

    /// Sets whether the tool reaches an open world.
    #[must_use]
    pub const fn with_open_world(mut self, open_world: bool) -> Self {
        self.open_world = open_world;
        self
    }

    /// Sets the concurrency class.
    #[must_use]
    pub const fn with_concurrency(mut self, concurrency: ConcurrencyClass) -> Self {
        self.concurrency = concurrency;
        self
    }

    /// Whether a call may destroy something. A read-only tool never does,
    /// whatever its `destructive` hint says.
    #[must_use]
    pub const fn is_destructive(&self) -> bool {
        !self.read_only && self.destructive
    }
}

impl Default for ToolMeta {
    fn default() -> Self {
        Self::conservative()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_conservative() {
        let meta = ToolMeta::default();
        assert!(!meta.read_only);
        assert!(meta.destructive);
        assert!(!meta.idempotent);
        assert!(meta.open_world);
        assert_eq!(meta.concurrency, ConcurrencyClass::Write);
        assert!(meta.is_destructive());
    }

    #[test]
    fn read_only_is_never_destructive() {
        let meta = ToolMeta::read_only().with_destructive(true);
        assert!(!meta.is_destructive());
    }

    #[test]
    fn serde_uses_snake_case() {
        let json = serde_json::to_value(ToolMeta::read_only()).expect("serializes");
        assert_eq!(
            json,
            serde_json::json!({
                "read_only": true,
                "destructive": false,
                "idempotent": true,
                "open_world": false,
                "concurrency": "read",
            })
        );
        let back: ToolMeta = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, ToolMeta::read_only());
    }
}
