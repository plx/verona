//! The user-facing namespace for built-in commands, local templates and MCP prompts (#237).

pub mod mcp;

use crate::{
    claude,
    command::{self, Command, CommandName, RenderedCommand, is_name, without_slash},
    discover::{self, LocatedCommand, Origin},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};
use thiserror::Error;
use verona_config::{boundary::DiscoveryGate, paths::StorageLayout};
use verona_tools::result::ToolError;
use verona_types::{ConfigRoot, ToolNamespace, error::ErrorChain, tool_name::NAMESPACE_SEPARATOR};

/// Provenance of the command shown in a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Source {
    /// Built into Verona.
    Builtin,
    /// Native or imported Markdown file.
    File {
        /// Project or personal source.
        origin: Origin,
        /// Physical definition path.
        path: PathBuf,
    },
    /// Prompt advertised by a connected MCP server.
    Mcp {
        /// Host-assigned server name.
        server: String,
        /// Original prompt name on the server.
        prompt: String,
    },
}

/// Listing entry for one invocable slash command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandInfo {
    /// Name without the leading slash.
    pub name: CommandName,
    /// User-facing purpose.
    pub description: String,
    /// Optional display hint for positional arguments.
    pub argument_hint: Option<String>,
    /// Source chosen for invocation.
    pub source: Source,
    /// Lower-precedence files with the same invocation name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shadowed: Vec<Source>,
}

#[derive(Debug)]
enum Handler {
    Help,
    Template(Box<Command>),
    Mcp {
        server: String,
        prompt: String,
        arguments: Vec<mcp::Argument>,
    },
}

#[derive(Debug)]
struct Entry {
    info: CommandInfo,
    handler: Handler,
}

/// The result of invoking a slash command. A host displays help, runs a
/// rendered command in its session, or presents the ordered MCP messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Invocation {
    /// The built-in /help command lists the same active namespace as the client.
    Help {
        /// Definitions in lexical command-name order.
        commands: Vec<CommandInfo>,
    },
    /// A rendered local command including its scope metadata and immutable definition reference.
    Template(Box<RenderedCommand>),
    /// The result returned by the connected MCP server.
    Mcp {
        /// Ordered messages and original content blocks.
        messages: Vec<mcp::Message>,
    },
}

/// A registration or invocation failed.
#[derive(Debug, Error)]
pub enum RegistryError {
    /// No active command has this name.
    #[error("unknown command /{0}")]
    Unknown(String),
    /// Incorrect number of arguments or an invalid server advertisement.
    #[error("{0}")]
    Invalid(String),
    /// A command could not render its goal.
    #[error(transparent)]
    Render(#[from] command::CommandError),
    /// An MCP server rejected the prompt or the connection failed.
    #[error("MCP prompt {name}")]
    Mcp {
        /// Qualified invocation name.
        name: String,
        /// Server or transport error.
        source: ToolError,
    },
}

/// One command namespace. A built-in takes precedence over a file. Of
/// multiple files, the first registered wins. All sources remain inspectable.
#[derive(Debug)]
pub struct Registry {
    entries: BTreeMap<CommandName, Entry>,
    clients: BTreeMap<String, Arc<dyn mcp::PromptClient>>,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl Registry {
    /// Creates a registry with its built-in help command.
    #[must_use]
    pub fn new() -> Self {
        let mut registry = Self {
            entries: BTreeMap::new(),
            clients: BTreeMap::new(),
        };
        registry.insert(
            CommandInfo {
                name: CommandName::help(),
                description: "List available slash commands.".into(),
                argument_hint: None,
                source: Source::Builtin,
                shadowed: Vec::new(),
            },
            Handler::Help,
        );
        registry
    }

    /// Adds one discovered file. On duplicate file or built-in names, the first source wins.
    ///
    /// # Errors
    ///
    /// Rejects a collision with a connected MCP server’s qualified name.
    pub fn register_file(&mut self, located: LocatedCommand) -> Result<(), RegistryError> {
        let command = located.command;
        if self
            .entries
            .get(command.name())
            .is_some_and(|entry| matches!(entry.handler, Handler::Mcp { .. }))
        {
            return Err(RegistryError::Invalid(format!(
                "conflicting slash command /{}",
                command.name()
            )));
        }
        let info = CommandInfo {
            name: command.name().clone(),
            description: command.metadata().description.clone(),
            argument_hint: command.metadata().argument_hint.clone(),
            source: Source::File {
                origin: located.origin,
                path: located.path,
            },
            shadowed: Vec::new(),
        };
        self.insert(info, Handler::Template(Box::new(command)));
        Ok(())
    }

    fn insert(&mut self, info: CommandInfo, handler: Handler) {
        match self.entries.entry(info.name.clone()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Entry { info, handler });
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                entry.get_mut().info.shadowed.push(info.source);
            }
        }
    }

