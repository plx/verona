//! Discover approved MCP servers and mount their filtered catalogues (#231).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    str::Utf8Error,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use tokio::sync::watch;
use verona_config::{
    layer::{KeyPath, Layer, Origin, Source},
    load::{Config, ConfigError},
    schema::MCP,
};
use verona_credentials::environment::SecretEnvironment;
use verona_tools::{
    context::ToolContext,
    registry::{ToolOrigin, ToolRegistry},
    result::{ToolError, ToolResult},
    source::{SourceError, SourceListing, SourceTrust, ToolSource},
    tool::ToolDefinition,
};
use verona_types::{
    ByteSize, ConfigRoot, InvalidToolNamespace, ToolNamespace, error::ErrorChain, escape::Escaped,
    layout::PROJECT_MCP_MANIFEST,
};

use verona_types::{EnvVarName, HttpEndpoint, InvalidEndpoint, endpoint::McpServerUrl};

use crate::{Endpoint, Lifecycle, McpSource};

/// The fields that native settings can change for an imported server.
const FLAGS: [&str; 4] = ["enabled", "disabled", "enabled_tools", "disabled_tools"];

type Entries = BTreeMap<String, Result<Entry, Box<InvalidServer>>>;
type Declarations = BTreeMap<String, Map<String, Value>>;

struct Entry {
    cwd: PathBuf,
    /// What declares the server. `None` for settings that no server has.
    source: Option<ServerSource>,
    /// The JSON file that declares the server. `None` for a native declaration.
    file: Option<PathBuf>,
    fields: Map<String, Value>,
    overrides: BTreeSet<String>,
}

/// The source of a server's transport, retained when settings only override flags or filters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerSource {
    /// A native `mcp.servers` declaration.
    Native,
    /// The checkout's `.mcp.json`.
    Project,
    /// A user or current-project entry in the host's Claude state file.
    ClaudeState,
}

/// The effective declaration, without the transport, arguments or environment.
#[derive(Debug)]
pub struct InspectedServer {
    /// Where the server was declared.
    pub source: ServerSource,
    /// Whether the current checkout decision allows this declaration.
    pub approved: bool,
    /// Whether discovery enables the server, or why it rejects the declaration.
    pub enabled: Result<bool, Box<InvalidServer>>,
}

/// An `mcp.servers` entry with only flags or filters, for which nothing in use
/// declares a server. The message names no value.
///
/// It can belong to a server of another project, so it stops no session. A
/// person can also have forgotten the `command` or `url`, so diagnostics show it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnmatchedEntry {
    /// The key of the entry.
    pub key: KeyPath,
    /// The highest layer that sets it, when it is known.
    pub at: Option<Source>,
}

impl std::fmt::Display for UnmatchedEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(at) = &self.at {
            write!(f, "{at}: ")?;
        }
        write!(
            f,
            "{} has no command or url, and no MCP server in use has this name",
            self.key
        )
    }
}

/// Offline findings for each source and one effective entry per server.
#[derive(Debug)]
pub struct Inspection {
    /// The declared server count, or `None` if the project manifest is absent.
    pub project: Result<Option<usize>, ManifestError>,
    /// Names in the user and current-project Claude state, before native overrides.
    pub claude_state: Result<Option<Vec<String>>, ManifestError>,
    /// Whether the native settings that a session uses could be merged.
    pub configuration: Result<(), ConfigError>,
    /// Whether they can still be merged once the checkout is approved. `Ok` if
    /// it is approved already.
    pub pending_configuration: Result<(), ConfigError>,
    /// Effective servers, including checkout-only candidates awaiting approval.
    pub servers: BTreeMap<String, InspectedServer>,
    /// Why no session can start once the checkout is approved, for each server
    /// in use that its files make invalid. Empty if it is approved already. An
    /// error that the server has already, or one of a server that awaits
    /// approval, is only in [`Self::servers`].
    pub pending_errors: BTreeMap<String, Box<InvalidServer>>,
    /// Valid entries that belong to none of [`Self::servers`], by name.
    pub unmatched: BTreeMap<String, UnmatchedEntry>,
}

/// The largest MCP manifest or Claude state file, in bytes, that Verona reads.
pub const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

/// Approved, enabled declarations in stable server-name order. Discovery performs no launches.
#[derive(Default)]
pub struct Servers(BTreeMap<ToolNamespace, Server>);

impl std::fmt::Debug for Servers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.names()).finish()
    }
}

/// Why the configured servers could not be discovered or attached. Each
/// message names a file, a setting or a server, never a declaration's values.
///
/// The source of [`Self::Start`] and [`Self::Catalogue`] has the text of the
/// server or its transport. A transport error names the scheme, host and port
/// of a declared URL and leaves out the rest.
#[derive(Debug, thiserror::Error)]
pub enum ServersError {
    /// The project manifest or the Claude state file could not be used.
    #[error("reading MCP manifest {}", path.display())]
    Manifest {
        /// The file.
        path: PathBuf,
        /// What is wrong with it.
        source: ManifestError,
    },
    /// The settings that may start a process could not be rebuilt, or have no
    /// table of servers.
    #[error(transparent)]
    Settings(#[from] ConfigError),
    /// A server's declaration is invalid.
    #[error(transparent)]
    Server(#[from] Box<InvalidServer>),
    /// The server did not start or did not complete the handshake.
    #[error("starting MCP server {name}")]
    Start {
        /// The server's name.
        name: ToolNamespace,
        /// Why no connection was made. The server can write part of it.
        source: Escaped<ToolError>,
    },
    /// The server started, but its catalogue could not be listed or the
    /// registry rejected it.
    #[error("starting MCP server {name}")]
    Catalogue {
        /// The server's name.
        name: ToolNamespace,
        /// Why its tools were not attached. The server can write part of it.
        source: Escaped<SourceError>,
    },
    /// The attachment as a whole passed its deadline.
    ///
    /// The handshake and the listing each have a deadline of the same length.
    /// If that one passes first, the error is [`Self::Start`] or
    /// [`Self::Catalogue`] with a [`ToolError::Timeout`] inside.
    #[error("MCP server {name} timed out")]
    TimedOut {
        /// The server's name.
        name: ToolNamespace,
        /// The deadline that passed.
        source: tokio::time::error::Elapsed,
    },
}

/// Where a server's declaration is written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeclaredAt {
    /// In Verona's settings.
    Settings(Source),
    /// In a JSON file for Claude. Verona does not know the line.
    Manifest(PathBuf),
}

impl std::fmt::Display for DeclaredAt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Settings(source) => source.fmt(f),
            Self::Manifest(path) => Escaped::line(path.display()).fmt(f),
        }
    }
}

/// A declaration that discovery rejects. The message names the key and where
/// it is written, never a value.
#[derive(Debug, thiserror::Error)]
#[error(
    "{}invalid MCP server setting {key}",
    at.as_ref().map_or_default(|at| format!("{at}: "))
)]
pub struct InvalidServer {
    /// The invalid key in the settings or in the JSON file, or the server's own
    /// key if no single field is wrong.
    pub key: KeyPath,
    /// Where the key is written, when it is known.
    pub at: Option<DeclaredAt>,
    /// What is wrong with the declaration.
    pub source: ServerError,
}

impl InvalidServer {
    fn native(settings: &Config, name: &str, source: ServerError) -> Self {
        let server = MCP.key(["servers", name]);
        let key = source.field().map_or(server.clone(), |f| server.child(f));
        let at = settings.locate(&key).map(Source::without_override_value);
        Self {
            key,
            at: at.map(DeclaredAt::Settings),
            source,
        }
    }
}

struct Server {
    endpoint: Endpoint,
    env: BTreeMap<EnvVarName, String>,
    filter: Filter,
}

struct Filter {
    enabled_tools: Option<BTreeSet<String>>,
    disabled_tools: BTreeSet<String>,
}

impl Filter {
    fn parse(fields: &Map<String, Value>) -> Result<Self, ServerError> {
        let names = |key: &'static str| {
            fields
                .get(key)
                .map(|value| {
                    #[expect(
                        clippy::map_err_ignore,
                        reason = "serde's error can quote the value, and an error about a declaration names only the key"
                    )]
                    serde_json::from_value(value.clone()).map_err(|_| ServerError::Filter(key))
                })
                .transpose()
        };
        Ok(Self {
            enabled_tools: if fields.get("enabled_tools") == Some(&Value::Null) {
                None
            } else {
                names("enabled_tools")?
            },
            disabled_tools: names("disabled_tools")?.unwrap_or_default(),
        })
    }

    fn permits(&self, name: &str) -> bool {
        !self.disabled_tools.contains(name)
            && self
                .enabled_tools
                .as_ref()
                .is_none_or(|allow| allow.contains(name))
    }
}

