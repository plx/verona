//! Discover approved MCP servers and mount their filtered catalogues (#231).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::sync::watch;
use verona_config::{
    layer::{KeyPath, Layer, Origin},
    load::Config,
};
use verona_credentials::environment::SecretEnvironment;
use verona_tools::{
    context::ToolContext,
    registry::{ToolOrigin, ToolRegistry},
    result::{ToolError, ToolResult},
    source::{SourceListing, SourceTrust, ToolSource},
    tool::ToolDefinition,
};

use crate::{Endpoint, Lifecycle, McpSource};

type Entries = BTreeMap<String, (PathBuf, Map<String, Value>)>;
type Declarations = BTreeMap<String, Map<String, Value>>;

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

#[derive(Deserialize, Default)]
struct Filter {
    enabled_tools: Option<BTreeSet<String>>,
    #[serde(default)]
    disabled_tools: BTreeSet<String>,
}

impl Filter {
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
        let mut entries = Entries::new();
        let mut add = |declarations: Declarations, cwd: &Path| {
            entries.extend(
                declarations
                    .into_iter()
                    .map(|(name, obj)| (name, (cwd.to_owned(), obj))),
            );
        };
        if let Some(path) = claude_state
            && let Some(declarations) =
                read_claude_state(path, root).with_context(|| reading(path))?
        {
            add(declarations, path.parent().unwrap_or(host_dir));
        }
        let project = root.join(".mcp.json");
        if claude_project
            && config.workspace_trusted()
            && let Some(declarations) =
                read_project_manifest(&project).with_context(|| reading(&project))?
        {
            add(declarations, root);
        }
        let settings = config.execution_settings()?;
        if let Some(mcp) = settings.values().get("mcp") {
            let servers = mcp
                .get("servers")
                .and_then(|v| v.as_table())
                .context("mcp.servers must be a table")?;
            for (name, value) in servers {
                let data = serde_json::to_value(value)?;
                let obj = data
                    .as_object()
                    .context("MCP declaration must be a table")?;
                if obj.contains_key("command") || obj.contains_key("url") {
                    let source =
                        settings.provenance(&KeyPath::new(["mcp", "servers", name, "command"]));
                    let cwd = source
                        .and_then(|p| match (&p.effective.layer, &p.effective.origin) {
                            (Layer::Project | Layer::Local, _) => Some(root),
                            (_, Origin::File { path, .. }) => path.parent(),
                            _ => None,
                        })
                        .unwrap_or(host_dir);
                    entries.insert(name.clone(), (cwd.to_owned(), obj.clone()));
                } else {
                    ensure!(
                        obj.keys().all(|key| matches!(
                            key.as_str(),
                            "enabled" | "disabled" | "enabled_tools" | "disabled_tools"
                        )),
                        "a transport override for {name} requires a command or URL"
                    );
                    let previous = &mut entries
                        .entry(name.clone())
                        .or_insert_with(|| (host_dir.to_owned(), Map::new()))
                        .1;
                    if obj.contains_key("enabled") {
                        previous.remove("disabled");
                    }
                    if obj.contains_key("disabled") {
                        previous.remove("enabled");
                    }
                    previous.extend(obj.clone());
                }
            }
        }
        let mut servers = BTreeMap::new();
        for (name, (cwd, obj)) in entries {
            // Validate the registry namespace before starting a process, even when it lists no tools.
            verona_tools::registry::validate_namespace(&name)?;
            if let Some(server) =
                server(&cwd, &obj, secrets).with_context(|| format!("invalid MCP server {name}"))?
            {
                servers.insert(name, server);
            }
        }
        Ok(Self(servers))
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
            Self::TooLarge => "the file exceeds 1 MiB",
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
    url: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

fn server(
    cwd: &Path,
    obj: &Map<String, Value>,
    secrets: &SecretEnvironment,
) -> Result<Option<Server>> {
    match enablement(obj) {
        Enablement::Enabled => {}
        Enablement::Disabled => return Ok(None),
        Enablement::Invalid => bail!("enablement must be a boolean"),
    }
    let mut transport = obj.clone();
    for key in ["enabled", "disabled", "enabled_tools", "disabled_tools"] {
        transport.remove(key);
    }
    let decl: Declaration = serde_json::from_value(Value::Object(transport))
        .map_err(|_| anyhow!("unsupported transport field or invalid value"))?;
    let filter = serde_json::from_value(Value::Object(obj.clone()))
        .map_err(|_| anyhow!("tool filters must be lists of names"))?;
    let endpoint = match (decl.command, decl.url, decl.transport.as_deref()) {
        (Some(command), None, None | Some("stdio")) if !command.is_empty() => Endpoint::Stdio {
            program: command.into(),
            args: decl.args.into_iter().map(Into::into).collect(),
            cwd: cwd.to_owned(),
            secrets: secrets.clone(),
        },
        (None, Some(url), None | Some("http")) if decl.env.is_empty() && decl.args.is_empty() => {
            let url: url::Url = url.parse().map_err(|_| anyhow!("invalid MCP URL"))?;
            ensure!(
                matches!(url.scheme(), "http" | "https")
                    && url.username().is_empty()
                    && url.password().is_none(),
                "expected an HTTP endpoint without embedded credentials"
            );
            Endpoint::Http(url)
        }
        _ => bail!("expected one stdio command or one Streamable HTTP URL"),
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
        assert!(!format!("{err:#}").contains("PRIVATE-SENTINEL"));
        let servers = discover(&config, false).unwrap();
        let Endpoint::Stdio { program, cwd, .. } = &servers.0["local"].endpoint else {
            panic!("stdio")
        };
        assert_eq!(program, Path::new("project-program"));
        assert_eq!(cwd, &root);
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
