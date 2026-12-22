//! Discover approved MCP servers and mount their filtered catalogues (#231).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use tokio::sync::watch;
use verona_config::{
    layer::{KeyPath, Layer, Origin},
    load::Config,
    schema::MCP,
};
use verona_credentials::environment::SecretEnvironment;
use verona_tools::{
    context::ToolContext,
    registry::{ToolOrigin, ToolRegistry},
    result::{ToolError, ToolResult},
    source::{SourceListing, SourceTrust, ToolSource},
    tool::ToolDefinition,
};
use verona_types::{ByteSize, layout::PROJECT_MCP_MANIFEST};

use verona_types::{HttpEndpoint, InvalidEndpoint, endpoint::McpServerUrl};

use crate::{Endpoint, Lifecycle, McpSource};

type Entries = BTreeMap<String, Result<Entry, ServerError>>;
type Declarations = BTreeMap<String, Map<String, Value>>;

struct Entry {
    cwd: PathBuf,
    source: ServerSource,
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
    /// Whether discovery enables the server, or the failing field's source and error.
    pub enabled: Result<bool, (ServerSource, ServerError)>,
}

/// Offline findings for each source and one effective entry per server.
#[derive(Debug)]
pub struct Inspection {
    /// The declared server count, or `None` if the project manifest is absent.
    pub project: Result<Option<usize>, ManifestError>,
    /// Names in the user and current-project Claude state, before native overrides.
    pub claude_state: Result<Option<Vec<String>>, ManifestError>,
    /// Whether the native settings could be merged.
    pub configuration: Result<(), ServerError>,
    /// Effective servers, including checkout-only candidates awaiting approval.
    pub servers: BTreeMap<String, InspectedServer>,
}

/// The largest MCP manifest or Claude state file, in bytes, that Verona reads.
pub const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;

/// Approved, enabled declarations in stable server-name order. Discovery performs no launches.
#[derive(Default)]
pub struct Servers(BTreeMap<String, Server>);

impl std::fmt::Debug for Servers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.names()).finish()
    }
}