impl Servers {
    /// Load Verona's executable view and optional Claude-format manifests. The project root is the same canonical checkout that supplied the config's trust decision. The optional state file is a host-supplied path.
    ///
    /// # Errors
    /// Reports malformed declarations or inaccessible approved files without printing their contents.
    pub fn discover(
        config: &Config,
        root: &ConfigRoot,
        host_dir: &Path,
        claude_project: bool,
        claude_state: Option<&Path>,
        secrets: &SecretEnvironment,
    ) -> Result<Self, ServersError> {
        let unreadable = |path: &Path, source| ServersError::Manifest {
            path: path.to_owned(),
            source,
        };
        let state = if let Some(path) = claude_state {
            read_claude_state(path, root)
                .map_err(|error| unreadable(path, error))?
                .map(|declarations| (path, declarations))
        } else {
            None
        };
        let project = if claude_project && config.workspace_trusted() {
            let path = root.as_path().join(PROJECT_MCP_MANIFEST);
            read_project_manifest(&path).map_err(|error| unreadable(&path, error))?
        } else {
            None
        };
        let mut entries = imported(state, project, root, host_dir);
        let settings = config.execution_settings()?;
        configure(&mut entries, &settings, root, host_dir)?;
        let mut servers = BTreeMap::new();
        for (name, entry) in entries {
            if let Some((namespace, server)) = entry?.resolve(&name, &settings, secrets)? {
                servers.insert(namespace, server);
            }
        }
        Ok(Self(servers))
    }

    /// Inspect discovery without starting a process or connecting to an endpoint.
    ///
    /// Report checkout-only candidates too, but never let them replace a
    /// declaration that startup would use under the current trust decision. If
    /// the approval would make such a declaration invalid, that error is kept
    /// apart from it.
    ///
    /// `claude_project` says whether a session reads the files of Claude once
    /// the checkout is approved.
    ///
    /// # Errors
    /// Returns a configuration error if the host settings cannot be rebuilt.
    /// Manifest and declaration errors are reported separately in the inspection.
    pub fn inspect(
        config: &Config,
        root: &ConfigRoot,
        host_dir: &Path,
        claude_project: bool,
        claude_state: Option<&Path>,
    ) -> Result<Inspection, ConfigError> {
        let mut state_entries = None;
        let state = if let Some(path) = claude_state {
            read_claude_state(path, root).map(|state| {
                state.map(|declarations| {
                    let names = declarations.keys().cloned().collect();
                    state_entries = Some((path, declarations));
                    names
                })
            })
        } else {
            Ok(None)
        };
        let mut project_entries = None;
        let project = if claude_project {
            read_project_manifest(&root.as_path().join(PROJECT_MCP_MANIFEST)).map(|manifest| {
                project_entries = manifest;
                project_entries.as_ref().map(Declarations::len)
            })
        } else {
            Ok(None)
        };
        let approved = if config.workspace_trusted() {
            project_entries.take()
        } else {
            None
        };
        // What the approved checkout's settings would apply to.
        let pending_state = if config.workspace_trusted() || !claude_project {
            None
        } else {
            state_entries.clone()
        };
        let mut entries = imported(state_entries, approved, root, host_dir);
        let settings = config.execution_settings()?;
        let configuration = configure(&mut entries, &settings, root, host_dir);
        let (mut servers, mut unmatched) = inspect_entries(entries, &settings, true);
        let mut pending_configuration = Ok(());
        let mut pending_errors = BTreeMap::new();
        if !config.workspace_trusted() {
            let mut pending = imported(pending_state, project_entries, root, host_dir);
            pending_configuration = configure(&mut pending, config, root, host_dir);
            let (candidates, others) = inspect_entries(pending, config, false);
            for (name, candidate) in candidates {
                let Some(current) = servers.get(&name) else {
                    servers.insert(name, candidate);
                    continue;
                };
                // Without a table of servers, the settings that apply to this
                // one are missing, and `pending_configuration` has the error.
                if let Err(error) = candidate.enabled
                    && pending_configuration.is_ok()
                    && !current
                        .enabled
                        .as_ref()
                        .is_err_and(|e| is_known(e, &error, config))
                {
                    pending_errors.insert(name, error);
                }
            }
            for (name, entry) in others {
                unmatched.entry(name).or_insert(entry);
            }
            // An entry of the user can belong to a server that awaits approval,
            // and one of the checkout to a server of the user.
            unmatched.retain(|name, _| !servers.contains_key(name));
        }
        Ok(Inspection {
            project,
            claude_state: state,
            configuration,
            pending_configuration,
            servers,
            pending_errors,
            unmatched,
        })
    }

    /// Names that can be started under this checkout's current decision.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(ToolNamespace::as_str)
    }

    /// Connect approved servers and publish their filtered catalogues together.
    /// Each server's deadline covers negotiation and listing.
    ///
    /// # Errors
    /// Reports a server that could not start or whose catalogue the registry rejected.
    pub async fn attach(
        self,
        registry: &mut ToolRegistry,
        timeout: Duration,
    ) -> Result<(), ServersError> {
        if self.0.is_empty() {
            return Ok(());
        }
        let mut staged = registry.clone();
        for (name, server) in self.0 {
            let attach = async {
                let source = McpSource::with_environment(
                    server.endpoint,
                    Lifecycle::Auto,
                    timeout,
                    server.env,
                )
                .await
                .map_err(|source| ServersError::Start {
                    name: name.clone(),
                    source: Escaped::line(source),
                })?;
                let filtered = Arc::new(Filtered {
                    source,
                    filter: server.filter,
                });
                staged
                    .attach_source(
                        ToolOrigin::mcp(name.clone()),
                        SourceTrust::Untrusted,
                        filtered,
                    )
                    .await
                    .map_err(|source| ServersError::Catalogue {
                        name: name.clone(),
                        source: Escaped::line(source),
                    })
            };
            tokio::time::timeout(timeout, attach)
                .await
                .map_err(|source| ServersError::TimedOut {
                    name: name.clone(),
                    source,
                })??;
        }
        *registry = staged;
        Ok(())
    }
}

fn imported(
    state: Option<(&Path, Declarations)>,
    project: Option<Declarations>,
    root: &ConfigRoot,
    host_dir: &Path,
) -> Entries {
    let mut entries = Entries::new();
    let mut add = |declarations: Declarations, source, file: &Path, cwd: &Path| {
        entries.extend(declarations.into_iter().map(|(name, fields)| {
            (
                name,
                Ok(Entry {
                    cwd: cwd.to_owned(),
                    source: Some(source),
                    file: Some(file.to_owned()),
                    fields,
                    overrides: BTreeSet::new(),
                }),
            )
        }));
    };
    if let Some((path, declarations)) = state {
        add(
            declarations,
            ServerSource::ClaudeState,
            path,
            path.parent().unwrap_or(host_dir),
        );
    }
    if let Some(declarations) = project {
        let file = root.as_path().join(PROJECT_MCP_MANIFEST);
        add(declarations, ServerSource::Project, &file, root.as_path());
    }
    entries
}

fn configure(
    entries: &mut Entries,
    settings: &Config,
    root: &ConfigRoot,
    host_dir: &Path,
) -> Result<(), ConfigError> {
    let Some(mcp) = settings.values().get(MCP.name) else {
        return Ok(());
    };
    let Some(servers) = mcp.get("servers") else {
        return Err(settings.invalid(MCP.path(), "expected a `servers` table"));
    };
    let Some(servers) = servers.as_table() else {
        return Err(settings.invalid(MCP.key(["servers"]), "expected a table of servers"));
    };
    for (name, value) in servers {
        let Some(Ok(Value::Object(fields))) = value.as_table().map(serde_json::to_value) else {
            // Serializer details may quote private values.
            let error = ServerError::declaration("MCP declaration must be a table");
            entries.insert(
                name.clone(),
                Err(Box::new(InvalidServer::native(settings, name, error))),
            );
            continue;
        };
        let entry = if fields.contains_key("command") || fields.contains_key("url") {
            let source = settings.provenance(&MCP.key(["servers", name, "command"]));
            let cwd = source
                .and_then(|p| match (&p.effective.layer, &p.effective.origin) {
                    (Layer::Project | Layer::Local, _) => Some(root.as_path()),
                    (_, Origin::File { path, .. }) => path.parent(),
                    _ => None,
                })
                .unwrap_or(host_dir);
            Ok(Entry {
                cwd: cwd.to_owned(),
                source: Some(ServerSource::Native),
                file: None,
                fields,
                overrides: BTreeSet::new(),
            })
        } else {
            let transport = fields.keys().find(|key| !FLAGS.contains(&key.as_str()));
            if let Some(field) = transport {
                let error = ServerError::InvalidOverride {
                    server: name.clone(),
                    field: field.clone(),
                };
                entries.insert(
                    name.clone(),
                    Err(Box::new(InvalidServer::native(settings, name, error))),
                );
                continue;
            }
            let imported = entries.remove(name).unwrap_or_else(|| {
                Ok(Entry {
                    cwd: host_dir.to_owned(),
                    source: None,
                    file: None,
                    fields: Map::new(),
                    overrides: BTreeSet::new(),
                })
            });
            imported.map(|mut entry| {
                entry.overrides = fields.keys().cloned().collect();
                if fields.contains_key("enabled") {
                    entry.fields.remove("disabled");
                }
                if fields.contains_key("disabled") {
                    entry.fields.remove("enabled");
                }
                entry.fields.extend(fields);
                entry
            })
        };
        entries.insert(name.clone(), entry);
    }
    Ok(())
}

