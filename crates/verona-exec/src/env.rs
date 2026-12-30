//! The execution environment trait (#64).
//!
//! Tools act on an [`Environment`], not on the host directly. The local
//! machine uses [`LocalEnvironment`](crate::local::LocalEnvironment).
//! On Unix, `mounted::MountedEnvironment` runs commands in containers or
//! micro-VMs with the same workspace file operations.
//! [`Environment::run`] runs commands there, through the process
//! manager (#65) on the local machine; it joined the trait with the shell
//! tool (#84).
//!
//! # The backend contract
//!
//! Every implementation of [`Environment`] must meet the rules below. Tools
//! rely on them, and the tests in this crate check them for the local backend.
//!
//! ## Identity and roots
//!
//! - [`Environment::id`] is stable for the life of the value, and two live
//!   environments that refer to different machines or containers have
//!   different ids.
//! - [`Environment::roots`] returns absolute, lexically normalized paths in
//!   the environment's own namespace. The primary root is the working
//!   directory that relative paths resolve against. The roots do not change
//!   for the life of the value.
//!
//! ## Path resolution
//!
//! - Every file operation first resolves its path with
//!   [`Environment::resolve`]. A relative path is joined onto the primary
//!   root, then `.` and `..` components are removed lexically, without
//!   touching the file system.
//! - A path that does not lie within one of the roots after resolution fails
//!   with [`EnvError::OutsideRoots`], before any I/O happens.
//! - An empty path fails with [`EnvError::InvalidPath`]. Use `.` for the
//!   primary root.
//! - A backend whose file system has symbolic links also checks every link on
//!   the way ([`verona_types::links`]). If a link lies or leads outside every
//!   root, the operation fails with [`EnvError::EscapesRoots`], even when the
//!   path comes back in the end. Only a link to a root itself, or to a
//!   directory above one, may lie outside: it is part of another name for
//!   that root. This check guards against mistakes. It is not a security
//!   boundary, which belongs to the sandbox.
//! - [`Environment::read_link`] is the one exception to confinement: it
//!   takes any absolute path, because following links can leave the roots
//!   and come back, and a path policy that checks every link must read each
//!   one. It reads only where a link points.
//!
//! ## File operations
//!
//! - [`Environment::read`] returns the whole file. A directory fails with
//!   [`EnvError::IsADirectory`], and a missing file with
//!   [`EnvError::NotFound`].
//! - [`Environment::write_atomic`] replaces the file's contents so that a
//!   concurrent reader sees either the old contents or the new, never a mix
//!   or a truncated file, and a crash leaves one of the two. It creates
//!   missing parent directories within the roots. Writing to an existing
//!   directory fails with [`EnvError::IsADirectory`], and replacing a
//!   read-only file fails with [`EnvError::PermissionDenied`]. When the file
//!   already exists, its permissions are kept. Writing through a symbolic link
//!   replaces the file the link points to, not the link.
//! - [`Environment::metadata`] follows symbolic links and reports whether the
//!   path itself was one.
//! - [`Environment::read_dir`] lists the direct children of a directory,
//!   sorted by name, without `.` and `..`. Entry kinds do not follow links,
//!   so a link appears as [`FileKind::Symlink`].
//! - [`Environment::exists`] returns `Ok(false)` when nothing is at the path
//!   (including a dangling link, or a path through a regular file), and an
//!   error only for paths outside the roots or for failures that leave the
//!   answer unknown.
//!
//! ## Running commands
//!
//! - [`Environment::run`] runs a [`CommandSpec`] to completion and returns
//!   its [`ProcessOutput`]. The spec's working directory resolves like any
//!   other path, and `None` means the primary root, not the harness's own
//!   directory. A working directory outside the roots, missing, or not a
//!   directory fails with the same error a file operation would give, before
//!   anything starts.
//! - Remove [`verona_types::LOG_PRIVATE_ENV_VAR`] from the command's
//!   environment after all overrides, including in mounted guests.
//! - Only the working directory is confined. What the command itself reads
//!   and writes is not, because confining a process is the sandbox's job.
//! - When the command ends, by exiting, timing out or being cancelled, every
//!   process it started is stopped too, as the [process manager](crate::process)
//!   describes. Dropping the future returned by `run` stops them as well.
//! - [`Environment::shell`] names the shell that runs command lines there.
//!   A backend that cannot run commands keeps the default `run`, which fails
//!   with [`EnvError::Unsupported`].
//! - A host-staged packaged helper (#1591) is separate from workspace
//!   commands. Only a supported sandbox can grant a launch. The helper
//!   gets a fresh directory and its own executable from captured bytes.
//!   No guest environment or workspace path supplies the executable.
//!
//! ## Errors and concurrency
//!
//! - Errors are typed. A backend maps its failures to the closest
//!   [`EnvError`] variant and uses [`EnvError::Io`] or [`EnvError::Backend`]
//!   only when no specific variant fits. Every path in an error is the
//!   resolved path, so messages name the same file across backends.
//! - Implementations are `Send + Sync` and every method may be called
//!   concurrently. The trait is object safe, so callers can hold an
//!   `Arc<dyn Environment>`.
//! - Signatures use only `std::path` types, owned buffers and the types in
//!   this module, never `std::fs` types, so a backend need not be backed by
//!   a local file system.

