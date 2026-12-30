//! Import Claude Code command files and subagent profiles into Verona definitions (#238, #1234, #1275, #1276, #1328, #1371, #1383).

mod arguments;
mod discovery;
mod tools;
pub(crate) use arguments::Arguments;
pub use discovery::{Report, Warning, discover_agents, discover_commands};

use crate::{
    agent::{self, Agent, AgentModel, AgentName, ModelPin},
    command::{self, Command, CommandName, definition_name},
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path},
};
use thiserror::Error;
use verona_types::FrontMatter;

/// Host information for resolving tool complements, MCP server selections and model names.
/// Populate this with every tool that a child session can have and the models
/// that short names stand for.
#[derive(Debug, Default)]
pub struct Sources {
    /// The Verona tools that the host registers. A deny-list without an
    /// allow-list allows these and [`Self::engine_tools`], except the denied ones.
    pub tools: BTreeSet<String>,
    /// The tools that the engine adds itself. Claude Code has names only for
    /// some of them, such as `Agent` and `Skill`, so a deny-list can also use
    /// the Verona names of these tools (#1328).
    pub engine_tools: BTreeSet<String>,
    /// The models that this host resolves short names to, such as `sonnet`.
    /// [`agent()`] looks here first. A name that is not here can still be a full
    /// Claude model ID or `inherit`. Any other name refuses the profile.
    pub models: BTreeMap<String, ModelPin>,
}

/// A command or profile and fields that could only be partially imported.
#[derive(Debug)]
pub struct Imported<T> {
    /// Ordinary Verona definition, ready to render or delegate.
    pub value: T,
    /// Unsupported field names and semantic differences in deterministic order.
    pub warnings: BTreeSet<String>,
}