impl Entry {
    /// The server to start, or `None` if it is off or nothing declares it. An
    /// invalid flag or filter is an error in both cases.
    ///
    /// `settings` are the ones that supplied the overrides.
    fn resolve(
        &self,
        name: &str,
        settings: &Config,
        secrets: &SecretEnvironment,
    ) -> Result<Option<(ToolNamespace, Server)>, Box<InvalidServer>> {
        let invalid = |error| Box::new(self.invalid(name, settings, error));
        let namespace = ToolNamespace::new(name)
            .map_err(ServerError::Namespace)
            .map_err(invalid)?;
        let resolved = match self.source {
            Some(_) => server(&self.cwd, &self.fields, secrets),
            None => validate_options(&self.fields).map(|()| None),
        }
        .map_err(invalid)?;
        Ok(resolved.map(|server| (namespace, server)))
    }

    fn invalid(&self, name: &str, settings: &Config, source: ServerError) -> InvalidServer {
        let overridden = source.field().is_some_and(|f| self.overrides.contains(f));
        match &self.file {
            Some(file) if !overridden => InvalidServer {
                key: KeyPath::new(["mcpServers", name].into_iter().chain(source.field())),
                at: Some(DeclaredAt::Manifest(file.clone())),
                source,
            },
            _ => InvalidServer::native(settings, name, source),
        }
    }
}

/// Whether `pending` is the error that the server in use has already.
///
/// The place of a table is the highest layer that writes to it. So a valid field
/// from the checkout can move the error of a whole table, such as a `command`
/// next to a `url`, into the checkout's file. It is still the user's error.
fn is_known(current: &InvalidServer, pending: &InvalidServer, settings: &Config) -> bool {
    let of_a_table = matches!(pending.at, Some(DeclaredAt::Settings(_)))
        && settings.provenance(&pending.key).is_none();
    current.key == pending.key
        && ErrorChain::new(&current.source).to_string()
            == ErrorChain::new(&pending.source).to_string()
        && (of_a_table || current.at == pending.at)
}

fn inspect_entries(
    entries: Entries,
    settings: &Config,
    approved: bool,
) -> (
    BTreeMap<String, InspectedServer>,
    BTreeMap<String, UnmatchedEntry>,
) {
    let secrets = SecretEnvironment::default();
    let (mut servers, mut unmatched) = (BTreeMap::new(), BTreeMap::new());
    for (name, entry) in entries {
        let source = entry
            .as_ref()
            .map_or(Some(ServerSource::Native), |e| e.source);
        let enabled = entry
            .and_then(|e| e.resolve(&name, settings, &secrets))
            .map(|s| s.is_some());
        if source.is_none() && enabled.is_ok() {
            let key = MCP.key(["servers", &name]);
            let at = settings.locate(&key).map(Source::without_override_value);
            unmatched.insert(name, UnmatchedEntry { key, at });
            continue;
        }
        servers.insert(
            name,
            InspectedServer {
                source: source.unwrap_or(ServerSource::Native),
                approved,
                enabled,
            },
        );
    }
    (servers, unmatched)
}

/// Whether a declaration is enabled under the rule discovery applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Enablement {
    /// Neither `"enabled": false` nor `"disabled": true` is present.
    Enabled,
    /// `"enabled": false` or `"disabled": true` turns the server off.
    Disabled,
    /// The named flag, `enabled` or `disabled`, holds a value other than a
    /// boolean, which discovery rejects.
    Invalid(&'static str),
}

/// A server declared in an inspected file. Nothing has been started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclaredServer {
    /// The declaration's key, which is also the server's tool namespace.
    pub name: String,
    /// Whether discovery would treat the declaration as enabled.
    pub enablement: Enablement,
}

/// Why an MCP manifest or Claude state file could not be inspected.
///
/// The messages name the problem without quoting the file, which can hold
/// credentials or commands.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    /// The file's metadata could not be read.
    #[error("cannot inspect the file")]
    Inaccessible(#[source] std::io::Error),
    /// The path exists but is not a regular file.
    #[error("not a regular file")]
    NotAFile,
    /// The file is larger than [`MAX_MANIFEST_BYTES`].
    #[error("the file exceeds {}", ByteSize::new(MAX_MANIFEST_BYTES))]
    TooLarge,
    /// The file could not be opened or read.
    #[error("cannot read the file")]
    Read(#[source] std::io::Error),
    /// The file is not UTF-8, so it cannot be JSON.
    #[error("the file is not UTF-8")]
    NotUtf8(#[source] Utf8Error),
    /// The file is not valid JSON.
    #[error("invalid MCP JSON on line {line}")]
    InvalidJson {
        /// The line where the parser stopped, starting at 1.
        line: usize,
    },
    /// A project manifest has no top-level `mcpServers` member.
    #[error("project MCP manifest requires mcpServers")]
    MissingServers,
    /// An `mcpServers` member is not a JSON object.
    #[error("mcpServers must be an object")]
    InvalidServers,
    /// A server declaration is not a JSON object.
    #[error("MCP declaration must be an object")]
    InvalidDeclaration,
}

/// List the servers a project `.mcp.json` declares, with the reading and
/// enablement rules [`Servers::discover`] applies. A missing file yields
/// `None`. Inspection starts nothing and does not check approval.
///
/// # Errors
/// Reports a file that discovery would reject, without quoting its contents.
pub fn inspect_project_manifest(path: &Path) -> Result<Option<Vec<DeclaredServer>>, ManifestError> {
    Ok(read_project_manifest(path)?.map(declared))
}

/// List the servers a Claude state file declares for every project and for
/// the project whose canonical config root is `project`, with the reading and
/// enablement rules [`Servers::discover`] applies. The project entry replaces
/// a user entry of the same name. Other projects' entries are not read. A
/// missing file yields `None`. Inspection starts nothing.
///
/// # Errors
/// Reports a file that discovery would reject, without quoting its contents.
pub fn inspect_claude_state(
    path: &Path,
    project: &ConfigRoot,
) -> Result<Option<Vec<DeclaredServer>>, ManifestError> {
    Ok(read_claude_state(path, project)?.map(declared))
}

fn declared(declarations: Declarations) -> Vec<DeclaredServer> {
    declarations
        .into_iter()
        .map(|(name, obj)| DeclaredServer {
            enablement: enablement(&obj),
            name,
        })
        .collect()
}

// Read the user-wide declarations, then the entry for this canonical project.
fn read_claude_state(
    path: &Path,
    root: &ConfigRoot,
) -> Result<Option<Declarations>, ManifestError> {
    let Some(json) = manifest(path)? else {
        return Ok(None);
    };
    let mut declarations = Declarations::new();
    import(&mut declarations, json.get("mcpServers"))?;
    if let Some(project) = root
        .as_path()
        .to_str()
        .and_then(|key| json.get("projects")?.get(key))
    {
        import(&mut declarations, project.get("mcpServers"))?;
    }
    Ok(Some(declarations))
}

fn read_project_manifest(path: &Path) -> Result<Option<Declarations>, ManifestError> {
    let Some(json) = manifest(path)? else {
        return Ok(None);
    };
    let servers = json
        .get("mcpServers")
        .ok_or(ManifestError::MissingServers)?;
    let mut declarations = Declarations::new();
    import(&mut declarations, Some(servers))?;
    Ok(Some(declarations))
}

fn manifest(path: &Path) -> Result<Option<Value>, ManifestError> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ManifestError::Inaccessible(e)),
    };
    if !meta.is_file() {
        return Err(ManifestError::NotAFile);
    }
    if meta.len() > MAX_MANIFEST_BYTES {
        return Err(ManifestError::TooLarge);
    }
    // Bound the read even if the file grows after the metadata lookup.
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut bytes))
        .map_err(ManifestError::Read)?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(ManifestError::TooLarge);
    }
    let text = std::str::from_utf8(&bytes).map_err(ManifestError::NotUtf8)?;
    serde_json::from_str(text)
        .map(Some)
        .map_err(|error| ManifestError::InvalidJson { line: error.line() })
}

fn import(declarations: &mut Declarations, data: Option<&Value>) -> Result<(), ManifestError> {
    if let Some(data) = data {
        for (name, obj) in data.as_object().ok_or(ManifestError::InvalidServers)? {
            let obj = obj.as_object().ok_or(ManifestError::InvalidDeclaration)?;
            declarations.insert(name.clone(), obj.clone());
        }
    }
    Ok(())
}

// The one enablement rule for discovery and inspection. Either flag can turn
// a server off, and a flag that is present must be a boolean.
fn enablement(obj: &Map<String, Value>) -> Enablement {
    for (flag, disabled_value) in [("enabled", false), ("disabled", true)] {
        if let Some(value) = obj.get(flag) {
            match value.as_bool() {
                None => return Enablement::Invalid(flag),
                Some(value) if value == disabled_value => return Enablement::Disabled,
                Some(_) => {}
            }
        }
    }
    Enablement::Enabled
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    #[serde(rename = "type")]
    transport: Option<String>,
    command: Option<String>,
    #[serde(default, deserialize_with = "server_url")]
    url: Option<Result<HttpEndpoint<McpServerUrl>, InvalidEndpoint>>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<EnvVarName, String>,
}

// Keep the typed rule separate from other serde errors, which can contain
// private declaration values. Only the selected HTTP transport reports it.
fn server_url<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Option<Result<HttpEndpoint<McpServerUrl>, InvalidEndpoint>>, D::Error> {
    let raw = Option::<Value>::deserialize(input)?;
    Ok(raw.map(|value| {
        value
            .as_str()
            .ok_or(InvalidEndpoint::ExpectedString)
            .and_then(HttpEndpoint::new)
    }))
}