struct Server {
    endpoint: Endpoint,
    env: BTreeMap<String, String>,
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
        root: &Path,
        host_dir: &Path,
        claude_project: bool,
        claude_state: Option<&Path>,
        secrets: &SecretEnvironment,
    ) -> Result<Self> {
        let state = if let Some(path) = claude_state {
            read_claude_state(path, root)
                .with_context(|| reading(path))?
                .map(|declarations| (path, declarations))
        } else {
            None
        };
        let project = if claude_project && config.workspace_trusted() {
            let path = root.join(PROJECT_MCP_MANIFEST);
            read_project_manifest(&path).with_context(|| reading(&path))?
        } else {
            None
        };
        let mut entries = imported(state, project, root, host_dir);
        configure(
            &mut entries,
            config.execution_settings()?.as_ref(),
            root,
            host_dir,
        )?;
        let mut servers = BTreeMap::new();
        for (name, entry) in entries {
            let entry = entry?;
            let result = entry.resolve(&name, secrets);
            let url_error = matches!(result, Err(ServerError::Endpoint(_)));
            if let Some(server) = result.with_context(|| {
                if url_error {
                    let key = match entry.source {
                        ServerSource::Native => MCP.key(["servers", &name, "url"]),
                        ServerSource::Project | ServerSource::ClaudeState => {
                            KeyPath::new(["mcpServers", &name, "url"])
                        }
                    };
                    format!("invalid MCP server setting {key}")
                } else {
                    format!("invalid MCP server {name}")
                }
            })? {
                servers.insert(name, server);
            }
        }
        Ok(Self(servers))
    }

    /// Inspect discovery without starting a process or connecting to an endpoint.
    ///
    /// Report checkout-only candidates too, but never let them replace a
    /// declaration that startup would use under the current trust decision.
    ///
    /// # Errors
    /// Returns a configuration error if the host settings cannot be rebuilt.
    /// Manifest and declaration errors are reported separately in the inspection.
    pub fn inspect(
        config: &Config,
        root: &Path,
        host_dir: &Path,
        claude_project: bool,
        claude_state: Option<&Path>,
    ) -> Result<Inspection, verona_config::load::ConfigError> {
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
            read_project_manifest(&root.join(PROJECT_MCP_MANIFEST)).map(|manifest| {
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
        let mut entries = imported(state_entries, approved, root, host_dir);
        let mut configuration = configure(
            &mut entries,
            config.execution_settings()?.as_ref(),
            root,
            host_dir,
        );
        let mut servers = inspect_entries(entries, true);
        if !config.workspace_trusted() {
            let mut pending = imported(None, project_entries, root, host_dir);
            configuration = configuration.and(configure(&mut pending, config, root, host_dir));
            for (name, candidate) in inspect_entries(pending, false) {
                servers.entry(name).or_insert(candidate);
            }
        }
        Ok(Inspection {
            project,
            claude_state: state,
            configuration,
            servers,
        })
    }

    /// Names that can be started under this checkout's current decision.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    /// Connect approved servers and publish their filtered catalogues together.
    /// Each server's deadline covers negotiation and listing.
    ///
    /// # Errors
    /// Reports a server that could not start or whose catalogue the registry rejected.
    pub async fn attach(self, registry: &mut ToolRegistry, timeout: Duration) -> Result<()> {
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
                .await?;
                let filtered = Arc::new(Filtered {
                    source,
                    filter: server.filter,
                });
                staged
                    .attach_source(ToolOrigin::mcp(&name), SourceTrust::Untrusted, filtered)
                    .await?;
                Ok::<_, anyhow::Error>(())
            };
            tokio::time::timeout(timeout, attach)
                .await
                .with_context(|| format!("MCP server {name} timed out"))?
                .with_context(|| format!("starting MCP server {name}"))?;
        }
        *registry = staged;
        Ok(())
    }
}