use std::borrow::Borrow;
use std::ffi::OsString;
use std::fmt;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::SystemTime;

use async_trait::async_trait;
use verona_types::NormalizedPath;
use verona_types::error::ErrorChain;

use crate::process::{CommandSpec, ProcessError, ProcessOutput, Shell};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod package;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use package::StagedHelper;

/// The result type of every [`Environment`] operation.
pub type EnvResult<T> = Result<T, EnvError>;

/// A future that completes when a running command should stop, as
/// [`Environment::run`] takes it.
///
/// Box any `Send` future, such as a cancellation token's `cancelled()`, or
/// pass [`never_cancel`] for none.
pub type CancelSignal<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// A [`CancelSignal`] that never fires.
pub fn never_cancel() -> CancelSignal<'static> {
    Box::pin(std::future::pending())
}

/// A stable identifier for an environment, such as `local`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EnvironmentId(String);

impl EnvironmentId {
    /// Creates an identifier from any string.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Returns the identifier as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EnvironmentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What kind of backend an environment is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EnvironmentKind {
    /// The machine the harness runs on.
    Local,
    /// A fresh container per command, with a shared workspace (#189).
    Container,
    /// A fresh micro-VM per command, with a shared workspace (#189).
    MicroVm,
}

impl fmt::Display for EnvironmentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local => f.write_str("local"),
            Self::Container => f.write_str("container"),
            Self::MicroVm => f.write_str("micro-vm"),
        }
    }
}

/// The directories an environment's file operations are confined to.
///
/// All roots are absolute and lexically normalized. The primary root is the
/// working directory that relative paths resolve against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roots {
    primary: PathBuf,
    additional: Vec<PathBuf>,
}

impl Roots {
    /// Creates a root set with one primary root.
    ///
    /// # Errors
    ///
    /// Returns [`EnvError::InvalidPath`] if `primary` is not absolute.
    pub fn new(primary: impl Into<PathBuf>) -> EnvResult<Self> {
        Ok(Self {
            primary: absolute_root(primary.into())?,
            additional: Vec::new(),
        })
    }

    /// Adds another root that operations may reach by absolute path.
    ///
    /// # Errors
    ///
    /// Returns [`EnvError::InvalidPath`] if `root` is not absolute.
    pub fn with_additional(mut self, root: impl Into<PathBuf>) -> EnvResult<Self> {
        let root = absolute_root(root.into())?;
        if !self.iter().any(|existing| existing == root) {
            self.additional.push(root);
        }
        Ok(self)
    }

    /// The primary root, which relative paths resolve against.
    #[must_use]
    pub fn primary(&self) -> &Path {
        &self.primary
    }

    /// The roots other than the primary one, in the order they were added.
    #[must_use]
    pub fn additional(&self) -> &[PathBuf] {
        &self.additional
    }