/// A discovery error that never quotes a declaration's values.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    /// A server's settings replace part of a transport.
    #[error(
        "a transport override for {} requires a command or URL",
        Escaped::line(server)
    )]
    InvalidOverride {
        /// The server's name.
        server: String,
        /// The first field that is not a flag or a filter.
        field: String,
    },
    /// The server name is not a valid tool namespace.
    #[error(transparent)]
    Namespace(InvalidToolNamespace),
    /// The named enablement flag is not a boolean.
    #[error("enablement must be a boolean")]
    Enablement(&'static str),
    /// The named tool filter is invalid.
    #[error("tool filters must be lists of names")]
    Filter(&'static str),
    /// The configured HTTP URL violates an endpoint rule.
    #[error(transparent)]
    Endpoint(InvalidEndpoint),
    /// The declaration or transport is invalid.
    #[error("{problem}")]
    Declaration {
        /// The invalid field, or `None` if the fields do not go together.
        field: Option<String>,
        /// The rule that the declaration breaks.
        problem: &'static str,
    },
}

impl ServerError {
    fn declaration(problem: &'static str) -> Self {
        Self::Declaration {
            field: None,
            problem,
        }
    }

    fn in_field(field: &str, problem: &'static str) -> Self {
        Self::Declaration {
            field: Some(field.to_owned()),
            problem,
        }
    }

    /// The field of the declaration that is invalid, if it is one.
    fn field(&self) -> Option<&str> {
        match self {
            Self::InvalidOverride { field, .. } => Some(field),
            Self::Enablement(field) | Self::Filter(field) => Some(field),
            Self::Endpoint(_) => Some("url"),
            Self::Declaration { field, .. } => field.as_deref(),
            Self::Namespace(_) => None,
        }
    }
}

/// Check a stdio server's command line where it is declared.
///
/// No operating system can start a process whose program or arguments
/// contain a NUL byte. The host's configuration and an editor's own
/// declarations both pass through this check.
///
/// # Errors
/// Names the field that holds a NUL byte, never its value.
pub fn validate_command_line(command: &Path, args: &[String]) -> Result<(), ServerError> {
    if command.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(ServerError::in_field(
            "command",
            "command must not contain a NUL byte",
        ));
    }
    if args.iter().any(|arg| arg.contains('\0')) {
        return Err(ServerError::in_field(
            "args",
            "args must not contain a NUL byte",
        ));
    }
    Ok(())
}

/// Check the flags and filters of an entry that has no transport, by the rules
/// of [`server`].
fn validate_options(obj: &Map<String, Value>) -> Result<(), ServerError> {
    match enablement(obj) {
        Enablement::Enabled => Filter::parse(obj).map(drop),
        Enablement::Disabled => Ok(()),
        Enablement::Invalid(flag) => Err(ServerError::Enablement(flag)),
    }
}

fn server(
    cwd: &Path,
    obj: &Map<String, Value>,
    secrets: &SecretEnvironment,
) -> Result<Option<Server>, ServerError> {
    match enablement(obj) {
        Enablement::Enabled => {}
        Enablement::Disabled => return Ok(None),
        Enablement::Invalid(flag) => return Err(ServerError::Enablement(flag)),
    }
    let mut transport = obj.clone();
    for key in FLAGS {
        transport.remove(key);
    }
    // No field depends on another one here, so each can be checked by itself.
    #[expect(
        clippy::map_err_ignore,
        reason = "serde's error can quote a private value, so the closure finds the field without it"
    )]
    let decl = Declaration::deserialize(&transport).map_err(|_| ServerError::Declaration {
        field: transport
            .iter()
            .find(|(key, value)| {
                Declaration::deserialize(&Map::from_iter([((*key).clone(), (*value).clone())]))
                    .is_err()
            })
            .map(|(key, _)| key.clone()),
        problem: "unsupported transport field or invalid value",
    })?;
    let filter = Filter::parse(obj)?;
    let endpoint = match (decl.command, decl.url, decl.transport.as_deref()) {
        (Some(command), None, None | Some("stdio")) if !command.is_empty() => {
            let program = PathBuf::from(command);
            validate_command_line(&program, &decl.args)?;
            if decl.env.values().any(|value| value.contains('\0')) {
                return Err(ServerError::in_field(
                    "env",
                    "env values must not contain a NUL byte",
                ));
            }
            Endpoint::Stdio {
                program,
                args: decl.args.into_iter().map(Into::into).collect(),
                cwd: cwd.to_owned(),
                secrets: secrets.clone(),
            }
        }
        (None, Some(url), None | Some("http")) if decl.env.is_empty() && decl.args.is_empty() => {
            Endpoint::Http(url.map_err(ServerError::Endpoint)?)
        }
        _ => {
            return Err(ServerError::declaration(
                "expected one stdio command or one Streamable HTTP URL",
            ));
        }
    };
    Ok(Some(Server {
        endpoint,
        env: decl.env,
        filter,
    }))
}

struct Filtered {
    source: McpSource,
    filter: Filter,
}

#[async_trait]
impl ToolSource for Filtered {
    async fn list(&self) -> Result<Vec<ToolDefinition>, ToolError> {
        Ok(self.list_with_snapshot().await?.tools)
    }
    async fn list_with_snapshot(&self) -> Result<SourceListing, ToolError> {
        self.source.listing(|name| self.filter.permits(name)).await
    }
    async fn call(
        &self,
        name: &str,
        ctx: &ToolContext,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        if !self.filter.permits(name) {
            return Err(ToolError::permission_denied("MCP tool is disabled"));
        }
        self.source.call(name, ctx, args).await
    }
    fn subscribe(&self) -> Option<watch::Receiver<()>> {
        self.source.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::{collection::btree_set, option, prelude::*};
    use serde_json::json;
    use verona_config::load::Loader;
    use verona_testkit::checkout::config_root;

    fn chain(error: &(dyn std::error::Error + 'static)) -> String {
        ErrorChain::new(error).to_string()
    }

    #[test]
    fn discovery_obeys_layer_authority_and_ignores_unapproved_documents_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("checkout");
        std::fs::create_dir_all(root.join(".verona")).unwrap();
        std::fs::write(root.join(".mcp.json"), b"bad JSON with PRIVATE-SENTINEL").unwrap();
        let user = dir.path().join("user.toml");
        std::fs::write(&user, "[mcp.servers.local]\ncommand='host-program'\n").unwrap();
        std::fs::write(
            root.join(".verona/config.toml"),
            "[mcp.servers.local]\ncommand='project-program'\n",
        )
        .unwrap();
        let state = dir.path().join(".claude.json");
        std::fs::write(&state, json!({"mcpServers":{"global":{"command":"host"}}, "projects":{(root.to_str().unwrap()):{"mcpServers":{"own":{"command":"host"}}}, "elsewhere":{"mcpServers":{"unrelated":{"command":"other"}}}}}).to_string()).unwrap();
        let mut config = Loader::new()
            .user_file(user)
            .project_root(&config_root(&root))
            .load()
            .unwrap();
        let discover = |config: &Config, imports| {
            Servers::discover(
                config,
                &config_root(&root),
                dir.path(),
                imports,
                Some(&state),
                &SecretEnvironment::default(),
            )
        };
        let servers = discover(&config, true).unwrap();
        assert_eq!(
            servers.names().collect::<Vec<_>>(),
            ["global", "local", "own"]
        );
        let Endpoint::Stdio { program, cwd, .. } = &servers.0["local"].endpoint else {
            panic!("stdio")
        };
        assert_eq!(program, Path::new("host-program"));
        assert_eq!(cwd, dir.path());
        config.set_workspace_trusted(true);
        let err = discover(&config, true).unwrap_err();
        assert!(
            matches!(
                &err,
                ServersError::Manifest { path, source: ManifestError::InvalidJson { line: 1 } }
                    if *path == root.join(".mcp.json")
            ),
            "{err:?}"
        );
        assert_eq!(
            chain(&err),
            format!(
                "reading MCP manifest {}: invalid MCP JSON on line 1",
                root.join(".mcp.json").display()
            )
        );
        let servers = discover(&config, false).unwrap();
        let Endpoint::Stdio { program, cwd, .. } = &servers.0["local"].endpoint else {
            panic!("stdio")
        };
        assert_eq!(program, Path::new("project-program"));
        assert_eq!(cwd, &root);
    }

    #[test]
    fn active_http_declarations_name_the_url_key_and_never_its_value() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let user = root.join("user.toml");
        let config = |url: &str, enabled: bool| {
            std::fs::write(
                &user,
                format!("[mcp.servers.docs]\nurl='{url}'\nenabled={enabled}\n"),
            )
            .unwrap();
            Loader::new()
                .user_file(&user)
                .project_root(&config_root(root))
                .load()
                .unwrap()
        };
        let discover = |config: &Config| {
            Servers::discover(
                config,
                &config_root(root),
                root,
                false,
                None,
                &SecretEnvironment::default(),
            )
        };
        let secret = "https://user:private@example.invalid/mcp";
        assert_eq!(discover(&config(secret, false)).unwrap().names().count(), 0);
        let bad = config(secret, true);
        let failure = chain(&discover(&bad).unwrap_err());
        let place = format!("{}:2:1 (user layer): ", user.display());
        let named = format!("{place}invalid MCP server setting mcp.servers.docs.url: ");
        assert!(failure.starts_with(&named), "{failure}");
        assert!(failure.contains("user name or password"), "{failure}");
        assert!(!failure.contains("private"), "{failure}");
        let inspection = Servers::inspect(&bad, &config_root(root), root, false, None).unwrap();
        let error = inspection.servers["docs"].enabled.as_ref().unwrap_err();
        assert_eq!(ErrorChain::new(error).to_string(), failure);
        assert!(!format!("{inspection:?}").contains("private"));
        std::fs::write(&user, "[mcp.servers.docs]\nurl=['private']\n").unwrap();
        let malformed = Loader::new()
            .user_file(&user)
            .project_root(&config_root(root))
            .load()
            .unwrap();
        let failure = chain(&discover(&malformed).unwrap_err());
        assert!(failure.contains("mcp.servers.docs.url"), "{failure}");
        assert!(failure.contains("URL string"), "{failure}");
        assert!(!failure.contains("private"), "{failure}");
        let url = "http://example.invalid/mcp?private=1#private";
        let servers = discover(&config(url, true)).unwrap();
        let Endpoint::Http(endpoint) = &servers.0["docs"].endpoint else {
            panic!("HTTP endpoint");
        };
        assert_eq!(endpoint.as_str(), url);
        assert!(!format!("{:?}", servers.0["docs"].endpoint).contains("private"));
    }