fn imported(
    state: Option<(&Path, Declarations)>,
    project: Option<Declarations>,
    root: &Path,
    host_dir: &Path,
) -> Entries {
    let mut entries = Entries::new();
    let mut add = |declarations: Declarations, source, cwd: &Path| {
        entries.extend(declarations.into_iter().map(|(name, fields)| {
            (
                name,
                Ok(Entry {
                    cwd: cwd.to_owned(),
                    source,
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
            path.parent().unwrap_or(host_dir),
        );
    }
    if let Some(declarations) = project {
        add(declarations, ServerSource::Project, root);
    }
    entries
}

fn configure(
    entries: &mut Entries,
    settings: &Config,
    root: &Path,
    host_dir: &Path,
) -> Result<(), ServerError> {
    let Some(mcp) = settings.values().get(MCP.name) else {
        return Ok(());
    };
    let servers = mcp
        .get("servers")
        .and_then(|v| v.as_table())
        .ok_or(ServerError::Declaration("mcp.servers must be a table"))?;
    for (name, value) in servers {
        let Ok(Value::Object(fields)) = serde_json::to_value(value) else {
            // Serializer details may quote private values.
            entries.insert(
                name.clone(),
                Err(ServerError::Declaration("MCP declaration must be a table")),
            );
            continue;
        };
        let entry = if fields.contains_key("command") || fields.contains_key("url") {
            let source = settings.provenance(&MCP.key(["servers", name, "command"]));
            let cwd = source
                .and_then(|p| match (&p.effective.layer, &p.effective.origin) {
                    (Layer::Project | Layer::Local, _) => Some(root),
                    (_, Origin::File { path, .. }) => path.parent(),
                    _ => None,
                })
                .unwrap_or(host_dir);
            Entry {
                cwd: cwd.to_owned(),
                source: ServerSource::Native,
                fields,
                overrides: BTreeSet::new(),
            }
        } else {
            if !fields.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "enabled" | "disabled" | "enabled_tools" | "disabled_tools"
                )
            }) {
                entries.insert(
                    name.clone(),
                    Err(ServerError::InvalidOverride(name.clone())),
                );
                continue;
            }
            let mut previous = entries.remove(name).transpose()?.unwrap_or_else(|| Entry {
                cwd: host_dir.to_owned(),
                source: ServerSource::Native,
                fields: Map::new(),
                overrides: BTreeSet::new(),
            });
            previous.overrides = fields.keys().cloned().collect();
            if fields.contains_key("enabled") {
                previous.fields.remove("disabled");
            }
            if fields.contains_key("disabled") {
                previous.fields.remove("enabled");
            }
            previous.fields.extend(fields);
            previous
        };
        entries.insert(name.clone(), Ok(entry));
    }
    Ok(())
}

impl Entry {
    fn error_source(&self, error: &ServerError) -> ServerSource {
        match error {
            ServerError::Enablement
                if self.overrides.contains("enabled") || self.overrides.contains("disabled") =>
            {
                ServerSource::Native
            }
            ServerError::Filter(key) if self.overrides.contains(*key) => ServerSource::Native,
            ServerError::InvalidOverride(_)
            | ServerError::Namespace(_)
            | ServerError::Endpoint(_)
            | ServerError::Enablement
            | ServerError::Filter(_)
            | ServerError::Declaration(_) => self.source,
        }
    }

    fn resolve(
        &self,
        name: &str,
        secrets: &SecretEnvironment,
    ) -> Result<Option<Server>, ServerError> {
        verona_tools::registry::validate_namespace(name).map_err(ServerError::Namespace)?;
        server(&self.cwd, &self.fields, secrets)
    }
}

fn inspect_entries(entries: Entries, approved: bool) -> BTreeMap<String, InspectedServer> {
    let secrets = SecretEnvironment::default();
    entries
        .into_iter()
        .map(|(name, entry)| {
            let source = entry.as_ref().map_or(ServerSource::Native, |e| e.source);
            let enabled = entry
                .map_err(|error| (source, error))
                .and_then(|e| {
                    e.resolve(&name, &secrets)
                        .map_err(|error| (e.error_source(&error), error))
                })
                .map(|s| s.is_some());
            (
                name,
                InspectedServer {
                    source,
                    approved,
                    enabled,
                },
            )
        })
        .collect()
}

/// Whether a declaration is enabled under the rule discovery applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Enablement {
    /// Neither `"enabled": false` nor `"disabled": true` is present.
    Enabled,
    /// `"enabled": false` or `"disabled": true` turns the server off.
    Disabled,
    /// `enabled` or `disabled` holds a value other than a boolean, which
    /// discovery rejects.
    Invalid,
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
#[derive(Debug)]
pub enum ManifestError {
    /// The file's metadata could not be read.
    Inaccessible(std::io::Error),
    /// The path exists but is not a regular file.
    NotAFile,
    /// The file is larger than [`MAX_MANIFEST_BYTES`].
    TooLarge,
    /// The file could not be opened or read.
    Read(std::io::Error),
    /// The file is not UTF-8, so it cannot be JSON.
    NotUtf8,
    /// The file is not valid JSON.
    InvalidJson,
    /// A project manifest has no top-level `mcpServers` member.
    MissingServers,
    /// An `mcpServers` member is not a JSON object.
    InvalidServers,
    /// A server declaration is not a JSON object.
    InvalidDeclaration,
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Inaccessible(_) => "cannot inspect the file",
            Self::NotAFile => "not a regular file",
            Self::TooLarge => {
                return write!(f, "the file exceeds {}", ByteSize::new(MAX_MANIFEST_BYTES));
            }
            Self::Read(_) => "cannot read the file",
            Self::NotUtf8 => "the file is not UTF-8",
            Self::InvalidJson => "invalid MCP JSON",
            Self::MissingServers => "project MCP manifest requires mcpServers",
            Self::InvalidServers => "mcpServers must be an object",
            Self::InvalidDeclaration => "MCP declaration must be an object",
        })
    }
}