    /// Registers a server's complete prompt listing under `mcp__SERVER__PROMPT`.
    /// Updates replace an older listing from the same server atomically.
    ///
    /// # Errors
    ///
    /// Returns an error for ambiguous names or arguments, or a collision with another source.
    pub fn register_mcp(
        &mut self,
        server: &str,
        prompts: Vec<mcp::Prompt>,
        client: Arc<dyn mcp::PromptClient>,
    ) -> Result<(), RegistryError> {
        // Keep the command registry's diagnostic for invalid server names.
        let Ok(namespace) = ToolNamespace::new(server) else {
            return Err(RegistryError::Invalid(format!(
                "invalid MCP server name {server:?}"
            )));
        };
        let mut pending = BTreeMap::new();
        for prompt in prompts {
            let mut arg_names = BTreeSet::new();
            if !valid_prompt_name(&prompt.name)
                || prompt
                    .arguments
                    .iter()
                    .any(|a| a.name.trim().is_empty() || !arg_names.insert(&a.name))
            {
                return Err(RegistryError::Invalid(format!(
                    "invalid MCP prompt or argument name on {server}: {:?}",
                    prompt.name
                )));
            }
            #[expect(
                clippy::map_err_ignore,
                reason = "valid_prompt_name has already ruled out what a command name may not contain, so this cannot fail"
            )]
            let name = CommandName::new(format!("{}{}", namespace.mcp_prefix(), prompt.name))
                .map_err(|_| {
                    RegistryError::Invalid(format!(
                        "invalid MCP prompt name on {server}: {:?}",
                        prompt.name
                    ))
                })?;
            if pending.contains_key(&name) || self.entries.get(&name).is_some_and(|e| !matches!(&e.info.source, Source::Mcp {server: current,..} if current == server)) {
                return Err(RegistryError::Invalid(format!("conflicting slash command /{name}")));
            }
            let hint = prompt
                .arguments
                .iter()
                .map(|a| {
                    if a.required {
                        format!("<{}>", a.name)
                    } else {
                        format!("[{}]", a.name)
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
            let info = CommandInfo {
                name: name.clone(),
                description: prompt.description.unwrap_or_default(),
                argument_hint: (!hint.is_empty()).then_some(hint),
                source: Source::Mcp {
                    server: server.to_owned(),
                    prompt: prompt.name.clone(),
                },
                shadowed: Vec::new(),
            };
            pending.insert(
                name,
                Entry {
                    info,
                    handler: Handler::Mcp {
                        server: server.to_owned(),
                        prompt: prompt.name,
                        arguments: prompt.arguments,
                    },
                },
            );
        }
        self.entries.retain(
            |_, e| !matches!(&e.info.source, Source::Mcp{server: current,..} if current == server),
        );
        if pending.is_empty() {
            self.clients.remove(server);
        } else {
            self.clients.insert(server.into(), client);
        }
        self.entries.append(&mut pending);
        Ok(())
    }

    /// The active local definition a session can invoke as a scope template.
    /// The name can include or omit the leading slash.
    #[must_use]
    pub fn template(&self, name: &str) -> Option<&Command> {
        match &self.entries.get(without_slash(name))?.handler {
            Handler::Template(command) => Some(command),
            _ => None,
        }
    }

    /// Lists active names and their provenance in deterministic order.
    pub fn list(&self) -> impl Iterator<Item = &CommandInfo> {
        self.entries.values().map(|e| &e.info)
    }

    /// Invokes a command using tokenized arguments and the original line following
    /// its name. Names can include or omit the leading slash.
    ///
    /// # Errors
    ///
    /// Reports unknown names, invalid arguments, rendering errors and server failures.
    pub async fn invoke(
        &self,
        name: &str,
        args: &[String],
        input: &str,
    ) -> Result<Invocation, RegistryError> {
        let name = without_slash(name);
        let entry = self
            .entries
            .get(name)
            .ok_or_else(|| RegistryError::Unknown(name.into()))?;
        match &entry.handler {
            Handler::Help if args.is_empty() => Ok(Invocation::Help {
                commands: self.list().cloned().collect(),
            }),
            Handler::Help => Err(RegistryError::Invalid("/help takes no arguments".into())),
            Handler::Template(command) => Ok(Invocation::Template(Box::new(
                command.render_with_input(args, input)?,
            ))),
            Handler::Mcp {
                server,
                prompt,
                arguments,
            } => {
                if args.len() > arguments.len()
                    || arguments.iter().skip(args.len()).any(|a| a.required)
                {
                    return Err(RegistryError::Invalid(format!(
                        "invalid arguments for /{name}: {}",
                        entry
                            .info
                            .argument_hint
                            .as_deref()
                            .unwrap_or("no arguments")
                    )));
                }
                let values = arguments
                    .iter()
                    .zip(args)
                    .map(|(arg, value)| (arg.name.clone(), value.clone()))
                    .collect();
                let messages =
                    self.clients[server]
                        .get(prompt, values)
                        .await
                        .map_err(|source| RegistryError::Mcp {
                            name: name.into(),
                            source,
                        })?;
                Ok(Invocation::Mcp { messages })
            }
        }
    }
}

/// Prompt names follow command rules and cannot contain the namespace separator.
fn valid_prompt_name(s: &str) -> bool {
    is_name(s) && !s.contains(NAMESPACE_SEPARATOR)
}

/// Discovers active local commands and returns per-file diagnostics. Within each
/// scope, native files take precedence over Claude-compatible files.
#[must_use]
pub fn discover_local(
    layout: &StorageLayout,
    project: &ConfigRoot,
    claude: Option<(Option<&Path>, &claude::Sources)>,
    gate: &DiscoveryGate<'_>,
) -> (Registry, Vec<String>) {
    let native = discover::discover(layout, project, gate);
    let mut files = native.commands;
    let mut issues = native
        .problems
        .into_iter()
        .map(|p| ErrorChain::new(&p).to_string())
        .collect::<Vec<_>>();
    if let Some((personal, sources)) = claude {
        let imported = claude::discover_commands(project, personal, sources, gate);
        files.extend(imported.definitions);
        issues.extend(
            imported
                .problems
                .into_iter()
                .map(|p| ErrorChain::new(&p).to_string()),
        );
        issues.extend(
            imported
                .warnings
                .into_iter()
                .map(|w| format!("{}: {}", w.path.display(), w.message)),
        );
        files.sort_by_key(|f| f.origin == Origin::User);
    }
    let mut registry = Registry::new();
    for file in files {
        if let Err(problem) = registry.register_file(file) {
            issues.push(ErrorChain::new(&problem).to_string());
        }
    }
    (registry, issues)
}