    /// Iterates over every root, primary first.
    pub fn iter(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.primary.as_path()).chain(self.additional.iter().map(PathBuf::as_path))
    }

    /// Whether an absolute, normalized path lies within one of the roots.
    #[must_use]
    pub fn contains(&self, path: &Path) -> bool {
        self.iter().any(|root| path.starts_with(root))
    }

    /// The deepest root that holds an absolute, normalized path, or `None`
    /// when no root does.
    #[must_use]
    pub fn deepest(&self, path: &Path) -> Option<&Path> {
        self.iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
    }

    /// A path as the model and the client see it.
    ///
    /// A path under the primary root is shown relative to it, with `/`
    /// between components on every platform, and the primary root itself is
    /// `.`. Any other path, including one in an additional root, is shown
    /// absolute. Every tool that names a workspace path in its output uses
    /// this, so one file is always shown the same way. [`EnvError::describe`]
    /// does it for the paths in an error.
    #[must_use]
    pub fn display(&self, path: &Path) -> String {
        match path.strip_prefix(&self.primary) {
            Ok(relative) if relative.as_os_str().is_empty() => ".".to_owned(),
            Ok(relative) => {
                let mut shown = String::new();
                for component in relative.components() {
                    if !shown.is_empty() {
                        shown.push('/');
                    }
                    shown.push_str(&component.as_os_str().to_string_lossy());
                }
                shown
            }
            Err(_) => path.display().to_string(),
        }
    }

    /// Resolves a path against these roots without touching any file system.
    ///
    /// A relative path is joined onto the primary root. `.` and `..`
    /// components are then removed lexically.
    ///
    /// # Errors
    ///
    /// Returns [`EnvError::InvalidPath`] for an empty path and
    /// [`EnvError::OutsideRoots`] when the resolved path lies outside every
    /// root.
    pub fn resolve(&self, path: &Path) -> EnvResult<ResolvedPath> {
        if path.as_os_str().is_empty() {
            return Err(EnvError::InvalidPath {
                path: PathBuf::new(),
                reason: "the path is empty".to_owned(),
            });
        }
        let resolved = NormalizedPath::new(self.primary.join(path)).into_path_buf();
        if self.contains(&resolved) {
            Ok(ResolvedPath(resolved))
        } else {
            Err(EnvError::OutsideRoots { path: resolved })
        }
    }
}

fn absolute_root(root: PathBuf) -> EnvResult<PathBuf> {
    if root.is_absolute() {
        Ok(NormalizedPath::new(root).into_path_buf())
    } else {
        Err(EnvError::InvalidPath {
            path: root,
            reason: "a root must be an absolute path".to_owned(),
        })
    }
}

/// A path that [`Roots::resolve`] or [`Environment::resolve`] returned: it is
/// absolute and lexically normalized, and lies within one of the roots that
/// resolved it.
///
/// It is a spelling. Nothing touched the file system, so a symbolic link in it
/// can lead somewhere else, to a [`PhysicalPath`].
///
/// Only [`Roots::resolve`] makes one, so a function that takes one cannot be
/// given a path that was not resolved. The one error in this example is the
/// type of the argument:
///
/// ```compile_fail,E0308
/// use std::path::PathBuf;
/// use verona_exec::env::{ResolvedPath, Roots};
/// fn record_read(path: &ResolvedPath) {}
///
/// let roots = Roots::new(std::env::temp_dir())?;
/// let given = PathBuf::from("src/../notes.md");
/// record_read(&given); // error: expected `&ResolvedPath`
/// # Ok::<(), verona_exec::env::EnvError>(())
/// ```
///
/// The same code with the path resolved compiles:
///
/// ```
/// use std::path::PathBuf;
/// use verona_exec::env::{ResolvedPath, Roots};
/// fn record_read(path: &ResolvedPath) {}
///
/// let roots = Roots::new(std::env::temp_dir())?;
/// let given = PathBuf::from("src/../notes.md");
/// record_read(&roots.resolve(&given)?);
/// # Ok::<(), verona_exec::env::EnvError>(())
/// ```
///
/// It dereferences to a [`Path`], which every [`Environment`] operation takes.
/// Resolving it again returns the same path.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ResolvedPath(PathBuf);