/// Invalid metadata or a restriction that could not be represented.
#[derive(Debug, Error)]
pub enum ClaudeImportError {
    /// Invalid filename, delimiters, or empty required text.
    #[error(transparent)]
    Format(#[from] command::CommandError),
    /// Frontmatter was not a YAML mapping.
    #[error("invalid Claude frontmatter")]
    Yaml(#[source] Box<serde_saphyr::Error>),
    /// A field had the wrong type, an empty required value, or malformed content.
    #[error("invalid Claude definition field {0}")]
    Field(&'static str),
    /// Loading the file would silently drop these requested runtime
    /// restrictions. They are fixed names, never text from the file.
    #[error("cannot import Claude definition with unsupported {}", .0.join(", "))]
    Unsupported(Vec<&'static str>),
    /// The selected model is not one that the host can resolve.
    #[error("cannot import Claude definition with unsupported model {0}")]
    Model(String),
    /// The deny list names a tool that Verona cannot map, or only some uses of
    /// `Skill` or `ToolSearch`.
    #[error("cannot import Claude definition with unsupported disallowedTools: {0}")]
    DeniedTool(String),
    /// An unrecognized field could be one that limits the command or agent.
    /// Loading the file without it could drop a restriction that its author
    /// intended.
    #[error("unrecognized field {field} could be a misspelled {limit}")]
    Misspelled {
        /// The field as the file spells it.
        field: String,
        /// The closest limit, for a caller that cannot show `field`.
        limit: &'static str,
    },
}

type Header = BTreeMap<String, Value>;

fn header(source: &str) -> Result<(Header, &str), ClaudeImportError> {
    let file = FrontMatter::split(source).map_err(command::CommandError::from)?;
    // Claude Code does not require front matter.
    let yaml = file.yaml().unwrap_or_default();
    let body = file.body();
    if body.trim().is_empty() {
        return Err(command::CommandError::Empty("body").into());
    }
    if yaml.trim().is_empty() {
        Ok((Header::new(), body))
    } else {
        Ok((
            serde_saphyr::from_str(yaml).map_err(|e| ClaudeImportError::Yaml(Box::new(e)))?,
            body,
        ))
    }
}

fn string(fields: &mut Header, key: &'static str) -> Result<Option<String>, ClaudeImportError> {
    fields
        .remove(key)
        .map(|v| match v {
            Value::String(s) if !s.trim().is_empty() => Ok(s),
            _ => Err(ClaudeImportError::Field(key)),
        })
        .transpose()
}

fn list(fields: &mut Header, key: &'static str) -> Result<Option<Vec<String>>, ClaudeImportError> {
    fields
        .remove(key)
        .map(|v| match v {
            Value::String(s) => Ok(vec![s]),
            Value::Array(items) => items
                .into_iter()
                .map(|v| match v {
                    Value::String(s) => Ok(s),
                    _ => Err(ClaudeImportError::Field(key)),
                })
                .collect(),
            _ => Err(ClaudeImportError::Field(key)),
        })
        .transpose()
}

/// Names the fields left in `fields`, which only warn. Refuses a file with one
/// of the `limits`, or with a field that could be a misspelled one. A limit
/// that the importer applies belongs in `limits` too. Remove it from `fields`
/// first.
fn unsupported(
    fields: &Header,
    limits: &[&'static str],
) -> Result<BTreeSet<String>, ClaudeImportError> {
    let restrictions = limits
        .iter()
        .filter(|field| fields.contains_key(**field))
        .copied()
        .collect::<Vec<_>>();
    if !restrictions.is_empty() {
        return Err(ClaudeImportError::Unsupported(restrictions));
    }
    let misspelled = fields
        .keys()
        .find_map(|field| Some((field, tools::misspelled_limit(field, limits)?)));
    if let Some((field, limit)) = misspelled {
        return Err(ClaudeImportError::Misspelled {
            field: field.clone(),
            limit,
        });
    }
    Ok(fields.keys().cloned().collect())
}

#[expect(
    clippy::map_err_ignore,
    reason = "the name's error only states the rule for a name, as Name does"
)]
fn command_name(relative: &Path) -> Result<CommandName, ClaudeImportError> {
    let mut parts = Vec::new();
    for component in relative.parent().into_iter().flat_map(Path::components) {
        let Component::Normal(s) = component else {
            return Err(command::CommandError::Name.into());
        };
        let s = s.to_str().ok_or(command::CommandError::Name)?;
        if s.contains([':', '\\']) || s.chars().any(char::is_whitespace) {
            return Err(command::CommandError::Name.into());
        }
        parts.push(s);
    }
    let leaf: CommandName = definition_name(relative)?;
    if leaf.as_str().contains(':') {
        return Err(command::CommandError::Name.into());
    }
    parts.push(leaf.as_str());
    CommandName::new(parts.join(":")).map_err(|_| command::CommandError::Name.into())
}

/// Reads a file relative to a Claude `commands/` directory. Subdirectories
/// form colon-separated namespaces. Imported Markdown uses Claude argument
/// substitutions and preserves literal template syntax.
///
/// # Errors
///
/// Reports malformed metadata, restrictions unavailable to a Verona command,
/// or an unrecognized field that could be a misspelled one of those.
pub fn command(
    relative: &Path,
    source: &str,
    sources: &Sources,
) -> Result<Imported<Command>, ClaudeImportError> {
    let name = command_name(relative)?;
    let (mut fields, body) = header(source)?;
    let description = string(&mut fields, "description")?.unwrap_or_else(|| {
        body.lines()
            .map(str::trim)
            .find(|s| !s.is_empty())
            .unwrap_or_default()
            .to_owned()
    });
    let hint = string(&mut fields, "argument-hint")?;
    let names: Vec<String> = list(&mut fields, "arguments")?
        .unwrap_or_default()
        .iter()
        .flat_map(|s| s.split_whitespace().map(str::to_owned))
        .collect();
    if names.iter().any(|s| {
        !s.as_bytes()
            .first()
            .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
            || !s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            || s == "ARGUMENTS"
    }) || names.iter().collect::<BTreeSet<_>>().len() != names.len()
    {
        return Err(ClaudeImportError::Field("arguments"));
    }
    let allow = list(&mut fields, "allowed-tools")?.unwrap_or_default();
    let mut warnings = unsupported(
        &fields,
        &[
            "disallowed-tools",
            "context",
            "agent",
            "hooks",
            "user-invocable",
            "paths",
        ],
    )?;
    let grants = tools::names("allowed-tools", &allow, sources, &mut warnings)?;
    if body.contains("!`")
        || body
            .lines()
            .any(|line| line.trim_start().starts_with("```!"))
    {
        return Err(ClaudeImportError::Unsupported(vec![
            "dynamic shell injection",
        ]));
    }
    if body.contains("${CLAUDE_") {
        warnings.insert("Claude runtime variables remain literal".into());
    }
    let reference = command::definition_ref(format!("claude/commands/{name}.md"), source)?;
    let metadata = command::Metadata {
        description,
        argument_hint: hint,
        capabilities: Vec::new(),
        tool_grants: grants.into_iter().collect(),
        role: None,
        result_contract: None,
    };
    Ok(Imported {
        value: Command::imported(
            name,
            source,
            metadata,
            reference,
            Arguments {
                body: body.to_owned(),
                names,
            },
        ),
        warnings,
    })
}

/// Reads a Claude subagent profile. The declared name selects the profile.
/// Explicit allow/deny lists become a frozen, exact Verona tool ceiling.
/// `model: inherit` becomes [`AgentModel::Parent`].
///
/// # Errors
///
/// Reports missing required fields, unresolvable model names, an unrepresentable restriction,
/// or an unrecognized field that could be a misspelled restriction, `tools` or
/// `disallowedTools`.
pub fn agent(
    path: &Path,
    source: &str,
    sources: &Sources,
) -> Result<Imported<Agent>, ClaudeImportError> {
    // The file's stem names the template; it follows the agent name rule.
    let filename: AgentName = definition_name(path)?;
    let (mut fields, body) = header(source)?;
    let name = string(&mut fields, "name")?.ok_or(ClaudeImportError::Field("name"))?;
    // Claude's own rule for a declared name is stricter than AgentName's.
    if !name
        .bytes()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        return Err(ClaudeImportError::Field("name"));
    }
    #[expect(
        clippy::map_err_ignore,
        reason = "the name was checked against a stricter rule above, so this cannot fail"
    )]
    let name = AgentName::new(name).map_err(|_| ClaudeImportError::Field("name"))?;
    let description =
        string(&mut fields, "description")?.ok_or(ClaudeImportError::Field("description"))?;
    let model = string(&mut fields, "model")?;
    let allow = list(&mut fields, "tools")?;
    let deny = list(&mut fields, "disallowedTools")?;
    let mut warnings = unsupported(
        &fields,
        &[
            "tools",
            "disallowedTools",
            "permissionMode",
            "isolation",
            "hooks",
            "maxTurns",
            "mcpServers",
            "skills",
        ],
    )?;
    // A file without the field leaves the choice to the role's preferences,
    // and Claude Code treats it as `inherit`.
    // https://code.claude.com/docs/en/sub-agents#choose-a-model
    let model = match model {
        None => None,
        Some(key) => Some(match sources.models.get(&key) {
            Some(pin) => AgentModel::Pin(pin.clone()),
            None if key == "inherit" => AgentModel::Parent,
            None if key.starts_with("claude-") => AgentModel::Pin(ModelPin {
                provider: "anthropic".into(),
                model: key.into(),
            }),
            None => return Err(ClaudeImportError::Model(key)),
        }),
    };
    let mut allowed = allow
        .map(|r| tools::names("tools", &r, sources, &mut warnings))
        .transpose()?;
    let denied = deny
        .map(|r| tools::names("disallowedTools", &r, sources, &mut warnings))
        .transpose()?;
    if let Some(denied) = &denied {
        allowed
            .get_or_insert_with(|| &sources.tools | &sources.engine_tools)
            .retain(|t| !denied.contains(t));
    }
    Ok(Imported {
        value: Agent {
            name,
            metadata: agent::Metadata {
                description,
                role: "child".into(),
                model,
                inherit_overrides: true,
                tools: allowed,
            },
            denied_tools: denied.unwrap_or_default(),
            prompt: body.to_owned(),
            reference: command::definition_ref(format!("claude/agents/{filename}.md"), source)?,
        },
        warnings,
    })
}
