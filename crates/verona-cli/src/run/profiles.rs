//! Resolve native and compatibility child profiles for the headless host (#238, #1071, #1234, #1275, #1276, #1328, #1370, #1371, #1372).

use super::DiscoveryFailure;
use crate::settings::{ProjectFiles, providers::BuiltinProvider};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
use verona_catalog::model::Catalog;
use verona_commands::{
    agent::{Agent, AgentError, ModelPin},
    claude::{self, ClaudeImportError, Sources},
    command::CommandError,
    discover::{self, Cause, LocatedAgent, Origin, Problem},
};
use verona_config::paths::StorageLayout;
use verona_core::api::Engine;
use verona_instructions::{DiscoverError, SearchPlan};
use verona_tools::registry::ToolRegistry;
use verona_types::AbsolutePath;

#[cfg(test)]
mod tests;

#[derive(verona_log::Loggable)]
enum ProfileSource {
    Native,
    Claude,
}

#[derive(verona_log::Loggable)]
enum Field {
    File,
    Name,
    Frontmatter,
    Description,
    Role,
    Prompt,
    Model,
    Tools,
    DisallowedTools,
    PermissionMode,
    Isolation,
    Hooks,
    MaxTurns,
    McpServers,
    Skills,
    Restrictions,
    AutoCompactWindow,
    Background,
    Color,
    Effort,
    Experimental,
    InitialPrompt,
    Memory,
    OmitClaudeMd,
    Unrecognized(String),
    Other,
}

// How the importer starts a warning about an entry of `tools`. The rest quotes
// the entry. Any other warning is only the name of a field.
const UNKNOWN_TOOL: &str = "tools: unknown tool ";
const QUALIFIED_TOOL: &str = "tools: skipped qualified ";

impl Field {
    // Select a fixed label at the boundary. Never keep the input as a fallback.
    fn classify(value: &str) -> Self {
        match value {
            "name" => Self::Name,
            "description" => Self::Description,
            "role" => Self::Role,
            "prompt" | "body" => Self::Prompt,
            "model" | "model pin" => Self::Model,
            "tools" | "tool name" => Self::Tools,
            "disallowedTools" => Self::DisallowedTools,
            _ => Self::Other,
        }
    }

    // The limit that a misspelled agent field is closest to.
    fn limit(name: &'static str) -> Self {
        match name {
            "permissionMode" => Self::PermissionMode,
            "isolation" => Self::Isolation,
            "hooks" => Self::Hooks,
            "maxTurns" => Self::MaxTurns,
            "mcpServers" => Self::McpServers,
            "skills" => Self::Skills,
            _ => Self::classify(name),
        }
    }

    // A partial agent import reports only skipped tool allowances and
    // YAML keys that Verona does not use. A model rejection always fails the
    // import. The log names a key that Claude Code documents. Any other key
    // could be any text, so it is a private field.
    // https://code.claude.com/docs/en/sub-agents#frontmatter-reference
    fn partial(message: String) -> Self {
        match message.as_str() {
            "autoCompactWindow" => Self::AutoCompactWindow,
            "background" => Self::Background,
            "color" => Self::Color,
            "effort" => Self::Effort,
            "experimental" => Self::Experimental,
            "initialPrompt" => Self::InitialPrompt,
            "memory" => Self::Memory,
            "omitClaudeMd" => Self::OmitClaudeMd,
            text if text.starts_with(UNKNOWN_TOOL) || text.starts_with(QUALIFIED_TOOL) => {
                Self::Tools
            }
            _ => Self::Unrecognized(message),
        }
    }

    fn format(error: &CommandError) -> Self {
        match error {
            CommandError::Name => Self::Name,
            CommandError::Delimiter(_) | CommandError::Yaml(_) => Self::Frontmatter,
            CommandError::Empty(field) => Self::classify(field),
            CommandError::Contract(_) | CommandError::Template(_) => Self::Other,
        }
    }
}

fn rejection(cause: &Cause) -> (Field, DiscoveryFailure) {
    let field = match cause {
        Cause::Io(error) => return (Field::File, DiscoveryFailure::Read(error.kind())),
        Cause::Outside => return (Field::File, DiscoveryFailure::OutsideBoundary),
        Cause::NotFile => return (Field::File, DiscoveryFailure::NotFile),
        Cause::LinkedDirectory | Cause::TooDeep | Cause::TooMany => {
            return (Field::File, DiscoveryFailure::NotSearched);
        }
        Cause::Definition(error)
        | Cause::Agent(AgentError::Format(error))
        | Cause::Claude(ClaudeImportError::Format(error)) => Field::format(error),
        Cause::Agent(AgentError::Yaml(_)) | Cause::Claude(ClaudeImportError::Yaml(_)) => {
            Field::Frontmatter
        }
        Cause::Agent(AgentError::Empty(field)) | Cause::Claude(ClaudeImportError::Field(field)) => {
            Field::classify(field)
        }
        Cause::Claude(ClaudeImportError::Unsupported(_)) => {
            return (Field::Restrictions, DiscoveryFailure::Unsupported);
        }
        Cause::Claude(ClaudeImportError::Model(_)) => {
            return (Field::Model, DiscoveryFailure::Unsupported);
        }
        Cause::Claude(ClaudeImportError::DeniedTool(_)) => {
            return (Field::DisallowedTools, DiscoveryFailure::Unsupported);
        }
        Cause::Claude(ClaudeImportError::Misspelled { field, limit }) => {
            return (
                Field::limit(limit),
                DiscoveryFailure::Misspelled(field.clone()),
            );
        }
    };
    (field, DiscoveryFailure::Invalid)
}