impl ResolvedPath {
    /// The path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// The path as a `PathBuf`, which no longer says that it was resolved.
    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl Deref for ResolvedPath {
    type Target = Path;

    fn deref(&self) -> &Path {
        self.as_path()
    }
}

impl AsRef<Path> for ResolvedPath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

/// Lets a map with these keys be searched with a [`Path`]. The derived `Eq`,
/// `Ord` and `Hash` are those of the path inside.
impl Borrow<Path> for ResolvedPath {
    fn borrow(&self) -> &Path {
        self.as_path()
    }
}

/// Where a path leads in an environment with every symbolic link followed, as
/// [`Environment::physical_path`] reports it.
///
/// A policy that checks this path and then a mutation that uses it act on the
/// same file. It was within the roots when it was reported. The file system
/// can change after that, so check it again before a mutation.
///
/// Only the environments in this crate make one. Its field and its constructor
/// are private to the crate, so other code cannot make one from an arbitrary
/// path:
///
/// ```compile_fail,E0624
/// use std::path::PathBuf;
/// use verona_exec::env::{EnvError, Environment, PhysicalPath};
///
/// async fn target(env: &dyn Environment, given: PathBuf) -> Result<PhysicalPath, EnvError> {
///     Ok(PhysicalPath::new(given)) // error: `new` is private
/// }
/// ```
///
/// The same code with the environment asked compiles:
///
/// ```
/// use std::path::PathBuf;
/// use verona_exec::env::{EnvError, Environment, PhysicalPath};
///
/// async fn target(env: &dyn Environment, given: PathBuf) -> Result<PhysicalPath, EnvError> {
///     env.physical_path(&given).await
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PhysicalPath(PathBuf);

impl PhysicalPath {
    /// Takes `path` for where a path leads. Call this only where the links
    /// were followed and the end was checked against the roots.
    pub(crate) fn new(path: PathBuf) -> Self {
        Self(path)
    }

    /// The path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// The path as a `PathBuf`, which no longer says that links were followed.
    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl AsRef<Path> for PhysicalPath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

/// The kind of object at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileKind {
    /// A regular file.
    File,
    /// A directory.
    Dir,
    /// A symbolic link. [`Environment::metadata`] follows links, so only
    /// [`Environment::read_dir`] entries report this kind.
    Symlink,
    /// Anything else, such as a socket, pipe or device.
    Other,
}

/// Maps a file type to its kind. A file type read without following links,
/// as from [`std::fs::symlink_metadata`] or a directory entry, can be
/// [`FileKind::Symlink`]; one read through a link is its target's kind.
impl From<std::fs::FileType> for FileKind {
    fn from(file_type: std::fs::FileType) -> Self {
        if file_type.is_symlink() {
            Self::Symlink
        } else if file_type.is_dir() {
            Self::Dir
        } else if file_type.is_file() {
            Self::File
        } else {
            Self::Other
        }
    }
}

/// Metadata about one path, as [`Environment::metadata`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metadata {
    /// The kind of object, after following symbolic links.
    pub kind: FileKind,
    /// The size in bytes, after following symbolic links.
    pub len: u64,
    /// When the object was last modified, if the backend knows.
    pub modified: Option<SystemTime>,
    /// Whether the object is read-only.
    pub readonly: bool,
    /// Whether the path itself is a symbolic link.
    pub is_symlink: bool,
}

/// One child of a directory, as [`Environment::read_dir`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    /// The child's name within its directory.
    pub name: OsString,
    /// The child's resolved path.
    pub path: PathBuf,
    /// The child's kind, without following symbolic links.
    pub kind: FileKind,
}

/// A bounded sample of one directory, sorted by name within the sample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryPage {
    /// At most the requested number of entries.
    pub entries: Vec<DirEntry>,
    /// At least one more entry existed.
    pub truncated: bool,
}

