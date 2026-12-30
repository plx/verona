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

/// Top-level argument containing the paths used for file policy checks.
/// Patch parsing supplies the synthetic `paths` array.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PathArgument {
    /// One file or directory.
    Path,
    /// All files touched by one patch.
    Paths,
}

impl PathArgument {
    /// Key in the arguments presented to the permission matcher.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Path => "path",
            Self::Paths => "paths",
        }
    }
}

/// The file behavior declared by a built-in (#766). These are the supported
/// combinations of path, read filtering, observation and mutation. The host
/// still checks the path and permission rules for each individual call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileAccess {
    /// Read the contents of one file and start watching it for changes.
    Read,
    /// List or search paths below a directory, with a read filter.
    Walk,
    /// Modify one file, updating an existing watch.
    Edit,
    /// Edit several paths, reporting each committed mutation independently.
    Patch,
    /// Query symbols, including source and secondary locations.
    Symbols,
    /// Ask for diagnostics on one path, subject to a separate disclosure check.
    Diagnostics,
}

impl FileAccess {
    /// The path parameter of this operation.
    #[must_use]
    pub const fn argument(self) -> PathArgument {
        match self {
            Self::Patch => PathArgument::Paths,
            Self::Read | Self::Walk | Self::Edit | Self::Symbols | Self::Diagnostics => {
                PathArgument::Path
            }
        }
    }

    /// Whether the tool edits the files described by its path argument.
    #[must_use]
    pub const fn edits_files(self) -> bool {
        matches!(self, Self::Edit | Self::Patch)
    }

    /// Whether normal `read` rules also apply to the named file.
    #[must_use]
    pub const fn reveals_contents(self) -> bool {
        matches!(self, Self::Read | Self::Symbols)
    }

    /// Whether results from a directory walk need per-path filtering.
    #[must_use]
    pub const fn lists_paths(self) -> bool {
        matches!(self, Self::Walk)
    }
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
    /// File behavior for a built-in. Absent in older epochs and on MCP tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<FileAccess>,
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
            files: None,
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
            files: None,
        }
    }

    /// Declares a built-in tool's file behavior.
    #[must_use]
    pub const fn with_files(mut self, files: FileAccess) -> Self {
        self.files = Some(files);
        self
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
    fn legacy_definition_decodes_without_changing_the_bytes_of_plain_hints() {
        use crate::tool::ToolDefinition;
        let old = r#"{"name":"read","description":"Read","input_schema":{},"meta":{"read_only":true,"destructive":false,"idempotent":true,"open_world":false,"concurrency":"read"}}"#;
        let mut definition: ToolDefinition = serde_json::from_str(old).unwrap();
        assert_eq!(definition.meta, ToolMeta::read_only());
        assert_eq!(serde_json::to_string(&definition).unwrap(), old);
        definition.meta = definition.meta.with_files(FileAccess::Read);
        let new = serde_json::to_vec(&definition).unwrap();
        assert_eq!(
            serde_json::from_slice::<ToolDefinition>(&new).unwrap(),
            definition
        );
    }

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
