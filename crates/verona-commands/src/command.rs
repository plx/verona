//! Parse native command definitions and render their versioned scope templates (#180),
//! and the validated command name (#775).

pub mod typed;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use thiserror::Error;
use verona_prompt::{
    registry::TemplateRegistry,
    template::{TemplateDigest, TemplateError, TemplateId, TemplateOrigin, TemplateRef},
};
use verona_tools::{schema::SchemaError, validate::CompiledSchema};
use verona_types::{FrontMatter, RoleId, UnclosedFrontMatter};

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

/// Whether `name` follows the rule that command and agent names share: not
/// empty, and no `/`, `\`, whitespace or control characters.
pub(crate) fn is_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(['/', '\\'])
        && !name.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// Text that is not a [`CommandName`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error(
    "use a command name that is not empty and has no '/', '\\', whitespace or control characters"
)]
pub struct CommandNameError;

verona_types::validated_string! {
    /// The name a slash command is invoked by, without the leading `/`: not
    /// empty, and no `/`, `\`, whitespace or control characters.
    ///
    /// Every source of commands produces one. A native file's stem is one, a
    /// Claude-compatible file joins its subdirectories with `:`, and an MCP
    /// prompt is `mcp__{server}__{prompt}`. Each source adds its own rules on
    /// top of this one.
    ///
    /// ```
    /// use verona_commands::command::CommandName;
    ///
    /// let name: CommandName = "review".parse()?;
    /// assert_eq!(name.as_str(), "review");
    /// assert_eq!(CommandName::from_typed("/review")?, name);
    /// assert!("two words".parse::<CommandName>().is_err());
    /// assert!(CommandName::from_typed("//review").is_err());
    /// # Ok::<(), verona_commands::command::CommandNameError>(())
    /// ```
    pub struct CommandName(String);
    error = CommandNameError;
    validate = |name: &str| if is_name(name) { Ok(()) } else { Err(CommandNameError) };
}

impl CommandName {
    /// Parses a command name as a user typed it, with or without one leading
    /// `/`.
    ///
    /// # Errors
    ///
    /// Returns [`CommandNameError`] if the text without that slash is not a
    /// command name.
    pub fn from_typed(typed: &str) -> Result<Self, CommandNameError> {
        Self::new(without_slash(typed))
    }

    /// The built-in `help`. No check can fail: the name is four lowercase
    /// letters.
    pub(crate) fn help() -> Self {
        Self("help".to_owned())
    }
}

/// Strips one leading `/` from a command name as a user typed it. This is the
/// only place the slash is removed: a second `/` stays, and the name is then
/// not a [`CommandName`].
#[must_use]
pub fn without_slash(typed: &str) -> &str {
    typed.strip_prefix('/').unwrap_or(typed)
}

/// A validated command and its registered goal template.
#[derive(Debug, Clone)]
pub struct Command {
    name: CommandName,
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
    #[error(
        "expected a non-empty command filename without whitespace, control characters or path separators"
    )]
    Name,
    /// The definition lacks an opening or closing YAML delimiter.
    #[error("expected {0} YAML frontmatter delimiter on its own line")]
    Delimiter(&'static str),
    /// The frontmatter does not match the command format.
    #[error("invalid command frontmatter")]
    Yaml(#[source] Box<serde_saphyr::Error>),
    /// A required value is blank.
    #[error("command {0} must contain non-whitespace text")]
    Empty(&'static str),
    /// A declared result schema is invalid.
    #[error("invalid command result contract")]
    Contract(#[from] SchemaError),
    /// A template or render argument is invalid.
    #[error(transparent)]
    Template(#[from] TemplateError),
}

impl From<UnclosedFrontMatter> for CommandError {
    fn from(UnclosedFrontMatter: UnclosedFrontMatter) -> Self {
        Self::Delimiter("closing")
    }
}

/// Parses a definition file's stem as a name: a [`CommandName`] for a
/// command, an [`AgentName`](crate::agent::AgentName) for an agent.
#[expect(
    clippy::map_err_ignore,
    reason = "the name's error only states the rule for a name, as Name does"
)]
pub(crate) fn definition_name<N: FromStr>(path: &Path) -> Result<N, CommandError> {
    path.file_stem()
        .and_then(|s| s.to_str())
        .ok_or(CommandError::Name)?
        .parse()
        .map_err(|_| CommandError::Name)
}

/// File-backed commands and agents record the complete definition, including
/// front matter, even when the registry only renders the Markdown body.
pub(crate) fn definition_ref(id: String, source: &str) -> Result<TemplateRef, CommandError> {
    Ok(TemplateRef {
        id: TemplateId::new(id)?,
        digest: TemplateDigest::of(source),
    })
}

/// The YAML and body of a definition that must have front matter.
pub(crate) fn frontmatter(source: &str) -> Result<(&str, &str), CommandError> {
    let file = FrontMatter::split(source)?;
    let yaml = file.yaml().ok_or(CommandError::Delimiter("opening"))?;
    Ok((yaml, file.body()))
}

impl Command {
    /// Parses a Markdown file with YAML frontmatter and a `MiniJinja` goal body.
    /// The body has access to the positional argument list as `args`.
    ///
    /// # Errors
    ///
    /// Reports the field, schema, or template that fails validation.
    pub fn parse(path: &Path, source: &str) -> Result<Self, CommandError> {
        let name: CommandName = definition_name(path)?;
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
        let reference = definition_ref(format!("commands/{name}.md"), source)?;
        let mut templates = TemplateRegistry::new();
        templates.insert_id(
            reference.id.clone(),
            body,
            TemplateOrigin::Override {
                path: path.to_owned(),
            },
        )?;
        Ok(Self {
            name,
            source: source.into(),
            metadata,
            reference,
            body: Body::Native(templates),
        })
    }

    pub(crate) fn imported(
        name: CommandName,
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
    pub const fn name(&self) -> &CommandName {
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
                    .render(self.reference.id.as_str(), &Arguments { args })?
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