/// The ways an [`Environment`] operation can fail.
#[derive(Debug, thiserror::Error)]
pub enum EnvError {
    /// The path is malformed, such as an empty path or a relative root.
    #[error("invalid path `{}`: {reason}", path.display())]
    InvalidPath {
        /// The path as given.
        path: PathBuf,
        /// Why the path is invalid.
        reason: String,
    },
    /// The resolved path lies outside every root.
    #[error("`{}` is outside the environment's roots", path.display())]
    OutsideRoots {
        /// The resolved path.
        path: PathBuf,
    },
    /// Following symbolic links leads outside every root, in the end or on
    /// the way.
    #[error("`{}` leads to `{}`, outside the environment's roots", path.display(), target.display())]
    EscapesRoots {
        /// The resolved path.
        path: PathBuf,
        /// The place outside the roots that following links leads to.
        target: PathBuf,
    },
    /// Nothing exists at the path.
    #[error("`{}` does not exist", path.display())]
    NotFound {
        /// The resolved path.
        path: PathBuf,
    },
    /// The operation needs a file but found a directory.
    #[error("`{}` is a directory", path.display())]
    IsADirectory {
        /// The resolved path.
        path: PathBuf,
    },
    /// The operation needs a directory but found something else.
    #[error("`{}` is not a directory", path.display())]
    NotADirectory {
        /// The resolved path.
        path: PathBuf,
    },
    /// The backend refused access to the path.
    #[error("permission denied for `{}`", path.display())]
    PermissionDenied {
        /// The resolved path.
        path: PathBuf,
    },
    /// The backend does not support the operation.
    #[error("{backend} environments do not support {operation}")]
    Unsupported {
        /// The backend's kind.
        backend: EnvironmentKind,
        /// The operation, such as `symbolic links`.
        operation: &'static str,
    },
    /// An I/O failure that no specific variant describes.
    #[error("{operation} `{}` failed", path.display())]
    Io {
        /// What was being done, such as `read`.
        operation: &'static str,
        /// The resolved path.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// A backend-specific failure, such as a lost connection to a container.
    #[error("environment backend failed")]
    Backend(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// A command could not be started or waited on.
    #[error(transparent)]
    Process(#[from] ProcessError),
}

impl EnvError {
    /// Maps an I/O error on `path` to the closest variant.
    #[must_use]
    pub fn from_io(operation: &'static str, path: &Path, source: std::io::Error) -> Self {
        let path = path.to_path_buf();
        match source.kind() {
            std::io::ErrorKind::NotFound => Self::NotFound { path },
            std::io::ErrorKind::PermissionDenied => Self::PermissionDenied { path },
            std::io::ErrorKind::IsADirectory => Self::IsADirectory { path },
            std::io::ErrorKind::NotADirectory => Self::NotADirectory { path },
            _ => Self::Io {
                operation,
                path,
                source,
            },
        }
    }

    /// This error and its causes for the model, with each path shown as
    /// [`Roots::display`] shows it.
    ///
    /// The error's own message has the resolved path, which is a second name
    /// for a file that the rest of a tool's text shows relative to the root.
    /// A path in a backend's or a process's own error stays as it is.
    #[must_use]
    pub fn describe(self, roots: &Roots) -> String {
        let shown = |path: PathBuf| PathBuf::from(roots.display(&path));
        let error = match self {
            Self::InvalidPath { path, reason } => Self::InvalidPath {
                path: shown(path),
                reason,
            },
            Self::OutsideRoots { path } => Self::OutsideRoots { path: shown(path) },
            Self::EscapesRoots { path, target } => Self::EscapesRoots {
                path: shown(path),
                target: shown(target),
            },
            Self::NotFound { path } => Self::NotFound { path: shown(path) },
            Self::IsADirectory { path } => Self::IsADirectory { path: shown(path) },
            Self::NotADirectory { path } => Self::NotADirectory { path: shown(path) },
            Self::PermissionDenied { path } => Self::PermissionDenied { path: shown(path) },
            Self::Io {
                operation,
                path,
                source,
            } => Self::Io {
                operation,
                path: shown(path),
                source,
            },
            error @ (Self::Unsupported { .. } | Self::Backend(_) | Self::Process(_)) => error,
        };
        ErrorChain::new(&error).to_string()
    }

    /// Whether this error means nothing exists at the path.
    #[must_use]
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound { .. })
    }
}

/// A place tools act on: the local machine now, containers and remote hosts
/// later.
///
/// See the [module documentation](self) for the contract every
/// implementation must meet.
#[async_trait]
pub trait Environment: Send + Sync + fmt::Debug {
    /// The environment's stable identifier.
    fn id(&self) -> &EnvironmentId;

    /// What kind of backend this is.
    fn kind(&self) -> EnvironmentKind;

    /// The directories file operations are confined to.
    fn roots(&self) -> &Roots;

    /// Whether the resolved workspace paths can be walked on this host.
    /// A mounted workspace shares files even when commands run elsewhere.
    fn has_host_files(&self) -> bool {
        self.kind() == EnvironmentKind::Local
    }

