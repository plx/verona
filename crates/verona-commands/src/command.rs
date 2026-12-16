//! Parse native command definitions and render their versioned scope templates (#180).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::sync::Arc;
use thiserror::Error;
use verona_prompt::{
    registry::TemplateRegistry,
    template::{TemplateDigest, TemplateError, TemplateOrigin, TemplateRef},
};
use verona_roles::role::RoleId;
use verona_tools::{schema::SchemaError, validate::CompiledSchema};

/// YAML metadata for a native command. Its filename supplies the command name.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Metadata {
    /// One-line description shown when selecting a command.
    pub description: String,
    /// Optional human-readable hint for positional arguments.
    pub argument_hint: Option<String>,
    /// Capabilities the scope should load.
    #[serde(default)]
    pub capabilities: Vec<String>,
    /// Tools the scope requests permission to use.
    #[serde(default)]
    pub tool_grants: Vec<String>,
    /// Model role to request in the scope.
    pub role: Option<RoleId>,
    /// Optional result contract as JSON Schema in YAML notation.
    pub result_contract: Option<Value>,
}

/// A validated command and its registered goal template.
#[derive(Debug, Clone)]
pub struct Command {
    name: String,
    source: Arc<str>,
    metadata: Metadata,
    reference: TemplateRef,
    body: Body,
}

#[derive(Debug, Clone)]
enum Body {
    Native(TemplateRegistry),
    Claude(crate::claude::Arguments),
}

/// The values for constructing a scope, including the complete definition's identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedCommand {
    /// Goal and success criteria after substituting the caller's arguments.
    pub goal: String,
    /// Digest of the exact command source, including its frontmatter.
    pub template: TemplateRef,
    /// Capabilities to load when entering this scope.
    pub capabilities: Vec<String>,
    /// Tool grants requested by the author for the scope.
    pub tool_grants: Vec<String>,
    /// Model role selected by the command.
    pub role: Option<RoleId>,
    /// Contract used to validate the scope result.
    pub result_contract: Option<Value>,
}

/// A malformed definition or a goal that could not be rendered.
#[derive(Debug, Error)]
pub enum CommandError {
    /// A definition lacks an unambiguous name.
    #[error("expected a non-empty command filename without whitespace or path separators")]
    Name,
    /// The definition lacks an opening or closing YAML delimiter.
    #[error("expected {0} YAML frontmatter delimiter on its own line")]
    Delimiter(&'static str),
    /// The frontmatter does not match the command format.
    #[error("invalid command frontmatter: {0}")]
    Yaml(#[source] Box<serde_saphyr::Error>),
    /// A required value is blank.
    #[error("command {0} must contain non-whitespace text")]
    Empty(&'static str),
    /// A declared result schema is invalid.
    #[error("invalid command result contract: {0}")]
    Contract(#[from] SchemaError),
    /// A template or render argument is invalid.
    #[error(transparent)]
    Template(#[from] TemplateError),
}

pub(crate) fn definition_name(path: &Path) -> Result<&str, CommandError> {
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or(CommandError::Name)?;
    if name.is_empty() || name.contains(['/', '\\']) || name.chars().any(char::is_whitespace) {
        return Err(CommandError::Name);
    }
    Ok(name)
}

pub(crate) fn frontmatter(source: &str) -> Result<(&str, &str), CommandError> {
    let text = source.strip_prefix('\u{feff}').unwrap_or(source);
    let mut lines = text.split_inclusive('\n');
    let first = lines.next().ok_or(CommandError::Delimiter("opening"))?;
    if first.trim_end() != "---" {
        return Err(CommandError::Delimiter("opening"));
    }
    let mut offset = first.len();
    for line in lines {
        if line.trim_end() == "---" {
            return Ok((&text[first.len()..offset], &text[offset + line.len()..]));
        }
        offset += line.len();
    }
    Err(CommandError::Delimiter("closing"))
}

impl Command {
    /// Parses a Markdown file with YAML frontmatter and a `MiniJinja` goal body.
    /// The body has access to the positional argument list as `args`.
    ///
    /// # Errors
    ///
    /// Reports the field, schema, or template that fails validation.
    pub fn parse(path: &Path, source: &str) -> Result<Self, CommandError> {
        let name = definition_name(path)?;
        let (header, body) = frontmatter(source)?;
        let metadata: Metadata =
            serde_saphyr::from_str(header).map_err(|e| CommandError::Yaml(Box::new(e)))?;
        if metadata.description.trim().is_empty() {
            return Err(CommandError::Empty("description"));
        }
        if body.trim().is_empty() {
            return Err(CommandError::Empty("goal"));
        }
        for (field, values) in [
            ("capabilities", &metadata.capabilities),
            ("tool_grants", &metadata.tool_grants),
        ] {
            if values.iter().any(|v| v.trim().is_empty()) {
                return Err(CommandError::Empty(field));
            }
        }
        if let Some(schema) = &metadata.result_contract {
            CompiledSchema::compile(schema)?;
        }
        let reference = TemplateRef {
            id: format!("commands/{name}.md"),
            digest: TemplateDigest::of(source),
        };
        let mut templates = TemplateRegistry::new();
        templates.insert(
            &reference.id,
            body,
            TemplateOrigin::Override {
                path: path.to_owned(),
            },
        )?;
        Ok(Self {
            name: name.to_owned(),
            source: source.into(),
            metadata,
            reference,
            body: Body::Native(templates),
        })
    }

    pub(crate) fn imported(
        name: String,
        source: &str,
        metadata: Metadata,
        reference: TemplateRef,
        arguments: crate::claude::Arguments,
    ) -> Self {
        Self {
            name,
            source: source.into(),
            metadata,
            reference,
            body: Body::Claude(arguments),
        }
    }

    /// Complete, original definition bytes as UTF-8, including its frontmatter.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Name used after the leading slash.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Declared metadata for listing or inspecting the command.
    #[must_use]
    pub const fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    /// Renders the body once with ordered arguments and returns the scope inputs.
    ///
    /// # Errors
    ///
    /// An unavailable argument, a template error or an empty rendered goal.
    pub fn render(&self, args: &[String]) -> Result<RenderedCommand, CommandError> {
        match &self.body {
            Body::Native(_) => self.render_with_input(args, ""),
            Body::Claude(_) => self.render_with_input(args, &args.join(" ")),
        }
    }

    /// Renders with the original argument line as typed. Claude-style
    /// `$ARGUMENTS` retains its quoting and spacing, while positional
    /// placeholders use the caller's already-tokenized arguments.
    ///
    /// # Errors
    ///
    /// Returns the same validation and template errors as [`Self::render`].
    pub fn render_with_input(
        &self,
        args: &[String],
        input: &str,
    ) -> Result<RenderedCommand, CommandError> {
        #[derive(Serialize)]
        struct Arguments<'a> {
            args: &'a [String],
        }
        let goal = match &self.body {
            Body::Native(templates) => {
                templates
                    .render(&self.reference.id, &Arguments { args })?
                    .text
            }
            Body::Claude(body) => body.render(args, input),
        };
        if goal.trim().is_empty() {
            return Err(CommandError::Empty("rendered goal"));
        }
        Ok(RenderedCommand {
            goal,
            template: self.reference.clone(),
            capabilities: self.metadata.capabilities.clone(),
            tool_grants: self.metadata.tool_grants.clone(),
            role: self.metadata.role.clone(),
            result_contract: self.metadata.result_contract.clone(),
        })
    }
}
