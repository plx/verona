//! Activate a frozen skill and resolve relative bundle paths under its physical package (#236).
//! Write and parse `skill://NAME/relative/path` references (#775).

use crate::{
    scope::ManualReferences,
    skill::{SkillName, SkillNameError},
    snapshot::{Available, Inclusion, ManualError, Snapshot},
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io,
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use verona_config::boundary::{Located, PathBoundary};
use verona_model::id::ObjectRef;
use verona_tools::{
    context::ToolContext,
    meta::ToolMeta,
    result::{ToolError, ToolResult},
    tool::Tool,
};
use verona_types::{BuiltinTool, resource::ResourceName};

/// The scheme of a reference to a file bundled with a skill.
const RESOURCE_SCHEME: &str = "skill://";

/// A `skill://` reference that does not name a skill and a relative path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ResourceUriError {
    /// Nothing follows the skill name.
    #[error("expected skill://NAME/relative/path")]
    Shape,
    /// The text before the first `/` is not a skill name.
    #[error(transparent)]
    Name(#[from] SkillNameError),
}

/// Writes the reference to a file bundled with `skill`:
/// `skill://NAME/relative/path`. [`parse_resource_uri`] reads it back.
///
/// ```
/// use verona_skills::{load::{parse_resource_uri, resource_uri}, skill::SkillName};
///
/// let guide: SkillName = "guide".parse()?;
/// let uri = resource_uri(&guide, "references/data.txt");
/// assert_eq!(uri, "skill://guide/references/data.txt");
/// assert_eq!(parse_resource_uri(&uri), Ok(Some((guide, "references/data.txt"))));
/// # Ok::<(), verona_skills::skill::SkillNameError>(())
/// ```
#[must_use]
pub fn resource_uri(skill: &SkillName, relative: &str) -> String {
    format!("{RESOURCE_SCHEME}{skill}/{relative}")
}

/// Reads a `skill://NAME/relative/path` reference into the skill's name and
/// the path after the name's `/`. The name is parsed as a [`SkillName`], so
/// it is normalized like any other name from the model. The relative path is
/// returned as written; [`resolve_resource`] checks it.
///
/// Returns `Ok(None)` when `text` does not start with `skill://`, so the
/// caller can treat it as an ordinary path.
///
/// # Errors
/// Returns [`ResourceUriError::Shape`] when no `/` follows the name, and
/// [`ResourceUriError::Name`] when the name is invalid.
pub fn parse_resource_uri(text: &str) -> Result<Option<(SkillName, &str)>, ResourceUriError> {
    let Some(reference) = text.strip_prefix(RESOURCE_SCHEME) else {
        return Ok(None);
    };
    let (name, relative) = reference.split_once('/').ok_or(ResourceUriError::Shape)?;
    Ok(Some((SkillName::new(name)?, relative)))
}

/// An activation receipt. The engine appends the referenced manual as a region capability.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Activation {
    /// Exact frozen name.
    pub name: SkillName,
    /// Immutable manual selected by the catalog.
    pub manual_ref: ObjectRef,
    /// Package directory for bundled scripts run through the normal shell tool.
    pub package_root: PathBuf,
}

/// Metadata-only dispatcher. Actual activation is committed with the tool result by the engine.
#[derive(Debug)]
pub struct LoadSkill {
    catalog: Arc<Snapshot>,
    manuals: BTreeMap<ResourceName, Arc<ManualReferences>>,
}

impl LoadSkill {
    /// Bind the dispatcher to this epoch's immutable catalog.
    #[must_use]
    pub fn new(catalog: Arc<Snapshot>) -> Self {
        Self {
            catalog,
            manuals: BTreeMap::new(),
        }
    }

    /// Add only the manual aliases selected and checked by the host.
    #[must_use]
    pub fn with_manuals(mut self, manuals: BTreeMap<ResourceName, Arc<ManualReferences>>) -> Self {
        self.manuals = manuals;
        self
    }

    /// Installed Agent Skills remain in a separate namespace.
    #[must_use]
    pub fn catalog(&self) -> &Snapshot {
        &self.catalog
    }

    /// Resolve a manual request using the installed names. The ordinary
    /// skill argument has its own activation and permission path.
    ///
    /// # Errors
    ///
    /// Refuses mixed arguments, unknown aliases and missing sections.
    pub fn manual(&self, args: &Value) -> Result<Option<&[ObjectRef]>, ManualError> {
        if args.get("manual").is_none() && args.get("section").is_none() {
            return Ok(None);
        }
        let args = args.as_object().ok_or(ManualError::Missing)?;
        if args
            .keys()
            .any(|key| !matches!(key.as_str(), "manual" | "section"))
        {
            return Err(ManualError::Missing);
        }
        let name = |value: &Value| {
            ResourceName::new(value.as_str().ok_or(ManualError::Missing)?)
                .map_err(ManualError::Name)
        };
        let alias = name(args.get("manual").ok_or(ManualError::Missing)?)?;
        let section = args.get("section").map(name).transpose()?;
        let manual = self.manuals.get(&alias).ok_or(ManualError::Missing)?;
        manual.select(section.as_ref()).map(Some)
    }
}