    /// Resolves a path against the roots without touching any file system.
    ///
    /// The default implementation calls [`Roots::resolve`]. A backend may
    /// override it to accept other spellings of its roots, and still gets its
    /// answer from [`Roots::resolve`], which alone makes a [`ResolvedPath`].
    ///
    /// # Errors
    ///
    /// Returns [`EnvError::InvalidPath`] or [`EnvError::OutsideRoots`].
    fn resolve(&self, path: &Path) -> EnvResult<ResolvedPath> {
        self.roots().resolve(path)
    }

    /// Reads a whole file.
    async fn read(&self, path: &Path) -> EnvResult<Vec<u8>>;

    /// Read at most `max_bytes` bytes from a regular file, including when it
    /// grows while being read. Backends without bounded reads return an error.
    async fn read_prefix(&self, _path: &Path, _max_bytes: usize) -> EnvResult<Vec<u8>> {
        Err(EnvError::Unsupported {
            backend: self.kind(),
            operation: "bounded file reads",
        })
    }

    /// Replaces a file's contents atomically, creating it and any missing
    /// parent directories.
    async fn write_atomic(&self, path: &Path, contents: &[u8]) -> EnvResult<()>;

    /// Resolve the physical target used for path policy and alias checks before a mutation.
    ///
    /// There is no default. A lexical one would let any implementation outside
    /// this crate turn a path that it chose into a [`PhysicalPath`].
    async fn physical_path(&self, path: &Path) -> EnvResult<PhysicalPath>;

    /// Reads where the symbolic link at `path` points, without following it,
    /// or returns `None` when something other than a link is there.
    ///
    /// This lets a path policy follow a path one link at a time and check
    /// each hop, where [`Environment::physical_path`] reports only the end.
    /// `path` must be absolute. Unlike the other file operations it may lie
    /// outside the roots, because links can lead out of the roots and back.
    /// Links in the directories above `path` are followed; the last
    /// component is not. The target comes back as stored, so a relative one
    /// is relative to the link's directory. It reads link targets only,
    /// never file contents.
    ///
    /// The default reports no links, for backends without them. A backend
    /// whose [`Environment::physical_path`] follows links must implement
    /// this too.
    ///
    /// # Errors
    ///
    /// Returns [`EnvError::InvalidPath`] for a relative path,
    /// [`EnvError::NotFound`] when nothing is at the path, and
    /// [`EnvError::NotADirectory`] when a directory above it is a file.
    async fn read_link(&self, _path: &Path) -> EnvResult<Option<PathBuf>> {
        Ok(None)
    }

    /// Unlink a file inside the environment. Directory removal is outside this operation.
    async fn remove_file(&self, _path: &Path) -> EnvResult<()> {
        Err(EnvError::Unsupported {
            backend: self.kind(),
            operation: "file removal",
        })
    }

    /// Reports metadata about a path, following symbolic links.
    async fn metadata(&self, path: &Path) -> EnvResult<Metadata>;

    /// Lists a directory's direct children, sorted by name.
    async fn read_dir(&self, path: &Path) -> EnvResult<Vec<DirEntry>>;

    /// Enumerate at most `max_entries` children plus one lookahead. The
    /// selected subset follows backend enumeration order and is returned
    /// sorted by name.
    async fn read_dir_prefix(&self, _path: &Path, _max_entries: usize) -> EnvResult<DirectoryPage> {
        Err(EnvError::Unsupported {
            backend: self.kind(),
            operation: "bounded directory listings",
        })
    }

    /// Whether anything exists at a path, following symbolic links.
    async fn exists(&self, path: &Path) -> EnvResult<bool>;

    /// The shell that runs command lines in this environment.
    ///
    /// The default is the platform's standard shell, [`Shell::system`].
    fn shell(&self) -> Shell {
        Shell::system()
    }

    /// Whether a new session must journal the start of a login probe before
    /// any profile can run. Other backends require no startup action.
    #[cfg(unix)]
    fn probes_login(&self) -> bool {
        false
    }

    /// Resolve a host-enabled login environment for this session. Backends
    /// without a login shell and already-bound environments return `None`.
    /// Apply the returned environment only after committing its snapshot.
    #[cfg(unix)]
    async fn session_login(
        &self,
        _session: verona_model::id::SessionId,
        _previous: Option<crate::login::LoginSnapshot>,
    ) -> Option<crate::login::LoginBinding> {
        None
    }

