//! The local execution environment (#64).
//!
//! [`LocalEnvironment`] runs file operations on the machine the harness runs
//! on, confined to a set of root directories. It meets the contract in
//! [`crate::env`]. It runs commands through the user's shell with the process
//! manager in [`crate::process`] (added by #84).

use std::ffi::OsString;
use std::fs::Permissions;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::env::{
    CancelSignal, DirEntry, DirectoryPage, EnvError, EnvResult, Environment, EnvironmentId,
    EnvironmentKind, FileKind, Metadata, Roots, normalize_lexically,
};
use crate::process::{self, CommandSpec, ProcessOutput, Shell};

/// Numbers temporary files so concurrent writes in one process never collide.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The machine the harness runs on, confined to a set of root directories.
///
/// The roots are canonicalized when they are added, so [`Environment::roots`]
/// reports their real paths. Paths spelled with the roots as they were given
/// (for example through a symbolic link such as `/tmp` on macOS) still
/// resolve, to the same files.
///
/// Commands run through `/bin/bash` or `/bin/sh` on Unix, and through
/// [`Shell::system`] on Windows. [`LocalEnvironment::with_user_shell`] picks
/// the user's shell instead when it is a POSIX-style shell such as bash or
/// zsh, and [`LocalEnvironment::with_shell`] sets any shell. The environment
/// does not read `SHELL` itself: the host reads it and passes the value in.
#[derive(Debug, Clone)]
pub struct LocalEnvironment {
    id: EnvironmentId,
    roots: Roots,
    /// The roots whose spelling as given differs from their canonical path.
    aliases: Vec<RootAlias>,
    secret_env: verona_credentials::environment::SecretEnvironment,
    /// The shell that runs command lines.
    shell: Shell,
    #[cfg(unix)]
    pub(crate) login: crate::login::Login,
}

impl LocalEnvironment {
    /// Creates a local environment whose primary root is `primary`.
    ///
    /// A relative `primary` is taken relative to the process's current
    /// directory. The environment's id is `local`.
    ///
    /// # Errors
    ///
    /// Returns [`EnvError::NotFound`] if the directory does not exist,
    /// [`EnvError::NotADirectory`] if it is not a directory, or another
    /// error if it cannot be canonicalized.
    pub fn new(primary: impl AsRef<Path>) -> EnvResult<Self> {
        let root = canonical_root(primary.as_ref())?;
        let mut env = Self {
            id: EnvironmentId::new("local"),
            roots: Roots::new(&root.canonical)?,
            aliases: Vec::new(),
            shell: user_shell(None),
            #[cfg(unix)]
            login: crate::login::Login::default(),
            secret_env: verona_credentials::environment::SecretEnvironment::default(),
        };
        env.add_alias(root);
        Ok(env)
    }

    /// Remove the host's provider credential variables from each child,
    /// including explicit command-specific environment overrides.
    #[must_use]
    pub fn with_secret_environment(
        mut self,
        names: verona_credentials::environment::SecretEnvironment,
    ) -> Self {
        self.secret_env = names;
        self
    }

    /// Adds another root directory that operations may reach by absolute
    /// path.
    ///
    /// # Errors
    ///
    /// Fails as [`LocalEnvironment::new`] does.
    pub fn with_additional_root(mut self, root: impl AsRef<Path>) -> EnvResult<Self> {
        let root = canonical_root(root.as_ref())?;
        self.roots = self.roots.with_additional(&root.canonical)?;
        self.add_alias(root);
        Ok(self)
    }

    /// Replaces the environment's id.
    #[must_use]
    pub fn with_id(mut self, id: EnvironmentId) -> Self {
        self.id = id;
        self
    }

    /// Replaces the shell that runs command lines.
    #[must_use]
    pub fn with_shell(mut self, shell: Shell) -> Self {
        self.shell = shell;
        self
    }

    /// Runs command lines through the user's shell, `shell`, which the host
    /// read from `SHELL`. On Unix it is used when it is an absolute path to
    /// an existing POSIX-style shell, and otherwise `/bin/bash` or `/bin/sh`
    /// is. On Windows commands always run through [`Shell::system`].
    #[must_use]
    pub fn with_user_shell(mut self, shell: Option<&Path>) -> Self {
        self.shell = user_shell(shell);
        self
    }

    fn add_alias(&mut self, root: RootAlias) {
        if root.given != root.canonical && !self.aliases.iter().any(|a| a.given == root.given) {
            self.aliases.push(root);
        }
    }

    /// Resolves `path` and then checks, following symbolic links, that it
    /// really leads somewhere within the roots.
    async fn locate(&self, path: &Path) -> EnvResult<Located> {
        let resolved = self.resolve(path)?;
        let real = self.confine(&resolved).await?;
        Ok(Located { resolved, real })
    }