/// What a partial import leaves out, for `verona doctor`. It names the field
/// and never its value.
pub(crate) fn left_out(message: &str) -> String {
    if message.starts_with(UNKNOWN_TOOL) {
        "the field tools names a tool that Verona does not know".into()
    } else if message.starts_with(QUALIFIED_TOOL) {
        "the field tools allows only some uses of a tool, and Verona skips such an entry".into()
    } else {
        format!("Verona does not use the field {message}")
    }
}

/// The short model names that an agent file for Claude Code can use, and the
/// Anthropic model that each one stands for in `catalog`.
///
/// The name of a model line, such as `sonnet`, stands for the newest model of
/// the line. The catalog's own `aliases` win over that. A session treats the
/// model like one that the file gives by its full ID, so nothing here checks
/// the provider's credentials or its data policy.
/// <https://code.claude.com/docs/en/sub-agents#choose-a-model>
pub(crate) fn aliases(catalog: &Catalog) -> BTreeMap<String, ModelPin> {
    let anthropic = BuiltinProvider::Anthropic.id();
    let newest = catalog.newest_claude_models(anthropic).into_iter();
    let declared = catalog
        .provider_models(anthropic)
        .flat_map(|model| model.aliases.iter().map(move |name| (name.as_str(), model)));
    newest
        .chain(declared)
        .map(|(name, model)| {
            let pin = ModelPin {
                provider: model.provider.clone(),
                model: model.id.clone(),
            };
            (name.to_owned(), pin)
        })
        .collect()
}

/// What the import of a subagent for Claude Code depends on. `tools` are the
/// ones that the host registers.
pub(crate) fn sources(tools: BTreeSet<String>, models: BTreeMap<String, ModelPin>) -> Sources {
    Sources {
        tools,
        engine_tools: Engine::TOOLS.map(str::to_owned).into(),
        models,
    }
}

/// The agent files in the project's and the user's directories. Startup and
/// `verona doctor` share it, so that doctor names each file that startup warns
/// about. Each file is here once.
pub(crate) struct Found {
    /// The agents that load. The first one with a name is the one that a
    /// session offers ([`EngineBuilder::with_child_tools`]).
    ///
    /// [`EngineBuilder::with_child_tools`]: verona_core::api::EngineBuilder::with_child_tools
    pub(crate) agents: Vec<LocatedAgent>,
    /// Verona's own files that do not load.
    pub(crate) native: Vec<Problem>,
    /// Files for Claude Code that do not load.
    pub(crate) claude: Vec<Problem>,
    /// What an agent for Claude Code loads without.
    pub(crate) partial: Vec<claude::Warning>,
}

impl Found {
    /// The path of each agent that a session cannot offer, because an earlier
    /// one has its name, and the path of that one.
    pub(crate) fn unused(&self) -> Vec<(&Path, &Path)> {
        let mut used = BTreeMap::new();
        self.agents
            .iter()
            .filter_map(|found| {
                let path = found.path.as_path();
                let first = *used.entry(&found.agent.name).or_insert(path);
                (first != path).then_some((path, first))
            })
            .collect()
    }
}

/// Finds the agent files of a session in `cwd`. Without `sources` it leaves out
/// the ones for Claude Code.
///
/// The search goes from the working directory up to the root that commands use,
/// so the closest file comes first, as Claude Code documents.
/// <https://code.claude.com/docs/en/sub-agents#choose-the-subagent-scope>
pub(crate) fn discover(
    layout: &StorageLayout,
    cwd: &AbsolutePath,
    files: &ProjectFiles,
    sources: Option<&Sources>,
) -> Result<Found, DiscoverError> {
    let root = &files.root;
    let plan = SearchPlan::new(cwd.as_path(), Some(root.as_path()), None)?;
    let mut directories = plan.project_dirs();
    directories.reverse();
    let native = discover::discover_agents(layout, root, &directories, files.gate.as_ref());
    let mut found = Found {
        agents: native.agents,
        native: native.problems,
        claude: Vec::new(),
        partial: Vec::new(),
    };
    if let Some(sources) = sources {
        let homes = crate::settings::harness_homes();
        let personal = homes.claude.as_deref();
        let imported =
            claude::discover_agents(root, &directories, personal, sources, files.gate.as_ref());
        found.agents.extend(imported.definitions);
        // Stable sort retains Verona before Claude within each scope, and the
        // closest directory first within each of them.
        found.agents.sort_by_key(|p| p.origin == Origin::User);
        found.claude = imported.problems;
        found.partial = imported.warnings;
    }
    Ok(found)
}

pub(super) fn load(
    layout: &StorageLayout,
    cwd: &AbsolutePath,
    files: &ProjectFiles,
    claude: bool,
    tools: &ToolRegistry,
    models: BTreeMap<String, ModelPin>,
) -> Result<Vec<Agent>, DiscoverError> {
    let sources = claude.then(|| sources(tools.names().map(str::to_owned).collect(), models));
    let found = discover(layout, cwd, files, sources.as_ref())?;
    for problem in found.native {
        let (field, failure) = rejection(&problem.cause);
        verona_log::warn!("skipping invalid child agent profile; run `verona doctor` for details";
            source = ProfileSource::Native, path = problem.path, field, failure);
    }
    for problem in found.claude {
        let (field, failure) = rejection(&problem.cause);
        verona_log::warn!("skipping invalid Claude subagent; run `verona doctor` for details";
            source = ProfileSource::Claude, path = problem.path, field, failure);
    }
    for warning in found.partial {
        verona_log::warn!("partially imported Claude subagent; run `verona doctor` for details";
            source = ProfileSource::Claude, path = warning.path,
            field = Field::partial(warning.message));
    }
    Ok(found.agents.into_iter().map(|p| p.agent).collect())
}