    #[test]
    fn validate_transports_and_keep_secret_literals_out_of_diagnostics() {
        let secret = "PRIVATE-SENTINEL";
        for declaration in [
            json!({"url":"file:///bad"}),
            json!({"url":format!("https://user:{secret}@example.com")}),
            json!({"command":"stdio","url":"https://example.com"}),
            json!({"command":"stdio","env":[secret]}),
            json!({"command":"stdio","type":"sse"}),
            json!({"enabled":secret}),
            json!({"url":"https://example.com","headers":{"authorization":secret}}),
        ] {
            let result = server(
                Path::new("/"),
                declaration.as_object().unwrap(),
                &SecretEnvironment::default(),
            );
            let err = result.err().expect("invalid transport rejected");
            assert!(!format!("{err:#}").contains(secret));
        }
    }

    #[test]
    fn a_nul_in_a_command_line_rejects_the_declaration_and_names_the_field() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (user, manifest) = (root.join("user.toml"), root.join(PROJECT_MCP_MANIFEST));
        let load = || {
            let mut config = Loader::new()
                .user_file(&user)
                .project_root(&config_root(root))
                .load()
                .unwrap();
            config.set_workspace_trusted(true);
            config
        };
        let discover = |config: &Config| {
            let secrets = SecretEnvironment::default();
            Servers::discover(config, &config_root(root), root, true, None, &secrets)
        };
        for (field, native, project) in [
            (
                "command",
                r#"command = "PRIVATE\u0000SENTINEL""#,
                json!({"command":"PRIVATE\0SENTINEL"}),
            ),
            (
                "args",
                r#"command = "notes"
args = ["serve", "PRIVATE\u0000SENTINEL"]"#,
                json!({"command":"notes","args":["serve","PRIVATE\0SENTINEL"]}),
            ),
        ] {
            let native = format!("[mcp.servers.notes]\n{native}\n");
            let project = json!({"mcpServers":{"notes":project}}).to_string();
            let problem = format!("{field} must not contain a NUL byte");
            let line = if field == "command" { 2 } else { 3 };
            for (settings, imports, place) in [
                (
                    native.as_str(),
                    r#"{"mcpServers":{}}"#,
                    format!(
                        "{}:{line}:1 (user layer): invalid MCP server setting mcp.servers",
                        user.display()
                    ),
                ),
                (
                    "",
                    project.as_str(),
                    format!(
                        "{}: invalid MCP server setting mcpServers",
                        manifest.display()
                    ),
                ),
            ] {
                std::fs::write(&user, settings).unwrap();
                std::fs::write(&manifest, imports).unwrap();
                let config = load();
                let failure = chain(&discover(&config).unwrap_err());
                assert_eq!(failure, format!("{place}.notes.{field}: {problem}"));
                let inspection =
                    Servers::inspect(&config, &config_root(root), root, true, None).unwrap();
                let error = inspection.servers["notes"].enabled.as_ref().unwrap_err();
                assert_eq!(ErrorChain::new(error).to_string(), failure);
                assert!(!format!("{inspection:?}").contains("SENTINEL"));
            }
            // A disabled server never starts, so its command line is not checked.
            std::fs::write(&user, format!("{native}enabled = false\n")).unwrap();
            std::fs::write(&manifest, r#"{"mcpServers":{}}"#).unwrap();
            assert_eq!(discover(&load()).unwrap().names().count(), 0);
        }
    }

    #[test]
    fn an_invalid_variable_rejects_the_declaration_without_quoting_it() {
        const NAME: &str = "unsupported transport field or invalid value";
        const VALUE: &str = "env values must not contain a NUL byte";

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (user, manifest) = (root.join("user.toml"), root.join(PROJECT_MCP_MANIFEST));
        for (name, value, refused) in [
            ("ANTHROPIC_API_KEY=x", "SENTINEL", Some(NAME)),
            ("", "SENTINEL", Some(NAME)),
            ("NOTES\0", "SENTINEL", Some(NAME)),
            ("NOTES", "SENTINEL\0", Some(VALUE)),
            ("MY.VAR", "a=b", None),
        ] {
            // A JSON string is a TOML string too.
            let (key, text) = (json!(name), json!(value));
            let native =
                format!("[mcp.servers.notes]\ncommand = 'notes'\nenv = {{ {key} = {text} }}\n");
            let project = json!({"mcpServers":{"notes":{"command":"notes","env":{name:value}}}});
            for (settings, imports, place) in [
                (
                    native,
                    json!({"mcpServers":{}}),
                    format!(
                        "{}:3:1 (user layer): invalid MCP server setting mcp.servers",
                        user.display()
                    ),
                ),
                (
                    String::new(),
                    project,
                    format!(
                        "{}: invalid MCP server setting mcpServers",
                        manifest.display()
                    ),
                ),
            ] {
                std::fs::write(&user, settings).unwrap();
                std::fs::write(&manifest, imports.to_string()).unwrap();
                let mut config = Loader::new()
                    .user_file(&user)
                    .project_root(&config_root(root))
                    .load()
                    .unwrap();
                config.set_workspace_trusted(true);
                let secrets = SecretEnvironment::default();
                let servers =
                    Servers::discover(&config, &config_root(root), root, true, None, &secrets);
                let inspection =
                    Servers::inspect(&config, &config_root(root), root, true, None).unwrap();
                let inspected = inspection.servers["notes"].enabled.as_ref();
                let Some(expected) = refused else {
                    let env = &servers.unwrap().0["notes"].env;
                    assert_eq!(env.get(name).map(String::as_str), Some(value));
                    assert!(inspected.unwrap());
                    continue;
                };
                let expected = format!("{place}.notes.env: {expected}");
                assert_eq!(chain(&servers.unwrap_err()), expected);
                let error = inspected.unwrap_err();
                assert_eq!(ErrorChain::new(error).to_string(), expected);
                assert!(!format!("{inspection:?}").contains("SENTINEL"));
            }
        }
    }