    /// Canonicalizes the longest existing prefix of `resolved`, appends the
    /// rest, and checks the result is within the roots.
    async fn confine(&self, resolved: &Path) -> EnvResult<PathBuf> {
        let mut existing = resolved.to_path_buf();
        let mut missing: Vec<OsString> = Vec::new();
        let mut link_hops = 0;
        let real = loop {
            match tokio::fs::canonicalize(&existing).await {
                Ok(real) => break real,
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    // A dangling link is not a missing entry: follow it, so
                    // a write creates the file it points to.
                    if let Some(next) = dangling_link_target(&existing).await {
                        link_hops += 1;
                        if link_hops > MAX_LINK_HOPS {
                            return Err(EnvError::Io {
                                operation: "resolve",
                                path: resolved.to_path_buf(),
                                source: std::io::Error::other("too many levels of symbolic links"),
                            });
                        }
                        existing = next;
                        continue;
                    }
                    match (existing.file_name(), existing.parent()) {
                        (Some(name), Some(parent)) => {
                            missing.push(name.to_os_string());
                            existing = parent.to_path_buf();
                        }
                        _ => return Err(EnvError::from_io("resolve", resolved, err)),
                    }
                }
                Err(err) => return Err(EnvError::from_io("resolve", resolved, err)),
            }
        };
        let target = missing.iter().rev().fold(real, |acc, name| acc.join(name));
        if self.roots.contains(&target) {
            Ok(target)
        } else {
            Err(EnvError::EscapesRoots {
                path: resolved.to_path_buf(),
                target,
            })
        }
    }
}

/// A root as it was given, made absolute and normalized, and its canonical
/// path.
#[derive(Debug, Clone)]
struct RootAlias {
    /// The root as the caller spelled it.
    given: PathBuf,
    /// The root with every symbolic link resolved.
    canonical: PathBuf,
}

/// Where a path leads, in the two forms a file operation needs. They differ
/// when the path goes through a symbolic link, and using one in place of the
/// other acts on the wrong file.
#[derive(Debug)]
struct Located {
    /// The path resolved lexically against the roots, with links not
    /// followed. Errors and listings name it, and an operation on a link
    /// itself, rather than its target, uses it.
    resolved: PathBuf,
    /// The real path, with every symbolic link followed. An operation on the
    /// file a link leads to uses it.
    real: PathBuf,
}

/// How many dangling links [`LocalEnvironment::confine`] follows before
/// giving up, matching Linux's limit.
const MAX_LINK_HOPS: usize = 40;

/// Shells that accept the POSIX command language the model writes. A user's
/// shell that is any other shell, such as fish or nushell, is passed over.
#[cfg(not(windows))]
const POSIX_SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "mksh", "ash", "yash"];

/// The shell for command lines on this machine, given the user's shell, if
/// the host passed one.
fn user_shell(shell: Option<&Path>) -> Shell {
    #[cfg(windows)]
    {
        let _ = shell;
        Shell::system()
    }
    #[cfg(not(windows))]
    {
        choose_shell(shell, Path::is_file)
    }
}

/// Picks the user's shell when it is an absolute path to a POSIX-style shell
/// that exists, otherwise `/bin/bash`, `/bin/sh`, or [`Shell::system`], the
/// first that exists.
#[cfg(not(windows))]
fn choose_shell(shell: Option<&Path>, exists: impl Fn(&Path) -> bool) -> Shell {
    if let Some(program) = shell
        && program.is_absolute()
        && program
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| POSIX_SHELLS.contains(&name))
        && exists(program)
    {
        return Shell::new(program, ["-c"]);
    }
    ["/bin/bash", "/bin/sh"]
        .into_iter()
        .find(|fallback| exists(Path::new(fallback)))
        .map_or_else(Shell::system, |fallback| Shell::new(fallback, ["-c"]))
}

/// If `path` is a symbolic link, returns where it points, made absolute
/// against the link's real parent directory.
async fn dangling_link_target(path: &Path) -> Option<PathBuf> {
    let meta = tokio::fs::symlink_metadata(path).await.ok()?;
    if !meta.file_type().is_symlink() {
        return None;
    }
    let link = tokio::fs::read_link(path).await.ok()?;
    let parent = tokio::fs::canonicalize(path.parent()?).await.ok()?;
    Some(normalize_lexically(&parent.join(link)))
}

/// Makes a root absolute and normalized, then canonicalizes it.
fn canonical_root(root: &Path) -> EnvResult<RootAlias> {
    let given = std::path::absolute(root)
        .map(|path| normalize_lexically(&path))
        .map_err(|err| EnvError::from_io("resolve root", root, err))?;
    let canonical = std::fs::canonicalize(&given)
        .map_err(|err| EnvError::from_io("resolve root", &given, err))?;
    if !canonical.is_dir() {
        return Err(EnvError::NotADirectory { path: given });
    }
    Ok(RootAlias { given, canonical })
}

