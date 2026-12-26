//! Per-command Linux containers and micro-VMs with a live workspace mount (#189).
//!
//! [`MountedEnvironment`] uses a preloaded, host-selected Linux image and a
//! local runtime. The only shared files are the workspace. Host file operations
//! use [`LocalEnvironment`]'s path and atomic-write rules. A command sees the
//! same absolute paths in a fresh guest. Its other files disappear on teardown.
//!
//! Runtime executables, image and state are trusted host configuration. Never
//! derive them from a tool argument or the mounted repository. See the user
//! guide for setup and the limits of a writable bind mount.

mod command;
mod guest;
#[cfg(test)]
mod tests;

use std::{
    ffi::OsStr,
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
};

use async_trait::async_trait;
use uuid::Uuid;
use verona_credentials::environment::SecretEnvironment;

use crate::{
    env::{
        CancelSignal, DirEntry, DirectoryPage, EnvError, EnvResult, Environment, EnvironmentId,
        EnvironmentKind, FileKind, Metadata, PhysicalPath, ResolvedPath, Roots,
    },
    local::LocalEnvironment,
    process::{CommandSpec, ProcessOutput},
};

/// A local runtime endpoint, selected by the host. Paths must be absolute.
#[derive(Clone, Debug)]
pub enum Runtime {
    /// Docker Engine reached through a local Unix socket.
    Docker {
        /// Docker CLI executable.
        executable: PathBuf,
        /// Unix socket path, without the `unix://` prefix.
        socket: PathBuf,
        /// Guest UID and GID. By default use the host process's effective
        /// IDs. Override for a daemon with explicit user namespace mapping.
        user: Option<(u32, u32)>,
    },
    /// microsandbox with a private local image cache.
    Microsandbox {
        /// Native `msb` executable.
        executable: PathBuf,
        /// Existing local `MSB_HOME` directory, outside the workspace. Its
        /// image must be pulled without registry credentials or imported with
        /// `msb load`, because Verona runs `msb` without credentials.
        home: PathBuf,
    },
}

impl Runtime {
    fn kind(&self) -> EnvironmentKind {
        match self {
            Self::Docker { .. } => EnvironmentKind::Container,
            Self::Microsandbox { .. } => EnvironmentKind::MicroVm,
        }
    }

    fn validate(&mut self, root: &Path) -> EnvResult<()> {
        let (executable, state) = match self {
            Self::Docker {
                executable, socket, ..
            } => (executable, socket),
            Self::Microsandbox { executable, home } => (executable, home),
        };
        let check = |path: &Path| -> EnvResult<PathBuf> {
            if !path.is_absolute() {
                return Err(backend("use absolute runtime paths"));
            }
            let real = path
                .canonicalize()
                .map_err(|e| EnvError::from_io("locate runtime", path, e))?;
            if path.starts_with(root) || real.starts_with(root) {
                return Err(backend(
                    "runtime files must be outside the mounted workspace",
                ));
            }
            Ok(real)
        };
        // Multi-call binaries (including OrbStack's Docker CLI) select
        // their interface using argv[0]. Keep the trusted executable name.
        check(executable)?;
        *state = check(state)?;
        if !executable.is_file() {
            return Err(backend("expected a runtime executable"));
        }
        match self {
            Self::Docker { socket, .. }
                if !socket.metadata().is_ok_and(|m| m.file_type().is_socket()) =>
            {
                Err(backend("expected a local Docker socket"))
            }
            Self::Microsandbox { home, .. }
                if !home.is_dir() || root.starts_with(home.as_path()) =>
            {
                Err(backend("use a separate microsandbox state directory"))
            }
            _ => Ok(()),
        }
    }
}

/// A live, single-root file environment with one isolated guest per command.
/// Clones share an identity. Concurrent commands have distinct guest names.
#[derive(Clone, Debug)]
pub struct MountedEnvironment {
    files: LocalEnvironment,
    runtime: Runtime,
    image: String,
    secrets: SecretEnvironment,
}

fn backend(message: impl Into<String>) -> EnvError {
    EnvError::Backend(message.into().into())
}

fn image_name(image: &str) -> bool {
    image.starts_with(|c: char| c.is_ascii_alphanumeric())
        && image
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-/:@".contains(&c))
        && image.split('/').all(|s| !matches!(s, "" | "." | ".."))
}