    /// Runs a command to completion and returns its captured output.
    ///
    /// The working directory in `spec` resolves against the roots, and `None`
    /// means the primary root. The command stops early if its timeout passes
    /// or `cancel` completes; the result's
    /// [`outcome`](ProcessOutput::outcome) says which.
    ///
    /// The default implementation fails with [`EnvError::Unsupported`], for
    /// backends that cannot run commands.
    ///
    /// # Errors
    ///
    /// The errors of [`Environment::resolve`] and [`EnvError::EscapesRoots`],
    /// [`EnvError::NotFound`] or [`EnvError::NotADirectory`] for a working
    /// directory that cannot be used, and [`EnvError::Process`] when the
    /// command cannot be started or waited on.
    async fn run(&self, spec: CommandSpec, cancel: CancelSignal<'_>) -> EnvResult<ProcessOutput> {
        drop((spec, cancel));
        Err(EnvError::Unsupported {
            backend: self.kind(),
            operation: "running commands",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots() -> Roots {
        Roots::new(abs("/work/project"))
            .unwrap()
            .with_additional(abs("/work/shared"))
            .unwrap()
    }

    /// Turns a Unix-style absolute path into one that is absolute on this
    /// platform.
    fn abs(path: &str) -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(format!("C:{path}"))
        } else {
            PathBuf::from(path)
        }
    }

    #[test]
    fn relative_paths_resolve_against_the_primary_root() {
        let roots = roots();
        assert_eq!(
            roots.resolve(Path::new("src/lib.rs")).unwrap().as_path(),
            abs("/work/project/src/lib.rs")
        );
        assert_eq!(
            roots.resolve(Path::new(".")).unwrap().as_path(),
            abs("/work/project")
        );
        assert_eq!(
            roots.resolve(Path::new("./a/../b/./c")).unwrap().as_path(),
            abs("/work/project/b/c")
        );
    }

    #[test]
    fn absolute_paths_in_any_root_resolve() {
        let roots = roots();
        assert_eq!(
            roots.resolve(&abs("/work/shared/x")).unwrap().as_path(),
            abs("/work/shared/x")
        );
        assert_eq!(
            roots
                .resolve(&abs("/work/project/../shared/y"))
                .unwrap()
                .as_path(),
            abs("/work/shared/y")
        );
    }

    #[test]
    fn paths_outside_the_roots_are_rejected() {
        let roots = roots();
        for path in ["../other", "../../etc/passwd", "a/../../../x"] {
            let err = roots.resolve(Path::new(path)).unwrap_err();
            assert!(
                matches!(err, EnvError::OutsideRoots { .. }),
                "{path}: {err}"
            );
        }
        let err = roots.resolve(&abs("/etc/passwd")).unwrap_err();
        assert!(matches!(err, EnvError::OutsideRoots { .. }));
        // A sibling that shares a string prefix is not inside the root.
        let err = roots.resolve(&abs("/work/project-other/x")).unwrap_err();
        assert!(matches!(err, EnvError::OutsideRoots { .. }));
    }

    #[test]
    fn empty_paths_and_relative_roots_are_invalid() {
        let err = roots().resolve(Path::new("")).unwrap_err();
        assert!(matches!(err, EnvError::InvalidPath { .. }));
        let err = Roots::new("relative").unwrap_err();
        assert!(matches!(err, EnvError::InvalidPath { .. }));
    }

    #[test]
    fn the_deepest_root_holds_a_path() {
        let roots = roots()
            .with_additional(abs("/work/project/vendor"))
            .unwrap();
        for (path, root) in [
            ("/work/project", Some("/work/project")),
            ("/work/project/vendored", Some("/work/project")),
            ("/work/project/vendor/x", Some("/work/project/vendor")),
            ("/work/shared/x", Some("/work/shared")),
            ("/work", None),
        ] {
            assert_eq!(
                roots.deepest(&abs(path)),
                root.map(abs).as_deref(),
                "{path}"
            );
        }
    }

    #[test]
    fn roots_are_normalized_and_deduplicated() {
        let roots = Roots::new(abs("/work/./project/"))
            .unwrap()
            .with_additional(abs("/work/project"))
            .unwrap();
        assert_eq!(roots.primary(), abs("/work/project"));
        assert_eq!(roots.additional(), Vec::<PathBuf>::new());
    }

    #[test]
    fn paths_display_relative_to_the_primary_root() {
        let roots = roots();
        assert_eq!(roots.display(&abs("/work/project")), ".");
        assert_eq!(
            roots.display(&abs("/work/project/src/lib.rs")),
            "src/lib.rs"
        );
        assert_eq!(
            roots.display(&abs("/work/project").join("a").join("b.rs")),
            "a/b.rs"
        );
        assert_eq!(
            roots.display(&abs("/work/shared/x.rs")),
            abs("/work/shared/x.rs").display().to_string()
        );
        assert_eq!(
            roots.display(&abs("/etc/passwd")),
            abs("/etc/passwd").display().to_string()
        );
        // A sibling that shares a string prefix is not under the root.
        assert_eq!(
            roots.display(&abs("/work/project-other/x")),
            abs("/work/project-other/x").display().to_string()
        );
    }

    /// A path in the primary root is shown relative to it, and a path in
    /// another root or outside all of them is absolute.
    #[test]
    fn an_error_describes_its_paths_as_the_model_sees_them() {
        let source = || std::io::Error::other("the disk is on fire");
        let (inside, shared, outside) = (
            abs("/work/project/src/lib.rs"),
            abs("/work/shared/x.rs"),
            abs("/etc/passwd"),
        );
        let (shared_shown, outside_shown) = (shared.display(), outside.display());
        for (error, expected) in [
            (
                EnvError::InvalidPath {
                    path: inside.clone(),
                    reason: "it is odd".to_owned(),
                },
                "invalid path `src/lib.rs`: it is odd".to_owned(),
            ),
            (
                EnvError::OutsideRoots {
                    path: outside.clone(),
                },
                format!("`{outside_shown}` is outside the environment's roots"),
            ),
            (
                EnvError::EscapesRoots {
                    path: inside.clone(),
                    target: outside.clone(),
                },
                format!("`src/lib.rs` leads to `{outside_shown}`, outside the environment's roots"),
            ),
            (
                EnvError::NotFound {
                    path: inside.clone(),
                },
                "`src/lib.rs` does not exist".to_owned(),
            ),
            (
                EnvError::NotFound {
                    path: shared.clone(),
                },
                format!("`{shared_shown}` does not exist"),
            ),
            (
                EnvError::IsADirectory {
                    path: abs("/work/project"),
                },
                "`.` is a directory".to_owned(),
            ),
            (
                EnvError::NotADirectory {
                    path: inside.clone(),
                },
                "`src/lib.rs` is not a directory".to_owned(),
            ),
            (
                EnvError::PermissionDenied {
                    path: inside.clone(),
                },
                "permission denied for `src/lib.rs`".to_owned(),
            ),
            (
                EnvError::from_io("read", &inside, source()),
                "read `src/lib.rs` failed: the disk is on fire".to_owned(),
            ),
            (
                EnvError::Backend(Box::new(source())),
                "environment backend failed: the disk is on fire".to_owned(),
            ),
        ] {
            assert_eq!(error.describe(&roots()), expected);
        }
    }

    #[test]
    fn file_kind_comes_from_the_file_type() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "x").unwrap();
        let kind =
            |path: &Path| FileKind::from(std::fs::symlink_metadata(path).unwrap().file_type());
        assert_eq!(kind(&file), FileKind::File);
        assert_eq!(kind(dir.path()), FileKind::Dir);
        // Creating a link on Windows needs a privilege, and `UnixListener`
        // is Unix-only, so the link and socket cases run on Unix only.
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert_eq!(kind(&link), FileKind::Symlink);
            let followed = std::fs::metadata(&link).unwrap().file_type();
            assert_eq!(FileKind::from(followed), FileKind::File);
            let socket = dir.path().join("socket");
            let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            assert_eq!(kind(&socket), FileKind::Other);
        }
    }

    #[test]
    fn io_errors_map_to_specific_variants() {
        let path = Path::new("x");
        let not_found = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(EnvError::from_io("read", path, not_found).is_not_found());
        let other = std::io::Error::other("boom");
        assert!(matches!(
            EnvError::from_io("read", path, other),
            EnvError::Io {
                operation: "read",
                ..
            }
        ));
    }
}