/// Whether an error means nothing is at the path.
fn means_absent(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::NotFound | ErrorKind::NotADirectory)
}

#[async_trait]
impl Environment for LocalEnvironment {
    fn id(&self) -> &EnvironmentId {
        &self.id
    }

    fn kind(&self) -> EnvironmentKind {
        EnvironmentKind::Local
    }

    fn roots(&self) -> &Roots {
        &self.roots
    }

    /// Resolves against the canonical roots, and also accepts absolute paths
    /// spelled with a root as it was given.
    fn resolve(&self, path: &Path) -> EnvResult<PathBuf> {
        match self.roots.resolve(path) {
            Err(EnvError::OutsideRoots { path: resolved }) => {
                for alias in &self.aliases {
                    if let Ok(rest) = resolved.strip_prefix(&alias.given) {
                        return Ok(if rest.as_os_str().is_empty() {
                            alias.canonical.clone()
                        } else {
                            alias.canonical.join(rest)
                        });
                    }
                }
                Err(EnvError::OutsideRoots { path: resolved })
            }
            other => other,
        }
    }

    async fn read(&self, path: &Path) -> EnvResult<Vec<u8>> {
        let located = self.locate(path).await?;
        tokio::fs::read(&located.real)
            .await
            .map_err(|err| EnvError::from_io("read", &located.resolved, err))
    }

    async fn read_prefix(&self, path: &Path, max_bytes: usize) -> EnvResult<Vec<u8>> {
        let located = self.locate(path).await?;
        let fail = |error| EnvError::from_io("read", &located.resolved, error);
        let file = tokio::fs::File::open(&located.real).await.map_err(fail)?;
        let mut bytes = Vec::new();
        file.take(max_bytes as u64)
            .read_to_end(&mut bytes)
            .await
            .map_err(fail)?;
        Ok(bytes)
    }

    async fn physical_path(&self, path: &Path) -> EnvResult<PathBuf> {
        self.locate(path).await.map(|located| located.real)
    }

    /// Reads the link on the host, wherever it is: see the trait method.
    async fn read_link(&self, path: &Path) -> EnvResult<Option<PathBuf>> {
        if !path.is_absolute() {
            return Err(EnvError::InvalidPath {
                path: path.to_path_buf(),
                reason: "reading a link needs an absolute path".to_owned(),
            });
        }
        let fail = |err| EnvError::from_io("read link", path, err);
        if !tokio::fs::symlink_metadata(path)
            .await
            .map_err(fail)?
            .file_type()
            .is_symlink()
        {
            return Ok(None);
        }
        tokio::fs::read_link(path).await.map(Some).map_err(fail)
    }

    async fn remove_file(&self, path: &Path) -> EnvResult<()> {
        // `locate` confirms the whole path stays within the roots. The
        // unlink goes through the resolved path's real parent, not the real
        // path, so a final symlink is removed and its target is kept.
        let Located { resolved, .. } = self.locate(path).await?;
        let (Some(parent), Some(name)) = (resolved.parent(), resolved.file_name()) else {
            return Err(EnvError::IsADirectory { path: resolved });
        };
        // Unlink the entry itself when its final component is a symlink.
        let parent = self.confine(parent).await?;
        tokio::fs::remove_file(parent.join(name))
            .await
            .map_err(|err| EnvError::from_io("remove file", &resolved, err))
    }

    async fn write_atomic(&self, path: &Path, contents: &[u8]) -> EnvResult<()> {
        let Located { resolved, real } = self.locate(path).await?;
        let fail = |operation, err| EnvError::from_io(operation, &resolved, err);

        let permissions = match tokio::fs::metadata(&real).await {
            Ok(meta) if meta.is_dir() => {
                return Err(EnvError::IsADirectory {
                    path: resolved.clone(),
                });
            }
            Ok(meta) if meta.permissions().readonly() => {
                return Err(EnvError::PermissionDenied {
                    path: resolved.clone(),
                });
            }
            Ok(meta) => Some(meta.permissions()),
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => return Err(fail("write", err)),
        };

        let (Some(parent), Some(_)) = (real.parent(), real.file_name()) else {
            return Err(EnvError::IsADirectory {
                path: resolved.clone(),
            });
        };
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|err| fail("create parent directories for", err))?;

