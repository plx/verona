//! Lazy per-root language servers and open-buffer recovery after a crash (#182).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use lsp_types::{Uri, WorkspaceFolder};
use thiserror::Error;
use tokio::time::timeout;
use verona_exec::process::{self, CommandSpec, ProcessError};
use verona_permissions::paths::{self, PathViolation};

use crate::client::{Client, ClientError, ClientOptions};
use crate::registry::{Definition, Registry, RegistryError, locate};
use crate::uri;

/// Registry, path or server failures during a managed operation.
#[derive(Debug, Error)]
pub enum ManagerError {
    /// No server handles this file under the configured roots.
    #[error("no managed language server for {}", .0.display())]
    Unmanaged(PathBuf),
    /// Where a file path leads could not be found out, so nor could whether a
    /// server handles it (#791).
    #[error(transparent)]
    Path(#[from] PathViolation),
    /// The path cannot be written as the URI that names a file to a server.
    #[error("no URI can name {} to a language server", .0.display())]
    Uri(PathBuf),
    /// Failed to resolve a host filesystem path or execute an installer.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Failed to locate a server executable or installer.
    #[error(transparent)]
    Registry(#[from] RegistryError),
    /// The installer failed or exceeded its deadline.
    #[error("language server installer failed for {0}")]
    Install(String),
    /// The language server rejected or failed an operation.
    #[error(transparent)]
    Client(#[from] ClientError),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    root: PathBuf,
    server: String,
}
#[derive(Clone, Debug)]
struct Route {
    key: Key,
    uri: Uri,
    language: String,
}

#[derive(Debug)]
struct Document {
    opened_as: PathBuf,
    language: String,
    text: String,
}
#[derive(Debug, Default)]
struct Instance {
    client: Option<Client>,
    // Each URI comes from `file_uri`, so a file has only one here.
    documents: BTreeMap<Uri, Document>,
}

/// A server process is shared by the supported languages within one root.
/// A disconnect is recovered on the next access. Open buffers are restored
/// from the last accepted edits, including changes that have never been saved.
#[derive(Debug)]
pub struct Manager {
    registry: Registry,
    roots: Vec<PathBuf>,
    instances: BTreeMap<Key, Instance>,
    open_routes: BTreeMap<PathBuf, Route>,
    allow_install: bool,
    timeout: Duration,
}

impl Manager {
    /// Register existing workspace directories. Nested roots take precedence.
    /// No process is started and installation is disabled by default.
    /// Programs named without a path are looked up in the registry's
    /// [search path](Registry::with_search_path).
    ///
    /// # Errors
    /// Reports missing roots and paths that are not directories.
    pub fn new(
        registry: Registry,
        roots: impl IntoIterator<Item = PathBuf>,
    ) -> Result<Self, ManagerError> {
        let mut ordered = Vec::new();
        for root in roots {
            let root = root.canonicalize()?;
            if !root.is_dir() {
                return Err(ManagerError::Unmanaged(root));
            }
            ordered.push(root);
        }
        ordered.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
        Ok(Self {
            registry,
            roots: ordered,
            instances: BTreeMap::new(),
            open_routes: BTreeMap::new(),
            allow_install: false,
            timeout: Duration::from_secs(30),
        })
    }

    /// Allow a host-defined installer when a configured binary is missing.
    #[must_use]
    pub fn with_installation(mut self, enabled: bool) -> Self {
        self.allow_install = enabled;
        self
    }

    /// Set the initialization, request and installation deadline.
    #[must_use]
    pub fn with_timeout(mut self, duration: Duration) -> Self {
        self.timeout = duration;
        self
    }

    /// Whether a path belongs to a configured root and has a recognized language.
    ///
    /// # Errors
    /// Reports a path that cannot be resolved or named to a server. Whether a
    /// server handles it is then unknown, so this is not a "no" (#1361).
    pub fn handles(&self, path: &Path) -> Result<bool, ManagerError> {
        match self.route(path) {
            Ok(_) => Ok(true),
            Err(ManagerError::Unmanaged(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn synchronize(
        &mut self,
        path: &Path,
        text: String,
    ) -> Result<Uri, ManagerError> {
        let route = self.route(path)?;
        if let Some(previous) = self
            .instances
            .get(&route.key)
            .and_then(|i| i.documents.get(&route.uri))
        {
            if previous.text != text {
                self.replace(path, text).await?;
            }
        } else {
            self.open(path, text).await?;
        }
        Ok(route.uri)
    }

    /// Obtain the live server for a file; an open document is not required.
    /// A request that lost its connection is left to the caller to retry.
    ///
    /// # Errors
    /// Reports an unmanaged file, startup failure or failed buffer resync.
    pub async fn client(&mut self, path: &Path) -> Result<&Client, ManagerError> {
        let route = self.route(path)?;
        let instance = self.instance(route.key).await?;
        instance
            .client
            .as_ref()
            .ok_or_else(|| ClientError::Closed(None).into())
    }

    /// Open a document with its current in-memory text.
    ///
    /// # Errors
    /// Reports unmanaged paths, paths that cannot be resolved or named to a
    /// server, duplicate opens and server failures.
    pub async fn open(&mut self, path: &Path, text: String) -> Result<(), ManagerError> {
        let route = self.route(path)?;
        let instance = self.instance(route.key.clone()).await?;
        instance
            .client
            .as_mut()
            .ok_or(ClientError::Closed(None))?
            .open(&route.uri, &route.language, text.clone())?;
        instance.documents.insert(
            route.uri.clone(),
            Document {
                opened_as: path.to_owned(),
                language: route.language.clone(),
                text,
            },
        );
        self.open_routes.insert(path.to_owned(), route);
        Ok(())
    }

    /// Replace the content of an already open buffer.
    ///
    /// # Errors
    /// Reports unopened documents, unsupported sync or server failures.
    pub async fn replace(&mut self, path: &Path, text: String) -> Result<(), ManagerError> {
        let route = self.route(path)?;
        let instance = self.instance(route.key).await?;
        let doc = instance
            .documents
            .get_mut(&route.uri)
            .ok_or(ClientError::Protocol("document is not open"))?;
        instance
            .client
            .as_mut()
            .ok_or(ClientError::Closed(None))?
            .replace(&route.uri, text.clone())?;
        doc.text = text;
        Ok(())
    }

    /// Close a document and remove it from future crash recovery.
    ///
    /// # Errors
    /// Reports unopened documents and server failures.
    pub fn close(&mut self, path: &Path) -> Result<(), ManagerError> {
        let route = self.route(path)?;
        let missing = || ClientError::Protocol("document is not open");
        let instance = self.instances.get_mut(&route.key).ok_or_else(missing)?;
        if !instance.documents.contains_key(&route.uri) {
            return Err(missing().into());
        }
        if let Some(client) = &mut instance.client
            && !client.disconnected()
        {
            match client.close(&route.uri) {
                Ok(()) | Err(ClientError::Closed(_)) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let doc = instance.documents.remove(&route.uri).ok_or_else(missing)?;
        self.open_routes.remove(&doc.opened_as);
        Ok(())
    }

    fn route(&self, path: &Path) -> Result<Route, ManagerError> {
        if let Some(route) = self.open_routes.get(path) {
            return Ok(route.clone());
        }
        // Editors can open files before their first save. Resolve the parent to
        // keep symlinks and nested roots consistent for these buffers too.
        if !path.is_absolute() {
            return Err(ManagerError::Unmanaged(path.to_owned()));
        }
        let (real, _) = paths::resolve(path)?;
        let root = self
            .roots
            .iter()
            .find(|p| real.starts_with(p))
            .ok_or_else(|| ManagerError::Unmanaged(real.clone()))?;
        let (server, language) = self
            .registry
            .detect(&real)
            .ok_or_else(|| ManagerError::Unmanaged(real.clone()))?;
        Ok(Route {
            key: Key {
                root: root.clone(),
                server: server.into(),
            },
            uri: file_uri(&real)?,
            language: language.into(),
        })
    }

    async fn instance(&mut self, key: Key) -> Result<&mut Instance, ManagerError> {
        let def = &self.registry.definitions[&key.server];
        let root = key.root.clone();
        let instance = self.instances.entry(key).or_default();
        if instance.client.as_ref().is_none_or(Client::disconnected) {
            // Drop the old process even if spawning or resyncing the replacement fails.
            instance.client = None;
            let executable = executable(
                def,
                &self.registry.search_path,
                self.allow_install,
                self.timeout,
                &self.registry.secret_env,
            )
            .await?;
            let command = process::long_lived_command(
                executable,
                |command| {
                    command.current_dir(&root).args(&def.args);
                },
                &self.registry.secret_env,
            );
            let mut client = Client::spawn(
                command,
                ClientOptions {
                    folders: vec![WorkspaceFolder {
                        uri: file_uri(&root)?,
                        name: root
                            .file_name()
                            .unwrap_or(root.as_os_str())
                            .to_string_lossy()
                            .into_owned(),
                    }],
                    settings: def.settings.clone(),
                    timeout: self.timeout,
                },
            )
            .await?;
            #[expect(
                clippy::map_err_ignore,
                reason = "a timeout's error says only that it passed, which Timeout says with what it was for"
            )]
            timeout(self.timeout, async {
                for (uri, doc) in &instance.documents {
                    client.reopen(uri, &doc.language, &doc.text).await?;
                }
                Ok::<(), ClientError>(())
            })
            .await
            .map_err(|_| ClientError::Timeout("reopening buffers"))??;
            instance.client = Some(client);
        }
        Ok(instance)
    }

    /// Shut down every live server, attempting each even if one fails.
    ///
    /// # Errors
    /// Returns the first shutdown error.
    pub async fn shutdown(self) -> Result<(), ManagerError> {
        let mut result = Ok(());
        for instance in self.instances.into_values() {
            if let Some(client) = instance.client
                && !client.disconnected()
            {
                result = result.and(client.shutdown().await.map_err(ManagerError::from));
            }
        }
        result
    }
}

fn file_uri(path: &Path) -> Result<Uri, ManagerError> {
    uri::from_path(path).ok_or_else(|| ManagerError::Uri(path.to_owned()))
}

async fn executable(
    def: &Definition,
    search: &[PathBuf],
    allow_install: bool,
    limit: Duration,
    secret_env: &verona_credentials::environment::SecretEnvironment,
) -> Result<PathBuf, ManagerError> {
    if let Some(path) = locate(&def.command, search) {
        return Ok(path);
    }
    if let Some((installer, args)) = def.install.split_first().filter(|_| allow_install) {
        let program = locate(Path::new(installer), search)
            .ok_or_else(|| RegistryError::Missing(installer.into()))?;
        #[expect(
            clippy::disallowed_methods,
            reason = "a host's installer runs in the system temporary directory, outside any checkout"
        )]
        let outside = std::env::temp_dir();
        // On timeout the process manager kills the installer's whole tree.
        // It removes only the built-in credential names, so also remove the
        // registry's, which include configured aliases.
        let mut spec = CommandSpec::program(program, args)
            .cwd(outside)
            .timeout(limit);
        for name in secret_env.names() {
            spec = spec.env_remove(name.as_str());
        }
        let output =
            process::run(&spec, std::future::pending())
                .await
                .map_err(|error| match error {
                    ProcessError::Spawn { source, .. } | ProcessError::Wait(source) => {
                        ManagerError::Io(source)
                    }
                    ProcessError::Capture(error) => ManagerError::Io(std::io::Error::other(error)),
                })?;
        if !output.success() {
            return Err(ManagerError::Install(installer.clone()));
        }
    }
    locate(&def.command, search).ok_or_else(|| RegistryError::Missing(def.command.clone()).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_that_no_uri_can_name_is_a_failure() {
        let path = Path::new("relative.txt");
        assert!(matches!(file_uri(path), Err(ManagerError::Uri(named)) if named == path));
    }
}