impl MountedEnvironment {
    /// Mount a directory at its canonical path in each guest. Image pulls
    /// and guest networking are disabled. Supply a preloaded OCI reference.
    ///
    /// # Errors
    ///
    /// Rejects invalid roots, mount syntax, path-like images, and runtime
    /// paths that could be provided by the workspace.
    pub fn new(
        root: impl AsRef<Path>,
        runtime: Runtime,
        image: impl Into<String>,
    ) -> EnvResult<Self> {
        let mut runtime = runtime;
        let image = image.into();
        if !image_name(&image) {
            return Err(backend("expected a local OCI image reference"));
        }
        let id = EnvironmentId::new(format!("{}-{}", runtime.kind(), Uuid::now_v7()));
        let files = LocalEnvironment::new(root)?.with_id(id);
        let root = files.roots().primary();
        if root.parent().is_none()
            || root
                .to_str()
                .is_none_or(|s| s.contains([':', ',', '"', '\n', '\r']))
        {
            return Err(backend(
                "workspace cannot be represented as a single directory mount",
            ));
        }
        runtime.validate(root)?;
        Ok(Self {
            files,
            runtime,
            image,
            secrets: SecretEnvironment::default(),
        })
    }

    /// Omit the host's configured credential aliases from guest overrides.
    #[must_use]
    pub fn with_secret_environment(mut self, secrets: SecretEnvironment) -> Self {
        self.secrets = secrets;
        self
    }

    async fn working_directory(&self, spec: &CommandSpec) -> EnvResult<PhysicalPath> {
        let requested = spec.cwd.as_deref().unwrap_or_else(|| Path::new("."));
        let resolved = self.resolve(requested)?;
        if self.metadata(&resolved).await?.kind != FileKind::Dir {
            return Err(EnvError::NotADirectory {
                path: resolved.into_path_buf(),
            });
        }
        self.physical_path(&resolved).await
    }

    fn is_secret(&self, key: &OsStr) -> bool {
        self.secrets.contains(key)
    }
}

#[async_trait]
impl Environment for MountedEnvironment {
    fn id(&self) -> &EnvironmentId {
        self.files.id()
    }

    fn kind(&self) -> EnvironmentKind {
        self.runtime.kind()
    }

    fn roots(&self) -> &Roots {
        self.files.roots()
    }

    fn has_host_files(&self) -> bool {
        true
    }

    fn resolve(&self, path: &Path) -> EnvResult<ResolvedPath> {
        self.files.resolve(path)
    }

    async fn read(&self, path: &Path) -> EnvResult<Vec<u8>> {
        self.files.read(path).await
    }

    async fn read_prefix(&self, path: &Path, max_bytes: usize) -> EnvResult<Vec<u8>> {
        self.files.read_prefix(path, max_bytes).await
    }

    async fn write_atomic(&self, path: &Path, contents: &[u8]) -> EnvResult<()> {
        self.files.write_atomic(path, contents).await
    }

    async fn physical_path(&self, path: &Path) -> EnvResult<PhysicalPath> {
        self.files.physical_path(path).await
    }

    async fn read_link(&self, path: &Path) -> EnvResult<Option<PathBuf>> {
        self.files.read_link(path).await
    }

    async fn remove_file(&self, path: &Path) -> EnvResult<()> {
        self.files.remove_file(path).await
    }

    async fn metadata(&self, path: &Path) -> EnvResult<Metadata> {
        self.files.metadata(path).await
    }

    async fn read_dir(&self, path: &Path) -> EnvResult<Vec<DirEntry>> {
        self.files.read_dir(path).await
    }

    async fn read_dir_prefix(&self, path: &Path, max_entries: usize) -> EnvResult<DirectoryPage> {
        self.files.read_dir_prefix(path, max_entries).await
    }

    async fn exists(&self, path: &Path) -> EnvResult<bool> {
        self.files.exists(path).await
    }

    async fn run(&self, spec: CommandSpec, cancel: CancelSignal<'_>) -> EnvResult<ProcessOutput> {
        let cwd = self.working_directory(&spec).await?;
        let commands = command::Commands::new(self, cwd.as_path(), spec)?;
        guest::run(commands, cancel).await
    }
}