impl Snapshot {
    /// Highest-precedence available package, including a name omitted from the metadata budget.
    #[must_use]
    pub fn package(&self, name: &SkillName) -> Option<&Available> {
        self.available
            .iter()
            .find(|s| s.name == *name && s.inclusion != Inclusion::Shadowed)
    }
}

#[async_trait]
impl Tool for LoadSkill {
    fn name(&self) -> &'static str {
        BuiltinTool::LoadSkill.name()
    }
    fn description(&self) -> &'static str {
        if !self.manuals.is_empty() {
            if self.catalog.available.is_empty() {
                return "Consult a static manual by alias, optionally selecting one section. No permission is granted.";
            }
            return "Load an installed skill by name, or consult a static manual by alias with an optional section. Plain manuals grant no permission.";
        }
        "Load a named installed skill's frozen instructions into the current context. Read a bundled file with the read tool using skill://NAME/relative/path. Run bundled scripts through the ordinary shell tool with the returned package directory and normal permissions."
    }
    fn input_schema(&self) -> Value {
        if !self.manuals.is_empty() {
            let name = json!({"type":"string","minLength":1});
            let mut schema = json!({
                "type":"object", "additionalProperties":false,
                "properties":{"manual":name,"section":name},
                "required":["manual"]
            });
            if !self.catalog.available.is_empty() {
                schema["properties"]["name"] = name;
                if let Some(object) = schema.as_object_mut() {
                    object.remove("required");
                }
                schema["oneOf"] = json!([
                    {"required":["manual"],"not":{"required":["name"]}},
                    {"required":["name"],"not":{"required":["section"]}}
                ]);
            }
            return schema;
        }
        json!({"type":"object","properties":{"name":{"type":"string","minLength":1}},"required":["name"],"additionalProperties":false})
    }
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only()
    }
    async fn call(&self, _: &ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        if self
            .manual(&args)
            .map_err(|cause| ToolError::failed_with_cause("Manual or section unavailable.", cause))?
            .is_some()
        {
            return Ok(ToolResult::text(
                "Selected static guidance for the current context.",
            ));
        }
        let name = args["name"]
            .as_str()
            .ok_or_else(|| ToolError::failed("expected a skill name"))?;
        let name = SkillName::new(name)
            .map_err(|error| ToolError::invalid_arguments(error.to_string()))?;
        let skill = self.catalog.package(&name).ok_or_else(|| {
            ToolError::failed(format!(
                "unknown skill {:?} in the frozen catalog",
                name.as_str()
            ))
        })?;
        let receipt = Activation {
            name: skill.name.clone(),
            manual_ref: skill.manual_ref,
            package_root: skill.package_root.clone(),
        };
        let message = format!(
            "Loaded skill {name}. Read bundled files with {}. \
             The package directory for shell commands is {}.",
            resource_uri(&name, "relative/path"),
            skill.package_root.display()
        );
        let data = serde_json::to_value(receipt).map_err(|e| ToolError::failed(e.to_string()))?;
        Ok(ToolResult::text(message).with_structured(data))
    }
}

/// Why a skill's bundled file could not be resolved. The model reads the
/// message, so its text is part of the tool's behavior.
#[derive(Debug, thiserror::Error)]
pub enum ResourceError {
    /// The path is empty or absolute, starts with `.` or has a `..` component.
    #[error("skill resources require a relative filename without parent components")]
    Relative,
    /// The package, its boundary or the file is missing or cannot be read.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The package's directory is no longer the one in the frozen catalog.
    #[error("the skill package moved outside its frozen location")]
    Moved,
    /// The path leads to a directory or out of the package.
    #[error("the skill resource must be a regular file inside its package")]
    NotInside,
}

/// Resolve a skill-relative filename to a canonical regular file inside its frozen
/// physical package and discovery boundary. The normal read tool still applies its
/// own path, permission, resource and format limits to the resolved file.
///
/// # Errors
/// Rejects invalid paths, missing files and links that leave the package.
pub fn resolve_resource(skill: &Available, relative: &Path) -> Result<PathBuf, ResourceError> {
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(ResourceError::Relative);
    }
    let package = PathBoundary::resolve(&skill.package_root)?;
    let boundary = PathBoundary::resolve(&skill.boundary)?;
    let location = boundary.locate(package.path().as_path())?;
    if package.path().as_path() != skill.package_root || !matches!(location, Located::Inside(_)) {
        return Err(ResourceError::Moved);
    }
    let file = package.path().as_path().join(relative);
    match package.locate(&file)? {
        Located::Inside(file) if file.as_path().is_file() => Ok(file.into_path_buf()),
        Located::Inside(_) | Located::Outside(_) => Err(ResourceError::NotInside),
        Located::Missing(err) => Err(err.into()),
    }
}
