//! Model-callable patch tool backed by the scheduler's per-call authorizations (#202).
//!
//! The tool refuses what the model may not see, like the other file tools
//! (#745).

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use verona_types::BuiltinTool;

use async_trait::async_trait;
use serde_json::{Value, json};
use verona_exec::env::Environment;
use verona_tools::{
    context::ToolContext,
    meta::{FileAccess, ToolMeta},
    result::{ToolError, ToolResult},
    tool::Tool,
};
use verona_tools_fs::{state::FileStateTracker, visibility::PathVisibility};

use crate::{Change, Patch, Physical};

/// The environment and physical targets checked for this individual operation.
/// A path that changes target before a mutation requires new authorization.
#[derive(Debug)]
pub struct PatchAccess {
    env: Arc<dyn Environment>,
    /// Each spelling in the patch, and the physical target the host allowed.
    paths: BTreeMap<PathBuf, Physical>,
}

impl PatchAccess {
    /// Workspace spellings and authorized targets for per-file edit observers.
    pub fn targets(&self) -> impl Iterator<Item = (&Path, &Physical)> {
        self.paths
            .iter()
            .map(|(given, physical)| (given.as_path(), physical))
    }

    /// Bind the authorized patch path spellings to the physical targets checked by the host.
    ///
    /// `paths` maps each spelling in the patch to the canonical path the
    /// host's path policy allowed for it.
    #[must_use]
    pub fn new(env: Arc<dyn Environment>, paths: BTreeMap<PathBuf, PathBuf>) -> Self {
        let paths = paths
            .into_iter()
            .map(|(given, canonical)| (given, Physical(canonical)))
            .collect();
        Self { env, paths }
    }
}

const DESCRIPTION: &str = "Apply a contextual patch to workspace files. Wrap the patch in *** Begin Patch and *** End Patch. Use *** Add File: path with +lines, *** Delete File: path, or *** Update File: path with optional *** Move to: destination and @@ chunks. Prefix context lines with a space, removals with -, and additions with +. Read existing files before changing them. An updated file keeps its encoding and line endings.";

/// The built-in Codex-format patch tool, sharing read records with the other file tools.
#[derive(Debug)]
pub struct PatchTool {
    files: Arc<FileStateTracker>,
    visibility: PathVisibility,
    description: String,
}

impl PatchTool {
    /// Use the session's existing file read tracker.
    #[must_use]
    pub fn new(files: Arc<FileStateTracker>) -> Self {
        let visibility = PathVisibility::default();
        Self {
            files,
            description: describe(&visibility),
            visibility,
        }
    }

    /// Asks this filter which paths are off limits, the one that every tool
    /// of the session shares.
    #[must_use]
    pub fn with_visibility(self, visibility: PathVisibility) -> Self {
        Self {
            files: self.files,
            description: describe(&visibility),
            visibility,
        }
    }
}

/// The tool's description, with the paths that `visibility` hides.
fn describe(visibility: &PathVisibility) -> String {
    match visibility.note("added, changed, moved or deleted") {
        Some(note) => format!("{DESCRIPTION} {note}"),
        None => DESCRIPTION.to_owned(),
    }
}

#[async_trait]
impl Tool for PatchTool {
    fn name(&self) -> &'static str {
        BuiltinTool::ApplyPatch.name()
    }
    fn description(&self) -> &str {
        &self.description
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"patch":{"type":"string","description":"The complete Codex-format patch."}},"required":["patch"],"additionalProperties":false})
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::conservative()
            .with_files(FileAccess::Patch)
            .with_open_world(false)
    }
    async fn call(&self, ctx: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        ctx.check_cancelled()?;
        let access = ctx.environment_as::<PatchAccess>()?;
        let text = args["patch"]
            .as_str()
            .ok_or_else(|| ToolError::invalid_arguments("patch must be a string"))?;
        let operations =
            Patch::parse(text).map_err(|e| ToolError::invalid_arguments(e.to_string()))?;
        let applied = operations
            .apply_with_visibility(
                access.env.as_ref(),
                &self.files,
                &self.visibility,
                |given, physical| {
                    !ctx.cancellation().is_cancelled() && access.paths.get(given) == Some(physical)
                },
            )
            .await;
        let (changes, error) = match applied {
            Ok(changes) => (changes, None),
            Err(failure) => (failure.completed, Some(failure.message)),
        };
        let mut lines = Vec::new();
        let mut files = Vec::new();
        for change in changes {
            let (action, path) = match change {
                Change::Written(p) => ("wrote", p),
                Change::Removed(p) => ("removed", p),
            };
            lines.push(format!("{action} {}", access.env.roots().display(&path)));
            files.push(json!({"action":action,"path":path}));
        }
        if let Some(message) = &error {
            lines.push(message.clone());
        }
        Ok(ToolResult::text(lines.join("\n"))
            .with_structured(json!({"files":files}))
            .with_error(error.is_some()))
    }
}