    #[test]
    fn inspection_and_discovery_apply_the_same_enablement_rule() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let manifest = root.join(".mcp.json");
        let mut config = Loader::new()
            .project_root(&config_root(root))
            .load()
            .unwrap();
        config.set_workspace_trusted(true);
        for (declaration, expected) in [
            (json!({"command":"a","enabled":false}), Enablement::Disabled),
            (json!({"command":"a","disabled":true}), Enablement::Disabled),
            (
                json!({"command":"a","enabled":"no"}),
                Enablement::Invalid("enabled"),
            ),
            (
                json!({"command":"a","disabled":null}),
                Enablement::Invalid("disabled"),
            ),
            (json!({"command":"a","enabled":true}), Enablement::Enabled),
            (json!({"command":"a"}), Enablement::Enabled),
        ] {
            let text = json!({"mcpServers":{"x":declaration}}).to_string();
            std::fs::write(&manifest, text).unwrap();
            let declared = inspect_project_manifest(&manifest).unwrap().unwrap();
            assert_eq!(
                declared,
                [DeclaredServer {
                    name: "x".into(),
                    enablement: expected,
                }],
                "{declaration}"
            );
            let discovered = Servers::discover(
                &config,
                &config_root(root),
                root,
                true,
                None,
                &SecretEnvironment::default(),
            )
            .map(|servers| servers.names().map(str::to_owned).collect::<Vec<_>>());
            match expected {
                Enablement::Enabled => assert_eq!(discovered.unwrap(), ["x"]),
                Enablement::Disabled => assert_eq!(discovered.unwrap(), Vec::<String>::new()),
                Enablement::Invalid(flag) => {
                    let error = chain(&discovered.unwrap_err());
                    let key = format!("setting mcpServers.x.{flag}: ");
                    assert!(error.contains(&key), "{error}");
                }
            }
        }
    }

    #[test]
    fn effective_inspection_and_startup_share_native_flags_and_import_precedence() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let user = root.join("user.toml");
        let state = root.join(".claude.json");
        std::fs::write(
            &state,
            r#"{"mcpServers":{"x":{"command":"state","disabled":true},"only":{"command":"state"}}}"#,
        ).unwrap();
        std::fs::write(
            root.join(".mcp.json"),
            r#"{"mcpServers":{"x":{"command":"project","env":{"TEST":"PRIVATE-SENTINEL"}}}}"#,
        )
        .unwrap();
        for (declaration, source, expected) in [
            (
                "command='a'\ndisabled=true",
                ServerSource::Native,
                Some(false),
            ),
            ("command='a'\nenabled='no'", ServerSource::Native, None),
            ("enabled=false", ServerSource::Project, Some(false)),
            (
                "enabled_tools=['search']",
                ServerSource::Project,
                Some(true),
            ),
            ("enabled='no'", ServerSource::Project, None),
        ] {
            std::fs::write(&user, format!("[mcp.servers.x]\n{declaration}\n")).unwrap();
            let mut config = Loader::new()
                .user_file(&user)
                .project_root(&config_root(root))
                .load()
                .unwrap();
            config.set_workspace_trusted(true);
            let inspection =
                Servers::inspect(&config, &config_root(root), root, true, Some(&state)).unwrap();
            assert_eq!(inspection.servers.len(), 2);
            assert_eq!(inspection.servers["only"].source, ServerSource::ClaudeState);
            assert!(!format!("{inspection:?}").contains("PRIVATE-SENTINEL"));
            let x = &inspection.servers["x"];
            assert_eq!(x.source, source, "{declaration}");
            assert!(x.approved);
            let discovered = Servers::discover(
                &config,
                &config_root(root),
                root,
                true,
                Some(&state),
                &SecretEnvironment::default(),
            );
            if let Some(enabled) = expected {
                assert_eq!(x.enabled.as_ref().unwrap(), &enabled);
                assert_eq!(discovered.unwrap().names().any(|n| n == "x"), enabled);
            } else {
                let line = declaration.lines().count() + 1;
                let expected = format!(
                    "{}:{line}:1 (user layer): invalid MCP server setting \
                     mcp.servers.x.enabled: enablement must be a boolean",
                    user.display()
                );
                let error = x.enabled.as_ref().unwrap_err();
                assert_eq!(ErrorChain::new(error).to_string(), expected);
                assert_eq!(chain(&discovered.unwrap_err()), expected);
            }
        }
    }

    /// Discovery and inspection name the same key, file and line (#1472).
    #[test]
    fn an_invalid_declaration_is_located_in_the_file_that_supplies_it() {
        const SENTINEL: &str = "PRIVATE-SENTINEL";
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join(".verona")).unwrap();
        let (user, local) = (root.join("user.toml"), root.join(".verona/config.toml"));
        let (manifest, state) = (root.join(PROJECT_MCP_MANIFEST), root.join(".claude.json"));
        let user_at = |line| format!("{}:{line} (user layer)", user.display());
        let project_at = |line| format!("{}:{line} (project layer)", local.display());
        let shared = "[mcp.servers.x]\ncommand='a'\n";
        for (native, checkout, project, expected) in [
            // The value that wins decides, also below another one of its table.
            (
                format!("{shared}args=[1]\n"),
                "mcp.servers.x.command='b'",
                "",
                format!("{}: @mcp.servers.x.args", user_at("3:1")),
            ),
            (
                shared.to_owned(),
                "mcp.servers.x.headers={a='PRIVATE-SENTINEL'}",
                "",
                format!("{}: @mcp.servers.x.headers", project_at("1:15")),
            ),
            // No single field is wrong, so the highest layer with the table is named.
            (
                shared.to_owned(),
                "\nmcp.servers.x.url='https://PRIVATE-SENTINEL.invalid'",
                "",
                format!("{}: @mcp.servers.x", project_at("2:13")),
            ),
            (
                "mcp.servers.x='PRIVATE-SENTINEL'".to_owned(),
                "",
                "",
                format!("{}: @mcp.servers.x", user_at("1:13")),
            ),
            // A date is no table, though it becomes a JSON object.
            (
                "mcp.servers.x=2026-12-25".to_owned(),
                "",
                "",
                format!("{}: @mcp.servers.x", user_at("1:13")),
            ),
            // The settings change only a filter of a server in a JSON file.
            (
                "mcp.servers.x.enabled_tools='PRIVATE-SENTINEL'".to_owned(),
                "",
                r#"{"command":"a"}"#,
                format!("{}: @mcp.servers.x.enabled_tools", user_at("1:15")),
            ),
            (
                "mcp.servers.x.enabled=true".to_owned(),
                "",
                r#"{"command":"a","type":["PRIVATE-SENTINEL"]}"#,
                format!("{}: @mcpServers.x.type", manifest.display()),
            ),
            (
                "mcp.servers.x.args=['PRIVATE-SENTINEL']".to_owned(),
                "",
                r#"{"command":"a"}"#,
                format!("{}: @mcp.servers.x.args", user_at("1:15")),
            ),
        ] {
            std::fs::write(&user, &native).unwrap();
            std::fs::write(&local, checkout).unwrap();
            let expected = expected.replace('@', "invalid MCP server setting ");
            // The user's state file declares the server too, or the checkout does.
            let files = if project.is_empty() { 1 } else { 2 };
            for (file, other) in [(&manifest, &state), (&state, &manifest)]
                .into_iter()
                .take(files)
            {
                let servers = if project.is_empty() { "" } else { r#""x":"# };
                let text = format!("{{\"mcpServers\":{{{servers}{project}}}}}");
                std::fs::write(file, text).unwrap();
                std::fs::write(other, r#"{"mcpServers":{}}"#).unwrap();
                let expected =
                    expected.replace(&manifest.display().to_string(), &file.display().to_string());
                let mut config = Loader::new()
                    .user_file(&user)
                    .project_root(&config_root(root))
                    .load()
                    .unwrap();
                config.set_workspace_trusted(true);
                let (at, state) = (config_root(root), Some(state.as_path()));
                let secrets = SecretEnvironment::default();
                let error =
                    Servers::discover(&config, &at, root, true, state, &secrets).unwrap_err();
                let shown = chain(&error);
                assert!(
                    shown.starts_with(&format!("{expected}: ")),
                    "{expected}\n{shown}"
                );
                assert!(!format!("{shown}{error:?}").contains(SENTINEL), "{error:?}");
                let inspection = Servers::inspect(&config, &at, root, true, state).unwrap();
                let error = inspection.servers["x"].enabled.as_ref().unwrap_err();
                assert_eq!(ErrorChain::new(error).to_string(), shown);
            }
        }
    }

    #[test]
    fn a_missing_table_of_servers_is_located_and_an_unapproved_one_is_kept_apart() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join(".verona")).unwrap();
        let (user, local) = (root.join("user.toml"), root.join(".verona/config.toml"));
        for (settings, key, column) in [("mcp.servers=3", "mcp.servers", 5), ("[mcp]", "mcp", 2)] {
            for (host, trusted) in [(true, false), (false, true), (false, false)] {
                std::fs::write(&user, if host { settings } else { "" }).unwrap();
                std::fs::write(&local, if host { "" } else { settings }).unwrap();
                let mut config = Loader::new()
                    .user_file(&user)
                    .project_root(&config_root(root))
                    .load()
                    .unwrap();
                config.set_workspace_trusted(trusted);
                let at = config_root(root);
                let secrets = SecretEnvironment::default();
                let discovered = Servers::discover(&config, &at, root, false, None, &secrets);
                let inspection = Servers::inspect(&config, &at, root, false, None).unwrap();
                let (file, layer) = if host {
                    (&user, "user")
                } else {
                    (&local, "project")
                };
                let expected = format!(
                    "{}:1:{column} ({layer} layer): key `{key}`: expected a ",
                    file.display()
                );
                if host || trusted {
                    let error = chain(&discovered.unwrap_err());
                    assert!(error.starts_with(&expected), "{error}");
                    assert_eq!(inspection.configuration.unwrap_err().to_string(), error);
                } else {
                    assert_eq!(discovered.unwrap().names().count(), 0);
                    inspection.configuration.unwrap();
                    let error = inspection.pending_configuration.unwrap_err().to_string();
                    assert!(error.starts_with(&expected), "{error}");
                }
            }
        }
    }

    #[test]
    fn inspection_never_masks_an_approved_source_with_an_untrusted_one() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let state = root.join(".claude.json");
        std::fs::write(&state, r#"{"mcpServers":{"x":{"command":"host"}}}"#).unwrap();
        std::fs::write(
            root.join(".mcp.json"),
            r#"{"mcpServers":{"x":{"disabled":true},"pending":{"command":"untrusted"}}}"#,
        )
        .unwrap();
        let config = Loader::new()
            .project_root(&config_root(root))
            .load()
            .unwrap();
        let inspected =
            Servers::inspect(&config, &config_root(root), root, true, Some(&state)).unwrap();
        assert!(inspected.servers["x"].approved);
        assert_eq!(inspected.servers["x"].source, ServerSource::ClaudeState);
        assert!(matches!(inspected.servers["x"].enabled, Ok(true)));
        assert!(!inspected.servers["pending"].approved);
        let active = Servers::discover(
            &config,
            &config_root(root),
            root,
            true,
            Some(&state),
            &SecretEnvironment::default(),
        )
        .unwrap();
        assert_eq!(active.names().collect::<Vec<_>>(), ["x"]);
        let disabled = Servers::inspect(&config, &config_root(root), root, false, None).unwrap();
        assert!(disabled.servers.is_empty());
    }

    /// What startup and the diagnostics make of the server `lab` for the user's
    /// settings, the checkout's settings, its `.mcp.json` and Claude's state file.
    struct Lab {
        dir: tempfile::TempDir,
        config: Config,
    }

    impl Lab {
        fn new([user, checkout, project, state]: [&str; 4], trusted: bool) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            std::fs::create_dir(root.join(".verona")).unwrap();
            std::fs::write(root.join("user.toml"), user).unwrap();
            std::fs::write(root.join(".verona/config.toml"), checkout).unwrap();
            for (file, declaration) in [(PROJECT_MCP_MANIFEST, project), (".claude.json", state)] {
                if !declaration.is_empty() {
                    let text = format!("{{\"mcpServers\":{{\"lab\":{declaration}}}}}");
                    std::fs::write(root.join(file), text).unwrap();
                }
            }
            let mut config = Loader::new()
                .user_file(root.join("user.toml"))
                .project_root(&config_root(root))
                .load()
                .unwrap();
            config.set_workspace_trusted(trusted);
            Self { dir, config }
        }

        fn discover(&self) -> Result<Servers, ServersError> {
            let (root, secrets) = (self.dir.path(), SecretEnvironment::default());
            let state = root.join(".claude.json");
            let at = config_root(root);
            Servers::discover(&self.config, &at, root, true, Some(&state), &secrets)
        }

        fn inspect(&self) -> Inspection {
            let root = self.dir.path();
            let state = root.join(".claude.json");
            Servers::inspect(&self.config, &config_root(root), root, true, Some(&state)).unwrap()
        }
    }

    /// The user's filter stops no session while its server is missing, and it
    /// applies as soon as the server is there (#1512).
    #[test]
    fn a_filter_waits_for_its_server_and_then_applies() {
        const FILTER: &str = "mcp.servers.lab.enabled_tools=['search']";
        const JSON: &str = r#"{"command":"a"}"#;
        const NATIVE: &str = "mcp.servers.lab.command='a'";
        for (sources, trusted, declared) in [
            (["", "", ""], false, None),
            (["", "", ""], true, None),
            (["", JSON, ""], false, Some((ServerSource::Project, false))),
            (["", JSON, ""], true, Some((ServerSource::Project, true))),
            ([NATIVE, "", ""], false, Some((ServerSource::Native, false))),
            ([NATIVE, "", ""], true, Some((ServerSource::Native, true))),
            (
                ["", "", JSON],
                false,
                Some((ServerSource::ClaudeState, true)),
            ),
            (
                ["", "", JSON],
                true,
                Some((ServerSource::ClaudeState, true)),
            ),
        ] {
            let case = format!("{sources:?} trusted: {trusted}");
            let [checkout, project, state] = sources;
            let lab = Lab::new([FILTER, checkout, project, state], trusted);
            let servers = lab.discover().unwrap().0;
            let inspection = lab.inspect();
            if let Some((source, approved)) = declared {
                assert_eq!(servers.contains_key("lab"), approved, "{case}");
                if approved {
                    let filter = &servers["lab"].filter;
                    assert!(
                        filter.permits("search") && !filter.permits("write"),
                        "{case}"
                    );
                }
                let shown = &inspection.servers["lab"];
                assert_eq!((shown.source, shown.approved), (source, approved), "{case}");
                assert!(matches!(shown.enabled, Ok(true)), "{case}");
                assert!(inspection.unmatched.is_empty(), "{case}");
            } else {
                assert!(
                    servers.is_empty() && inspection.servers.is_empty(),
                    "{case}"
                );
                assert_eq!(
                    inspection.unmatched["lab"].to_string(),
                    format!(
                        "{}:1:13 (user layer): mcp.servers.lab has no command or url, \
                         and no MCP server in use has this name",
                        lab.dir.path().join("user.toml").display()
                    )
                );
            }
        }
    }

    #[test]
    fn an_entry_without_a_server_is_still_checked() {
        for (entry, field) in [
            ("{}", None),
            ("{enabled=false,enabled_tools='PRIVATE-SENTINEL'}", None),
            ("{enabled='PRIVATE-SENTINEL'}", Some(".enabled")),
            ("{enabled_tools='PRIVATE-SENTINEL'}", Some(".enabled_tools")),
            ("{disabled_tools=[1]}", Some(".disabled_tools")),
            ("{args=['PRIVATE-SENTINEL']}", Some(".args")),
        ] {
            // The same declaration, which awaits approval, does not hide the error.
            for project in ["", r#"{"command":"a","disabled":true}"#] {
                let user = format!("mcp.servers.lab={entry}");
                let lab = Lab::new([&user, "", project, ""], false);
                let (discovered, inspection) = (lab.discover(), lab.inspect());
                assert!(!format!("{discovered:?}{inspection:?}").contains("SENTINEL"));
                if let Some(field) = field {
                    let error = chain(&discovered.unwrap_err());
                    let key = format!("setting mcp.servers.lab{field}: ");
                    assert!(error.contains(&key), "{error}");
                    let shown = &inspection.servers["lab"];
                    let reason = ErrorChain::new(shown.enabled.as_ref().unwrap_err()).to_string();
                    assert_eq!((shown.approved, reason), (true, error));
                    assert!(inspection.unmatched.is_empty());
                } else {
                    assert_eq!(discovered.unwrap().names().count(), 0);
                    let unmatched = inspection.unmatched.contains_key("lab");
                    assert_eq!(unmatched, project.is_empty(), "{entry}");
                }
            }
        }
        // No server can have this name, so the entry can never apply.
        let user = "mcp.servers.'my lab'.enabled=false";
        let lab = Lab::new([user, "", "", ""], false);
        let error = chain(&lab.discover().unwrap_err());
        assert!(error.contains("a namespace may contain only"), "{error}");
        let inspection = lab.inspect();
        assert!(inspection.servers["my lab"].enabled.is_err());
        assert!(inspection.unmatched.is_empty());
    }

    #[test]
    fn an_unapproved_checkout_cannot_filter_or_turn_off_a_server_of_the_user() {
        const NATIVE: &str = "mcp.servers.lab.command='a'";
        for (user, state) in [(NATIVE, ""), ("", r#"{"command":"a"}"#)] {
            for entry in ["enabled=false", "enabled_tools=[]", "enabled='no'"] {
                let checkout = format!("[mcp.servers.lab]\n{entry}\n[mcp.servers.other]\n");
                let lab = Lab::new([user, &checkout, "", state], false);
                let servers = lab.discover().unwrap().0;
                assert_eq!(
                    servers
                        .keys()
                        .map(ToolNamespace::as_str)
                        .collect::<Vec<_>>(),
                    ["lab"]
                );
                assert!(servers["lab"].filter.permits("search"), "{entry}");
                let inspection = lab.inspect();
                let shown = &inspection.servers["lab"];
                assert!(shown.approved && matches!(shown.enabled, Ok(true)));
                // Only the entry without a server is left, with its own file.
                assert_eq!(inspection.unmatched.keys().collect::<Vec<_>>(), ["other"]);
                let at = lab.dir.path().join(".verona/config.toml");
                assert!(
                    inspection.unmatched["other"]
                        .to_string()
                        .starts_with(&format!("{}:3:14 (project layer): ", at.display()))
                );
            }
        }
    }

    /// Before the approval, inspection gives the error that then stops each
    /// session, and nothing about the user's server changes (#1517).
    #[test]
    fn a_pending_error_for_a_server_of_the_user_is_kept_apart_from_it() {
        const NATIVE: &str = "mcp.servers.lab.command='a'";
        const JSON: &str = r#"{"command":"a"}"#;
        const FLAG: &str = "mcp.servers.lab.enabled='PRIVATE-SENTINEL'";
        const CHECKOUT: &str = ".verona/config.toml:1:";
        let off = "mcp.servers.lab={command='a',enabled=false}";
        let filter = "mcp.servers.lab.enabled_tools='PRIVATE-SENTINEL'";
        let args = "mcp.servers.lab.args='PRIVATE-SENTINEL'";
        let url = "mcp.servers.lab.url='https://PRIVATE-SENTINEL.invalid'";
        let on = "mcp.servers.lab.enabled=true";
        let project = r#"{"command":"a","enabled":"PRIVATE-SENTINEL"}"#;
        let bad_url = r#"{"url":"PRIVATE-SENTINEL","disabled":true}"#;
        let two = "mcp.servers.lab={command='a',enabled='PRIVATE-SENTINEL'}";
        let both = "mcp.servers.lab={command='PRIVATE-SENTINEL',url='https://a.invalid'}";
        let env = "mcp.servers.lab={command='a',env={A=\"PRIVATE-SENTINEL\\u0000\"}}";
        for (files, enabled, expected) in [
            (
                [NATIVE, FLAG, "", ""],
                Some(true),
                Some((CHECKOUT, ".enabled")),
            ),
            (
                [off, FLAG, "", ""],
                Some(false),
                Some((CHECKOUT, ".enabled")),
            ),
            (
                [NATIVE, filter, "", ""],
                Some(true),
                Some((CHECKOUT, ".enabled_tools")),
            ),
            (
                [NATIVE, args, "", ""],
                Some(true),
                Some((CHECKOUT, ".args")),
            ),
            ([NATIVE, url, "", ""], Some(true), Some((CHECKOUT, ""))),
            (
                ["", FLAG, "", JSON],
                Some(true),
                Some((CHECKOUT, ".enabled")),
            ),
            (["", args, "", JSON], Some(true), Some((CHECKOUT, ".args"))),
            (
                ["", "", project, JSON],
                Some(true),
                Some((".mcp.json", ".enabled")),
            ),
            // The checkout turns on a server that the user has off.
            (
                ["", on, "", bad_url],
                Some(false),
                Some((".claude.json", ".url")),
            ),
            // The server is invalid already, and the checkout's error is another one.
            ([two, FLAG, "", ""], None, Some((CHECKOUT, ".enabled"))),
            // The user's own error is not one of the checkout.
            (
                [two, "mcp.servers.lab.enabled_tools=[]", "", ""],
                None,
                None,
            ),
            // Nor is it if a valid field of the checkout moves the place of the table.
            ([both, on, "", ""], None, None),
            ([env, "mcp.servers.lab.env.B='b'", "", ""], None, None),
            // The user's file and the one of the checkout have the same error.
            (
                ["", "", project, project],
                None,
                Some((".mcp.json", ".enabled")),
            ),
            // What a session leaves out stops none.
            ([NATIVE, "", project, ""], Some(true), None),
            ([on, "", project, JSON], Some(true), None),
            ([NATIVE, on, "", ""], Some(true), None),
        ] {
            let mut lab = Lab::new(files, false);
            let started = lab.discover().map(|servers| servers.names().count());
            let inspection = lab.inspect();
            let shown = &inspection.servers["lab"];
            assert!(shown.approved, "{files:?}");
            assert_eq!(shown.enabled.as_ref().ok(), enabled.as_ref(), "{files:?}");
            assert_eq!(started.ok(), enabled.map(usize::from), "{files:?}");
            assert_eq!(inspection.servers.len(), 1, "{files:?}");
            assert!(!format!("{inspection:?}").contains("SENTINEL"), "{files:?}");
            let pending = inspection
                .pending_errors
                .get("lab")
                .map(|error| ErrorChain::new(error).to_string());

            lab.config.set_workspace_trusted(true);
            let after = lab.discover().map_err(|error| chain(&error));
            assert!(lab.inspect().pending_errors.is_empty(), "{files:?}");
            if let Some((file, field)) = expected {
                let pending = pending.unwrap();
                assert!(!pending.contains("SENTINEL"), "{pending}");
                assert!(pending.contains(file), "{pending}");
                assert!(pending.contains(&format!(".lab{field}: ")), "{pending}");
                assert_eq!(after.unwrap_err(), pending);
            } else {
                assert_eq!(pending, None, "{files:?}");
                assert_eq!(after.is_ok(), enabled.is_some(), "{files:?}");
            }
        }
    }

    #[test]
    fn a_pending_error_takes_the_checkouts_own_switches_into_account() {
        // The checkout turns the files of Claude off, so its flag has no server.
        let state = r#"{"url":"PRIVATE-SENTINEL","disabled":true}"#;
        let lab = Lab::new(["", "mcp.servers.lab.enabled=true", "", state], false);
        assert_eq!(lab.inspect().pending_errors.len(), 1);
        let (root, file) = (lab.dir.path(), lab.dir.path().join(".claude.json"));
        let inspection =
            Servers::inspect(&lab.config, &config_root(root), root, false, Some(&file)).unwrap();
        assert!(inspection.servers["lab"].approved && inspection.pending_errors.is_empty());

        // Without a table of servers there is one error, and it is the table's.
        let state = r#"{"command":"a","enabled":"PRIVATE-SENTINEL"}"#;
        let user = "mcp.servers.lab.enabled=true";
        let lab = Lab::new([user, "mcp.servers=3", "", state], false);
        let inspection = lab.inspect();
        assert!(matches!(inspection.servers["lab"].enabled, Ok(true)));
        assert!(inspection.pending_configuration.is_err() && inspection.pending_errors.is_empty());
    }

    #[test]
    fn claude_state_inspection_reads_user_and_current_project_entries_only() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join(".claude.json");
        let project = dir.path().join("checkout");
        assert!(
            inspect_claude_state(&state, &config_root(&project))
                .unwrap()
                .is_none()
        );
        std::fs::write(&state, json!({
            "mcpServers":{"shared":{"command":"a","token":"PRIVATE-SENTINEL"},"own":{"command":"a"}},
            "projects":{
                (project.to_str().unwrap()):{"mcpServers":{"own":{"command":"a","disabled":true}}},
                "/elsewhere":{"mcpServers":{"foreign":{"command":"a"}}}
            }
        }).to_string()).unwrap();
        let declared = inspect_claude_state(&state, &config_root(&project))
            .unwrap()
            .unwrap();
        let summary: Vec<_> = declared
            .iter()
            .map(|server| (server.name.as_str(), server.enablement))
            .collect();
        assert_eq!(
            summary,
            [
                ("own", Enablement::Disabled),
                ("shared", Enablement::Enabled)
            ]
        );
    }

    #[test]
    fn a_line_break_in_a_server_name_cannot_add_a_line_to_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let (root, user) = (dir.path(), dir.path().join("user.toml"));
        for (declaration, expected) in [
            (
                "command = 'notes'",
                r#"mcp.servers."a\nb\u001B": invalid tool name `a\nb\u001B`: a namespace may"#,
            ),
            (
                "args = []",
                r#"mcp.servers."a\nb\u001B".args: a transport override for a\nb\u001B requires"#,
            ),
        ] {
            let settings = format!("[mcp.servers.\"a\\nb\\u001b\"]\n{declaration}\n");
            std::fs::write(&user, settings).unwrap();
            let config = Loader::new().user_file(&user).load().unwrap();
            let secrets = SecretEnvironment::default();
            let error = Servers::discover(&config, &config_root(root), root, false, None, &secrets)
                .unwrap_err();
            let shown = chain(&error);
            assert!(
                shown.contains(expected) && shown.lines().count() == 1,
                "{shown}"
            );
        }
    }

    #[test]
    fn inspection_reports_rejected_files_without_quoting_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcp.json");
        let sentinel = "PRIVATE-SENTINEL";
        for (text, expected) in [
            (
                format!("{{\n\"x\": {sentinel}\n}}"),
                ManifestError::InvalidJson { line: 2 },
            ),
            (
                json!({"servers":{sentinel:{}}}).to_string(),
                ManifestError::MissingServers,
            ),
            (
                json!({"mcpServers":[sentinel]}).to_string(),
                ManifestError::InvalidServers,
            ),
            (
                json!({"mcpServers":{"x":sentinel}}).to_string(),
                ManifestError::InvalidDeclaration,
            ),
            (
                " ".repeat(usize::try_from(MAX_MANIFEST_BYTES).unwrap()) + "{}",
                ManifestError::TooLarge,
            ),
        ] {
            std::fs::write(&path, &text).unwrap();
            let err = inspect_project_manifest(&path).unwrap_err();
            assert_eq!(err.to_string(), expected.to_string());
            assert!(!format!("{} {err:?}", chain(&err)).contains(sentinel));
        }
        let mut bytes = b"{\"mcpServers\":{\"\xff".to_vec();
        bytes.extend_from_slice(sentinel.as_bytes());
        bytes.extend_from_slice(b"\":{}}}");
        std::fs::write(&path, bytes).unwrap();
        let err = inspect_project_manifest(&path).unwrap_err();
        assert_eq!(
            chain(&err),
            "the file is not UTF-8: invalid utf-8 sequence of 1 bytes from index 16"
        );
        assert!(!format!("{err:?}").contains(sentinel));
        std::fs::remove_file(&path).unwrap();
        assert!(inspect_project_manifest(&path).unwrap().is_none());
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(
            inspect_project_manifest(&path),
            Err(ManifestError::NotAFile)
        ));
    }

    proptest! {
        #[test]
        fn filtered_catalogues_and_dispatch_share_the_same_exact_names(
            allow in option::of(btree_set(0u8..10, 0..8)), deny in btree_set(0u8..10, 0..8), candidate in 0u8..12,
        ) {
            let names = |set: &BTreeSet<u8>| set.iter().map(|n| format!("tool_{n}")).collect::<Vec<_>>();
            let obj = json!({"command":"server", "enabled_tools":allow.as_ref().map(names), "disabled_tools":names(&deny)});
            let decoded = server(Path::new("/"),obj.as_object().unwrap(),&SecretEnvironment::default()).unwrap().unwrap();
            let permitted = allow.as_ref().is_none_or(|set| set.contains(&candidate)) && !deny.contains(&candidate);
            prop_assert_eq!(decoded.filter.permits(&format!("tool_{candidate}")), permitted);
        }
    }
}