impl std::error::Error for ManifestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Inaccessible(err) | Self::Read(err) => Some(err),
            _ => None,
        }
    }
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
/// the canonical `project` root, with the reading and enablement rules
/// [`Servers::discover`] applies. The project entry replaces a user entry of
/// the same name. Other projects' entries are not read. A missing file yields
/// `None`. Inspection starts nothing.
///
/// # Errors
/// Reports a file that discovery would reject, without quoting its contents.
pub fn inspect_claude_state(
    path: &Path,
    project: &Path,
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

fn reading(path: &Path) -> String {
    format!("reading MCP manifest {}", path.display())
}

// Read the user-wide declarations, then the entry for this canonical project.
fn read_claude_state(path: &Path, root: &Path) -> Result<Option<Declarations>, ManifestError> {
    let Some(json) = manifest(path)? else {
        return Ok(None);
    };
    let mut declarations = Declarations::new();
    import(&mut declarations, json.get("mcpServers"))?;
    if let Some(project) = root.to_str().and_then(|key| json.get("projects")?.get(key)) {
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
    let text = std::str::from_utf8(&bytes).map_err(|_| ManifestError::NotUtf8)?;
    serde_json::from_str(text)
        .map(Some)
        .map_err(|_| ManifestError::InvalidJson)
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
                None => return Enablement::Invalid,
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
    env: BTreeMap<String, String>,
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
#[derive(Debug)]
pub enum ServerError {
    /// The named server tries to replace part of a transport.
    InvalidOverride(String),
    /// The server name is not a valid tool namespace.
    Namespace(verona_tools::registry::RegistryError),
    /// One of the enablement flags is not a boolean.
    Enablement,
    /// The named tool filter is invalid.
    Filter(&'static str),
    /// The configured HTTP URL violates an endpoint rule.
    Endpoint(InvalidEndpoint),
    /// The declaration or transport is invalid.
    Declaration(&'static str),
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Namespace(error) => std::fmt::Display::fmt(error, f),
            Self::InvalidOverride(name) => write!(
                f,
                "a transport override for {name} requires a command or URL"
            ),
            Self::Enablement => f.write_str("enablement must be a boolean"),
            Self::Filter(_) => f.write_str("tool filters must be lists of names"),
            Self::Endpoint(error) => std::fmt::Display::fmt(error, f),
            Self::Declaration(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for ServerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Namespace(error) => std::error::Error::source(error),
            Self::Endpoint(error) => std::error::Error::source(error),
            Self::Enablement
            | Self::Filter(_)
            | Self::Declaration(_)
            | Self::InvalidOverride(_) => None,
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
        return Err(ServerError::Declaration(
            "command must not contain a NUL byte",
        ));
    }
    if args.iter().any(|arg| arg.contains('\0')) {
        return Err(ServerError::Declaration("args must not contain a NUL byte"));
    }
    Ok(())
}

fn server(
    cwd: &Path,
    obj: &Map<String, Value>,
    secrets: &SecretEnvironment,
) -> Result<Option<Server>, ServerError> {
    match enablement(obj) {
        Enablement::Enabled => {}
        Enablement::Disabled => return Ok(None),
        Enablement::Invalid => return Err(ServerError::Enablement),
    }
    let mut transport = obj.clone();
    for key in ["enabled", "disabled", "enabled_tools", "disabled_tools"] {
        transport.remove(key);
    }
    let decl: Declaration = serde_json::from_value(Value::Object(transport))
        .map_err(|_| ServerError::Declaration("unsupported transport field or invalid value"))?;
    let filter = Filter::parse(obj)?;
    let endpoint = match (decl.command, decl.url, decl.transport.as_deref()) {
        (Some(command), None, None | Some("stdio")) if !command.is_empty() => {
            let program = PathBuf::from(command);
            validate_command_line(&program, &decl.args)?;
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
            return Err(ServerError::Declaration(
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
            .project_root(&root)
            .load()
            .unwrap();
        let discover = |config: &Config, imports| {
            Servers::discover(
                config,
                &root,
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
        assert_eq!(
            err.to_string(),
            format!("reading MCP manifest {}", root.join(".mcp.json").display())
        );
        assert!(!format!("{err:#}").contains("PRIVATE-SENTINEL"));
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
                .project_root(root)
                .load()
                .unwrap()
        };
        let discover = |config: &Config| {
            Servers::discover(
                config,
                root,
                root,
                false,
                None,
                &SecretEnvironment::default(),
            )
        };
        let secret = "https://user:private@example.invalid/mcp";
        assert_eq!(discover(&config(secret, false)).unwrap().names().count(), 0);
        let bad = config(secret, true);
        let failure = format!("{:#}", discover(&bad).unwrap_err());
        assert!(failure.contains("mcp.servers.docs.url"), "{failure}");
        assert!(failure.contains("user name or password"), "{failure}");
        assert!(!failure.contains("private"), "{failure}");
        let inspection = Servers::inspect(&bad, root, root, false, None).unwrap();
        let (source, error) = inspection.servers["docs"].enabled.as_ref().unwrap_err();
        assert_eq!(*source, ServerSource::Native);
        assert!(failure.contains(&error.to_string()));
        assert!(!format!("{inspection:?}").contains("private"));
        std::fs::write(&user, "[mcp.servers.docs]\nurl=['private']\n").unwrap();
        let malformed = Loader::new()
            .user_file(&user)
            .project_root(root)
            .load()
            .unwrap();
        let failure = format!("{:#}", discover(&malformed).unwrap_err());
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
                .project_root(root)
                .load()
                .unwrap();
            config.set_workspace_trusted(true);
            config
        };
        let discover = |config: &Config| {
            let secrets = SecretEnvironment::default();
            Servers::discover(config, root, root, true, None, &secrets)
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
            let expected = format!("{field} must not contain a NUL byte");
            for (settings, imports, source) in [
                (
                    native.as_str(),
                    r#"{"mcpServers":{}}"#,
                    ServerSource::Native,
                ),
                ("", project.as_str(), ServerSource::Project),
            ] {
                std::fs::write(&user, settings).unwrap();
                std::fs::write(&manifest, imports).unwrap();
                let config = load();
                let failure = format!("{:#}", discover(&config).unwrap_err());
                assert_eq!(
                    failure,
                    format!("invalid MCP server notes: {expected}"),
                    "{source:?}"
                );
                let inspection = Servers::inspect(&config, root, root, true, None).unwrap();
                let (reported, error) = inspection.servers["notes"].enabled.as_ref().unwrap_err();
                assert_eq!(*reported, source);
                assert_eq!(error.to_string(), expected);
                assert!(!format!("{inspection:?}").contains("SENTINEL"));
            }
            // A disabled server never starts, so its command line is not checked.
            std::fs::write(&user, format!("{native}enabled = false\n")).unwrap();
            std::fs::write(&manifest, r#"{"mcpServers":{}}"#).unwrap();
            assert_eq!(discover(&load()).unwrap().names().count(), 0);
        }
    }

    #[test]
    fn inspection_and_discovery_apply_the_same_enablement_rule() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let manifest = root.join(".mcp.json");
        let mut config = Loader::new().project_root(root).load().unwrap();
        config.set_workspace_trusted(true);
        for (declaration, expected) in [
            (json!({"command":"a","enabled":false}), Enablement::Disabled),
            (json!({"command":"a","disabled":true}), Enablement::Disabled),
            (json!({"command":"a","enabled":"no"}), Enablement::Invalid),
            (json!({"command":"a","disabled":null}), Enablement::Invalid),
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
                root,
                root,
                true,
                None,
                &SecretEnvironment::default(),
            )
            .map(|servers| servers.names().map(str::to_owned).collect::<Vec<_>>());
            match expected {
                Enablement::Enabled => assert_eq!(discovered.unwrap(), ["x"]),
                Enablement::Disabled => assert_eq!(discovered.unwrap(), Vec::<String>::new()),
                Enablement::Invalid => assert!(discovered.is_err()),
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
                .project_root(root)
                .load()
                .unwrap();
            config.set_workspace_trusted(true);
            let inspection = Servers::inspect(&config, root, root, true, Some(&state)).unwrap();
            assert_eq!(inspection.servers.len(), 2);
            assert_eq!(inspection.servers["only"].source, ServerSource::ClaudeState);
            assert!(!format!("{inspection:?}").contains("PRIVATE-SENTINEL"));
            let x = &inspection.servers["x"];
            assert_eq!(x.source, source, "{declaration}");
            assert!(x.approved);
            let discovered = Servers::discover(
                &config,
                root,
                root,
                true,
                Some(&state),
                &SecretEnvironment::default(),
            );
            if let Some(enabled) = expected {
                assert_eq!(x.enabled.as_ref().unwrap(), &enabled);
                assert_eq!(discovered.unwrap().names().any(|n| n == "x"), enabled);
            } else {
                assert!(matches!(
                    x.enabled,
                    Err((ServerSource::Native, ServerError::Enablement))
                ));
                let err = discovered.unwrap_err();
                assert!(format!("{err:#}").contains("enablement must be a boolean"));
                assert!(!format!("{err:#}").contains("PRIVATE-SENTINEL"));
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
        let config = Loader::new().project_root(root).load().unwrap();
        let inspected = Servers::inspect(&config, root, root, true, Some(&state)).unwrap();
        assert!(inspected.servers["x"].approved);
        assert_eq!(inspected.servers["x"].source, ServerSource::ClaudeState);
        assert!(matches!(inspected.servers["x"].enabled, Ok(true)));
        assert!(!inspected.servers["pending"].approved);
        let active = Servers::discover(
            &config,
            root,
            root,
            true,
            Some(&state),
            &SecretEnvironment::default(),
        )
        .unwrap();
        assert_eq!(active.names().collect::<Vec<_>>(), ["x"]);
        let disabled = Servers::inspect(&config, root, root, false, None).unwrap();
        assert!(disabled.servers.is_empty());
    }

    #[test]
    fn claude_state_inspection_reads_user_and_current_project_entries_only() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join(".claude.json");
        let project = dir.path().join("checkout");
        assert!(inspect_claude_state(&state, &project).unwrap().is_none());
        std::fs::write(&state, json!({
            "mcpServers":{"shared":{"command":"a","token":"PRIVATE-SENTINEL"},"own":{"command":"a"}},
            "projects":{
                (project.to_str().unwrap()):{"mcpServers":{"own":{"command":"a","disabled":true}}},
                "/elsewhere":{"mcpServers":{"foreign":{"command":"a"}}}
            }
        }).to_string()).unwrap();
        let declared = inspect_claude_state(&state, &project).unwrap().unwrap();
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
    fn inspection_reports_rejected_files_without_quoting_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcp.json");
        let sentinel = "PRIVATE-SENTINEL";
        for (text, expected) in [
            (format!("not JSON {sentinel}"), ManifestError::InvalidJson),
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
            assert_eq!(
                std::mem::discriminant(&err),
                std::mem::discriminant(&expected)
            );
            assert!(!err.to_string().contains(sentinel));
        }
        let mut bytes = b"{\"mcpServers\":{\"\xff".to_vec();
        bytes.extend_from_slice(sentinel.as_bytes());
        bytes.extend_from_slice(b"\":{}}}");
        std::fs::write(&path, bytes).unwrap();
        let err = inspect_project_manifest(&path).unwrap_err();
        assert!(matches!(err, ManifestError::NotUtf8), "{err:?}");
        assert!(!err.to_string().contains(sentinel));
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