        // The name does not include the target's, so a target name near the
        // file system's length limit still has room for its temporary file.
        let temp = parent.join(format!(
            ".verona-tmp.{}.{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));

        let written = write_then_rename(&temp, &real, contents, permissions).await;
        if written.is_err() {
            // Best effort: the temporary file may not exist, and the original
            // error is the one worth reporting.
            let _ = tokio::fs::remove_file(&temp).await;
        }
        written.map_err(|err| fail("write", err))?;

        #[cfg(unix)]
        {
            // Best effort: persist the rename. Some file systems refuse to
            // sync a directory, and the write itself has already succeeded.
            if let Ok(dir) = tokio::fs::File::open(parent).await {
                let _ = dir.sync_all().await;
            }
        }
        Ok(())
    }

    async fn metadata(&self, path: &Path) -> EnvResult<Metadata> {
        // The file's own metadata comes from where links lead; whether the
        // path itself is a link comes from the entry, without following it.
        let Located { resolved, real } = self.locate(path).await?;
        let meta = tokio::fs::metadata(&real)
            .await
            .map_err(|err| EnvError::from_io("read metadata of", &resolved, err))?;
        let is_symlink = tokio::fs::symlink_metadata(&resolved)
            .await
            .map_err(|err| EnvError::from_io("read metadata of", &resolved, err))?
            .file_type()
            .is_symlink();
        Ok(Metadata {
            kind: FileKind::from(meta.file_type()),
            len: meta.len(),
            modified: meta.modified().ok(),
            readonly: meta.permissions().readonly(),
            is_symlink,
        })
    }

    async fn read_dir(&self, path: &Path) -> EnvResult<Vec<DirEntry>> {
        Ok(self.read_dir_prefix(path, usize::MAX).await?.entries)
    }

    async fn read_dir_prefix(&self, path: &Path, max_entries: usize) -> EnvResult<DirectoryPage> {
        let Located { resolved, real } = self.locate(path).await?;
        let io_err = |err| EnvError::from_io("list", &resolved, err);
        let mut reader = tokio::fs::read_dir(&real).await.map_err(io_err)?;
        let mut entries = Vec::new();
        let mut truncated = false;
        while let Some(entry) = reader.next_entry().await.map_err(io_err)? {
            if entries.len() == max_entries {
                truncated = true;
                break;
            }
            let name = entry.file_name();
            let kind = FileKind::from(entry.file_type().await.map_err(io_err)?);
            entries.push(DirEntry {
                path: resolved.join(&name),
                name,
                kind,
            });
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(DirectoryPage { entries, truncated })
    }

    async fn exists(&self, path: &Path) -> EnvResult<bool> {
        let resolved = self.resolve(path)?;
        let real = match self.confine(&resolved).await {
            Ok(real) => real,
            Err(EnvError::NotFound { .. } | EnvError::NotADirectory { .. }) => return Ok(false),
            Err(err) => return Err(err),
        };
        match tokio::fs::metadata(&real).await {
            Ok(_) => Ok(true),
            Err(err) if means_absent(err.kind()) => Ok(false),
            Err(err) => Err(EnvError::from_io("check", &resolved, err)),
        }
    }

    fn shell(&self) -> Shell {
        self.shell.clone()
    }

    #[cfg(unix)]
    fn probes_login(&self) -> bool {
        self.login.enabled()
    }

    #[cfg(unix)]
    async fn session_login(
        &self,
        session: verona_model::id::SessionId,
        previous: Option<crate::login::LoginSnapshot>,
    ) -> Option<crate::login::LoginBinding> {
        self.login
            .bind(self, &self.secret_env, session, previous)
            .await
    }

    async fn run(
        &self,
        mut spec: CommandSpec,
        cancel: CancelSignal<'_>,
    ) -> EnvResult<ProcessOutput> {
        let cwd = spec.cwd.take().unwrap_or_else(|| PathBuf::from("."));
        let Located { resolved, real } = self.locate(&cwd).await?;
        let meta = tokio::fs::metadata(&real)
            .await
            .map_err(|err| EnvError::from_io("run in", &resolved, err))?;
        if !meta.is_dir() {
            return Err(EnvError::NotADirectory { path: resolved });
        }
        spec.cwd = Some(real);
        #[cfg(unix)]
        self.login.apply(&mut spec);
        for name in self.secret_env.names() {
            spec = spec.env_remove(name);
        }
        Ok(process::run(&spec, cancel).await?)
    }
}

/// Writes `contents` to a new file at `temp`, flushes it to disk, and renames
/// it over `target`.
async fn write_then_rename(
    temp: &Path,
    target: &Path,
    contents: &[u8],
    permissions: Option<Permissions>,
) -> std::io::Result<()> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if permissions.is_some() {
        // Replacing an existing file: keep the new contents private until its
        // permissions are copied over, so a file that was private never sits
        // readable under the umask's default mode.
        options.mode(0o600);
    }
    let mut file = options.open(temp).await?;
    file.write_all(contents).await?;
    if let Some(permissions) = permissions {
        file.set_permissions(permissions).await?;
    }
    file.sync_all().await?;
    drop(file);
    tokio::fs::rename(temp, target).await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// A directory under the system temp directory, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "verona-exec-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn child(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            std::fs::create_dir_all(&path).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[cfg(not(windows))]
    #[test]
    fn the_user_shell_is_used_when_it_is_posix() {
        let only = |present: &'static [&'static str]| {
            move |path: &Path| present.iter().any(|p| Path::new(p) == path)
        };
        let all = only(&["/bin/zsh", "/usr/bin/fish", "/bin/bash", "/bin/sh"]);
        let pick = |shell: Option<&str>, exists: &dyn Fn(&Path) -> bool| {
            choose_shell(shell.map(Path::new), exists).program
        };

        assert_eq!(pick(Some("/bin/zsh"), &all), "/bin/zsh");
        // Not POSIX, relative, missing, or unset: fall back.
        assert_eq!(pick(Some("/usr/bin/fish"), &all), "/bin/bash");
        assert_eq!(pick(Some("zsh"), &all), "/bin/bash");
        assert_eq!(pick(Some("/opt/bin/zsh"), &all), "/bin/bash");
        assert_eq!(pick(None, &all), "/bin/bash");
        assert_eq!(pick(None, &only(&["/bin/sh"])), "/bin/sh");
        assert_eq!(pick(None, &only(&[])), Shell::system().program);
        assert_eq!(
            choose_shell(Some(Path::new("/bin/zsh")), all).args,
            [OsString::from("-c")]
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn the_user_shell_comes_from_the_builder() {
        let tmp = TempDir::new();
        let env = LocalEnvironment::new(tmp.path()).unwrap();
        let default = choose_shell(None, Path::is_file);
        assert_eq!(env.shell(), default);
        let chosen = env.clone().with_user_shell(Some(Path::new("/bin/sh")));
        assert_eq!(chosen.shell().program, "/bin/sh");
        let relative = env.with_user_shell(Some(Path::new("sh")));
        assert_eq!(relative.shell(), default);
    }

    #[tokio::test]
    async fn identity_and_roots() {
        let tmp = TempDir::new();
        let work = tmp.child("work");
        let extra = tmp.child("extra");
        let env = LocalEnvironment::new(&work)
            .unwrap()
            .with_additional_root(&extra)
            .unwrap();
        assert_eq!(env.id().as_str(), "local");
        assert_eq!(env.kind(), EnvironmentKind::Local);
        assert_eq!(env.roots().primary(), std::fs::canonicalize(&work).unwrap());
        assert_eq!(
            env.roots().additional(),
            [std::fs::canonicalize(&extra).unwrap()]
        );

        let env = env.with_id(EnvironmentId::new("other"));
        assert_eq!(env.id().to_string(), "other");
    }

    #[tokio::test]
    async fn roots_must_be_existing_directories() {
        let tmp = TempDir::new();
        let err = LocalEnvironment::new(tmp.path().join("missing")).unwrap_err();
        assert!(err.is_not_found(), "{err}");
        std::fs::write(tmp.path().join("file"), b"x").unwrap();
        let err = LocalEnvironment::new(tmp.path().join("file")).unwrap_err();
        assert!(matches!(err, EnvError::NotADirectory { .. }), "{err}");
    }

    #[tokio::test]
    async fn write_then_read_round_trips_and_creates_parents() {
        let tmp = TempDir::new();
        let env = LocalEnvironment::new(tmp.path()).unwrap();

        env.write_atomic(Path::new("a/b/c.txt"), b"hello")
            .await
            .unwrap();
        assert_eq!(env.read(Path::new("a/b/c.txt")).await.unwrap(), b"hello");
        assert_eq!(
            std::fs::read(tmp.path().join("a/b/c.txt")).unwrap(),
            b"hello"
        );

        env.write_atomic(Path::new("a/b/c.txt"), b"bye")
            .await
            .unwrap();
        assert_eq!(
            env.read(Path::new("a/./b/../b/c.txt")).await.unwrap(),
            b"bye"
        );

        // No temporary files are left behind.
        assert_eq!(file_names(&tmp.path().join("a/b")), ["c.txt"]);
    }

    #[tokio::test]
    async fn names_near_the_length_limit_can_be_written() {
        let tmp = TempDir::new();
        let env = LocalEnvironment::new(tmp.path()).unwrap();
        let name = "n".repeat(250);
        env.write_atomic(Path::new(&name), b"x").await.unwrap();
        env.write_atomic(Path::new(&name), b"y").await.unwrap();
        assert_eq!(env.read(Path::new(&name)).await.unwrap(), b"y");
    }

    #[tokio::test]
    async fn absolute_paths_and_additional_roots_work() {
        let tmp = TempDir::new();
        let work = tmp.child("work");
        let extra = tmp.child("extra");
        let env = LocalEnvironment::new(&work)
            .unwrap()
            .with_additional_root(&extra)
            .unwrap();

        // `tmp` may be spelled through a link (macOS), so this also covers
        // root aliases.
        env.write_atomic(&extra.join("x.txt"), b"x").await.unwrap();
        assert_eq!(std::fs::read(extra.join("x.txt")).unwrap(), b"x");
        assert_eq!(env.read(Path::new("../extra/x.txt")).await.unwrap(), b"x");
        assert!(env.exists(&work).await.unwrap());
    }

    #[tokio::test]
    async fn missing_files_and_directories_have_typed_errors() {
        let tmp = TempDir::new();
        std::fs::create_dir(tmp.path().join("dir")).unwrap();
        let env = LocalEnvironment::new(tmp.path()).unwrap();

        let err = env.read(Path::new("missing.txt")).await.unwrap_err();
        assert!(err.is_not_found(), "{err}");
        let err = env.metadata(Path::new("missing.txt")).await.unwrap_err();
        assert!(err.is_not_found(), "{err}");
        let err = env.read(Path::new("dir")).await.unwrap_err();
        assert!(matches!(err, EnvError::IsADirectory { .. }), "{err}");
        let err = env.write_atomic(Path::new("dir"), b"x").await.unwrap_err();
        assert!(matches!(err, EnvError::IsADirectory { .. }), "{err}");
        let err = env.write_atomic(Path::new("."), b"x").await.unwrap_err();
        assert!(matches!(err, EnvError::IsADirectory { .. }), "{err}");

        std::fs::write(tmp.path().join("file"), b"x").unwrap();
        let err = env.read_dir(Path::new("file")).await.unwrap_err();
        assert!(matches!(err, EnvError::NotADirectory { .. }), "{err}");
    }

    #[tokio::test]
    async fn errors_name_the_resolved_path() {
        let tmp = TempDir::new();
        let env = LocalEnvironment::new(tmp.path()).unwrap();
        let err = env.read(Path::new("sub/../missing.txt")).await.unwrap_err();
        let EnvError::NotFound { path } = err else {
            panic!("unexpected error: {err}");
        };
        assert_eq!(path, env.roots().primary().join("missing.txt"));
    }

    #[tokio::test]
    async fn metadata_reports_kind_size_and_links() {
        let tmp = TempDir::new();
        std::fs::write(tmp.path().join("f.txt"), b"12345").unwrap();
        std::fs::create_dir(tmp.path().join("d")).unwrap();
        let env = LocalEnvironment::new(tmp.path()).unwrap();

        let meta = env.metadata(Path::new("f.txt")).await.unwrap();
        assert_eq!(meta.kind, FileKind::File);
        assert_eq!(meta.len, 5);
        assert!(!meta.readonly);
        assert!(!meta.is_symlink);
        assert!(meta.modified.is_some());

        let meta = env.metadata(Path::new("d")).await.unwrap();
        assert_eq!(meta.kind, FileKind::Dir);
    }

    #[tokio::test]
    async fn read_dir_lists_children_sorted() {
        let tmp = TempDir::new();
        std::fs::write(tmp.path().join("b.txt"), b"").unwrap();
        std::fs::write(tmp.path().join("a.txt"), b"").unwrap();
        std::fs::create_dir(tmp.path().join("c")).unwrap();
        let env = LocalEnvironment::new(tmp.path()).unwrap();

        let entries = env.read_dir(Path::new(".")).await.unwrap();
        let summary: Vec<(String, FileKind)> = entries
            .iter()
            .map(|entry| (entry.name.to_string_lossy().into_owned(), entry.kind))
            .collect();
        assert_eq!(
            summary,
            [
                ("a.txt".to_owned(), FileKind::File),
                ("b.txt".to_owned(), FileKind::File),
                ("c".to_owned(), FileKind::Dir),
            ]
        );
        assert_eq!(entries[0].path, env.roots().primary().join("a.txt"));
    }

    #[tokio::test]
    async fn exists_answers_without_erroring_on_absence() {
        let tmp = TempDir::new();
        std::fs::write(tmp.path().join("file"), b"x").unwrap();
        let env = LocalEnvironment::new(tmp.path()).unwrap();

        assert!(env.exists(Path::new("file")).await.unwrap());
        assert!(env.exists(Path::new(".")).await.unwrap());
        assert!(!env.exists(Path::new("missing")).await.unwrap());
        assert!(!env.exists(Path::new("missing/deeper")).await.unwrap());
        assert!(!env.exists(Path::new("file/child")).await.unwrap());
    }

    #[tokio::test]
    async fn paths_outside_the_roots_are_refused_before_any_io() {
        let tmp = TempDir::new();
        let work = tmp.child("work");
        let env = LocalEnvironment::new(&work).unwrap();

        let outside = tmp.path().join("outside.txt");
        let err = env.write_atomic(&outside, b"x").await.unwrap_err();
        assert!(matches!(err, EnvError::OutsideRoots { .. }), "{err}");
        let err = env
            .write_atomic(Path::new("../outside.txt"), b"x")
            .await
            .unwrap_err();
        assert!(matches!(err, EnvError::OutsideRoots { .. }), "{err}");
        assert!(!outside.exists());

        for result in [
            env.read(Path::new("../x")).await.map(drop),
            env.metadata(Path::new("../x")).await.map(drop),
            env.read_dir(Path::new("..")).await.map(drop),
            env.exists(Path::new("../x")).await.map(drop),
        ] {
            assert!(matches!(result, Err(EnvError::OutsideRoots { .. })));
        }
        assert!(matches!(
            env.read(Path::new("")).await,
            Err(EnvError::InvalidPath { .. })
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinks_out_of_the_roots_are_refused() {
        let tmp = TempDir::new();
        let work = tmp.child("work");
        let outside = tmp.child("outside");
        std::fs::write(outside.join("secret.txt"), b"secret").unwrap();
        std::os::unix::fs::symlink(&outside, work.join("link")).unwrap();
        let env = LocalEnvironment::new(&work).unwrap();

        let escapes = |result: EnvResult<()>| matches!(result, Err(EnvError::EscapesRoots { .. }));
        assert!(escapes(
            env.read(Path::new("link/secret.txt")).await.map(drop)
        ));
        assert!(escapes(
            env.write_atomic(Path::new("link/secret.txt"), b"x").await
        ));
        assert!(escapes(
            env.write_atomic(Path::new("link/new.txt"), b"x").await
        ));
        assert!(escapes(env.metadata(Path::new("link")).await.map(drop)));
        assert!(escapes(env.read_dir(Path::new("link")).await.map(drop)));
        assert!(escapes(
            env.exists(Path::new("link/secret.txt")).await.map(drop)
        ));

        assert_eq!(
            std::fs::read(outside.join("secret.txt")).unwrap(),
            b"secret"
        );
        assert!(!outside.join("new.txt").exists());

        // A dangling link that points outside is refused, not replaced.
        std::os::unix::fs::symlink(outside.join("new.txt"), work.join("dangling")).unwrap();
        assert!(escapes(env.write_atomic(Path::new("dangling"), b"x").await));
        assert!(!outside.join("new.txt").exists());
        assert!(
            std::fs::symlink_metadata(work.join("dangling"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // The links themselves are still listed.
        let entries = env.read_dir(Path::new(".")).await.unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| entry.kind == FileKind::Symlink));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlinks_within_the_roots_are_followed() {
        let tmp = TempDir::new();
        std::fs::write(tmp.path().join("target.txt"), b"old").unwrap();
        std::os::unix::fs::symlink("target.txt", tmp.path().join("link.txt")).unwrap();
        std::os::unix::fs::symlink("nowhere.txt", tmp.path().join("dangling.txt")).unwrap();
        let env = LocalEnvironment::new(tmp.path()).unwrap();

        assert_eq!(env.read(Path::new("link.txt")).await.unwrap(), b"old");
        let meta = env.metadata(Path::new("link.txt")).await.unwrap();
        assert_eq!(meta.kind, FileKind::File);
        assert!(meta.is_symlink);

        // Writing through a link replaces the target and keeps the link.
        env.write_atomic(Path::new("link.txt"), b"new")
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(tmp.path().join("target.txt")).unwrap(),
            b"new"
        );
        assert!(
            std::fs::symlink_metadata(tmp.path().join("link.txt"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // A dangling link is followed too: the write creates its target.
        assert!(!env.exists(Path::new("dangling.txt")).await.unwrap());
        env.write_atomic(Path::new("dangling.txt"), b"made")
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(tmp.path().join("nowhere.txt")).unwrap(),
            b"made"
        );
        assert!(
            std::fs::symlink_metadata(tmp.path().join("dangling.txt"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_link_reports_targets_as_stored_anywhere() {
        let tmp = TempDir::new();
        let work = tmp.child("work");
        let outside = tmp.child("outside");
        std::fs::write(work.join("file.txt"), b"x").unwrap();
        std::os::unix::fs::symlink("../outside", work.join("relative")).unwrap();
        std::os::unix::fs::symlink("/nowhere/at/all", outside.join("absolute")).unwrap();
        let env = LocalEnvironment::new(&work).unwrap();
        let work = env.roots().primary().to_path_buf();
        let outside = std::fs::canonicalize(&outside).unwrap();

        // A link's target comes back unresolved, even outside the roots.
        assert_eq!(
            env.read_link(&work.join("relative")).await.unwrap(),
            Some(PathBuf::from("../outside"))
        );
        assert_eq!(
            env.read_link(&outside.join("absolute")).await.unwrap(),
            Some(PathBuf::from("/nowhere/at/all"))
        );
        // Links above the last component are followed.
        assert_eq!(
            env.read_link(&work.join("relative/absolute"))
                .await
                .unwrap(),
            Some(PathBuf::from("/nowhere/at/all"))
        );
        // Anything else is not a link.
        assert_eq!(env.read_link(&work.join("file.txt")).await.unwrap(), None);
        assert_eq!(env.read_link(&work).await.unwrap(), None);
        assert!(matches!(
            env.read_link(&work.join("missing")).await,
            Err(EnvError::NotFound { .. })
        ));
        assert!(matches!(
            env.read_link(&work.join("file.txt/child")).await,
            Err(EnvError::NotADirectory { .. })
        ));
        assert!(matches!(
            env.read_link(Path::new("relative")).await,
            Err(EnvError::InvalidPath { .. })
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn removing_a_symlink_removes_the_link_and_keeps_its_target() {
        let tmp = TempDir::new();
        let dir = tmp.child("dir");
        std::fs::write(dir.join("target.txt"), b"kept").unwrap();
        std::os::unix::fs::symlink("dir/target.txt", tmp.path().join("link.txt")).unwrap();
        std::os::unix::fs::symlink("dir", tmp.path().join("dir-link")).unwrap();
        std::fs::write(dir.join("inner.txt"), b"gone").unwrap();
        let env = LocalEnvironment::new(tmp.path()).unwrap();

        let meta = env.metadata(Path::new("link.txt")).await.unwrap();
        assert_eq!(meta.kind, FileKind::File);
        assert!(meta.is_symlink);
        assert!(
            !env.metadata(Path::new("dir/target.txt"))
                .await
                .unwrap()
                .is_symlink
        );

        env.remove_file(Path::new("link.txt")).await.unwrap();
        assert!(std::fs::symlink_metadata(tmp.path().join("link.txt")).is_err());
        assert_eq!(std::fs::read(dir.join("target.txt")).unwrap(), b"kept");

        // A link earlier in the path is followed: the entry it leads to goes.
        env.remove_file(Path::new("dir-link/inner.txt"))
            .await
            .unwrap();
        assert!(!dir.join("inner.txt").exists());
        assert!(
            std::fs::symlink_metadata(tmp.path().join("dir-link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn writes_keep_permissions_and_respect_read_only_files() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new();
        let script = tmp.path().join("run.sh");
        std::fs::write(&script, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&script, Permissions::from_mode(0o750)).unwrap();
        let locked = tmp.path().join("locked.txt");
        std::fs::write(&locked, b"keep").unwrap();
        std::fs::set_permissions(&locked, Permissions::from_mode(0o444)).unwrap();
        let env = LocalEnvironment::new(tmp.path()).unwrap();

        env.write_atomic(Path::new("run.sh"), b"#!/bin/sh\necho hi\n")
            .await
            .unwrap();
        let mode = std::fs::metadata(&script).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o750);

        let err = env
            .write_atomic(Path::new("locked.txt"), b"x")
            .await
            .unwrap_err();
        assert!(matches!(err, EnvError::PermissionDenied { .. }), "{err}");
        assert_eq!(std::fs::read(&locked).unwrap(), b"keep");
        assert!(
            env.metadata(Path::new("locked.txt"))
                .await
                .unwrap()
                .readonly
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn roots_given_through_a_link_resolve_to_their_real_paths() {
        let tmp = TempDir::new();
        let real = tmp.child("real");
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let env = LocalEnvironment::new(&alias).unwrap();

        assert_eq!(env.roots().primary(), std::fs::canonicalize(&real).unwrap());
        env.write_atomic(&alias.join("x.txt"), b"x").await.unwrap();
        assert_eq!(std::fs::read(real.join("x.txt")).unwrap(), b"x");
        assert_eq!(
            env.resolve(&alias).unwrap(),
            std::fs::canonicalize(&real).unwrap()
        );
        assert!(matches!(
            env.resolve(&alias.join("../x")),
            Err(EnvError::OutsideRoots { .. })
        ));
    }

    #[tokio::test]
    async fn concurrent_readers_never_see_a_partial_write() {
        let tmp = TempDir::new();
        let env: Arc<dyn Environment> = Arc::new(LocalEnvironment::new(tmp.path()).unwrap());
        let a = vec![b'a'; 256 * 1024];
        let b = vec![b'b'; 256 * 1024];
        env.write_atomic(Path::new("f"), &a).await.unwrap();

        let writer = {
            let env = Arc::clone(&env);
            let (a, b) = (a.clone(), b.clone());
            tokio::spawn(async move {
                for i in 0..40 {
                    let contents = if i % 2 == 0 { &b } else { &a };
                    env.write_atomic(Path::new("f"), contents).await.unwrap();
                }
            })
        };
        let reader = {
            let env = Arc::clone(&env);
            tokio::spawn(async move {
                for _ in 0..200 {
                    let contents = env.read(Path::new("f")).await.unwrap();
                    assert!(contents == a || contents == b, "saw a partial write");
                }
            })
        };
        writer.await.unwrap();
        reader.await.unwrap();
        assert_eq!(file_names(tmp.path()), ["f"]);
    }
}
