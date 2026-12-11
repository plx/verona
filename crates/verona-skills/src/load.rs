//! Activate a frozen skill and resolve relative bundle paths under its physical package (#236).

use crate::snapshot::{Available, Inclusion, Snapshot};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use verona_model::id::ObjectRef;
use verona_tools::{
    context::ToolContext,
    meta::ToolMeta,
    result::{ToolError, ToolResult},
    tool::Tool,
};

/// The registered capability activation tool.
pub const NAME: &str = "load_skill";

/// An activation receipt. The engine appends the referenced manual as a region capability.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Activation {
    /// Exact frozen name.
    pub name: String,
    /// Immutable manual selected by the catalog.
    pub manual_ref: ObjectRef,
    /// Package directory for bundled scripts run through the normal shell tool.
    pub package_root: PathBuf,
}

/// Metadata-only dispatcher. Actual activation is committed with the tool result by the engine.
#[derive(Debug)]
pub struct LoadSkill {
    catalog: Arc<Snapshot>,
}

impl LoadSkill {
    /// Bind the dispatcher to this epoch's immutable catalog.
    #[must_use]
    pub fn new(catalog: Arc<Snapshot>) -> Self {
        Self { catalog }
    }
}

impl Snapshot {
    /// Highest-precedence available package, including a name omitted from the metadata budget.
    #[must_use]
    pub fn package(&self, name: &str) -> Option<&Available> {
        self.available
            .iter()
            .find(|s| s.name == name && s.inclusion != Inclusion::Shadowed)
    }
}

#[async_trait]
impl Tool for LoadSkill {
    fn name(&self) -> &'static str {
        NAME
    }
    fn description(&self) -> &'static str {
        "Load a named installed skill's frozen instructions into the current context. Read a bundled file with the read tool using skill://NAME/relative/path. Run bundled scripts through the ordinary shell tool with the returned package directory and normal permissions."
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"name":{"type":"string","minLength":1}},"required":["name"],"additionalProperties":false})
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }
    async fn call(&self, _: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let name = args["name"]
            .as_str()
            .ok_or_else(|| ToolError::failed("expected a skill name"))?;
        let skill = self.catalog.package(name).ok_or_else(|| {
            ToolError::failed(format!("unknown skill {name:?} in the frozen catalog"))
        })?;
        let receipt = Activation {
            name: skill.name.clone(),
            manual_ref: skill.manual_ref,
            package_root: skill.package_root.clone(),
        };
        let message = format!(
            "Loaded skill {name}. Read bundled files with skill://{name}/relative/path. \
             The package directory for shell commands is {}.",
            skill.package_root.display()
        );
        let data = serde_json::to_value(receipt).map_err(|e| ToolError::failed(e.to_string()))?;
        Ok(ToolResult::text(message).with_structured(data))
    }
}

/// Resolve a skill-relative filename to a canonical regular file inside its frozen
/// physical package and discovery boundary. The normal read tool still applies its
/// own path, permission, resource and format limits to the resolved file.
///
/// # Errors
/// Rejects invalid paths, missing files and links that leave the package.
pub fn resolve_resource(skill: &Available, relative: &Path) -> Result<PathBuf, String> {
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err("skill resources require a relative filename without parent components".into());
    }
    let root = skill
        .package_root
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let boundary = skill.boundary.canonicalize().map_err(|e| e.to_string())?;
    if root != skill.package_root || !root.starts_with(&boundary) {
        return Err("the skill package moved outside its frozen location".into());
    }
    let file = root
        .join(relative)
        .canonicalize()
        .map_err(|e| e.to_string())?;
    if !file.starts_with(&root) || !file.is_file() {
        return Err("the skill resource must be a regular file inside its package".into());
    }
    Ok(file)
}
