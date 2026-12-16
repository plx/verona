//! Path protection: the workspace boundary and protected paths.
//!
//! Owned by #67 (Path protection).
//!
//! A [`PathPolicy`] decides whether a tool may read or write a path. It
//! answers two questions about the path's canonical form, after every
//! symlink has been resolved:
//!
//! 1. **Boundary.** Is the path inside the workspace root, or inside one of
//!    the additional [allowed roots](PathPolicyBuilder::allow_root)? A
//!    read-only root admits reads and refuses writes.
//! 2. **Protection.** Does the path match a [protected pattern](ProtectedPath)?
//!    Some patterns refuse writes only (such as `.git/` internals). Others
//!    refuse reads and writes (such as credential files).
//!
//! [`PathPolicy::check`] also works for a path that does not exist yet, such
//! as a file a write tool is about to create. It resolves the deepest
//! ancestor that exists, then appends the remaining components. A dangling
//! symlink along the way is followed to its target, so a link that points
//! outside the workspace cannot be used to create a file there.
//!
//! This is a policy check, not a sandbox. The file system can change between
//! the check and the access, so the OS sandbox (`verona-sandbox`) remains the
//! enforcement layer for anything a process does on its own.

use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};

use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};

/// The most symlinks [`PathPolicy::check`] follows by hand while resolving
/// one path, matching the usual `SYMLOOP_MAX` of 40.
const MAX_SYMLINK_HOPS: usize = 40;

/// The kind of access a tool wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// Reading a file, listing a directory, or searching.
    Read,
    /// Creating, changing, renaming, or deleting a file or directory.
    Write,
}

impl fmt::Display for Access {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Read => "read",
            Self::Write => "write",
        })
    }
}

/// What an allowed root outside the workspace admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootAccess {
    /// Reads only. Writes under this root are refused.
    ReadOnly,
    /// Reads and writes, like the workspace itself.
    ReadWrite,
}

impl RootAccess {
    fn admits(self, access: Access) -> bool {
        match self {
            Self::ReadOnly => access == Access::Read,
            Self::ReadWrite => true,
        }
    }
}

/// Which kinds of access a protected pattern refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protection {
    /// Reads are allowed and writes are refused.
    WriteOnly,
    /// Reads and writes are both refused.
    ReadWrite,
}

impl Protection {
    fn refuses(self, access: Access) -> bool {
        match self {
            Self::WriteOnly => access == Access::Write,
            Self::ReadWrite => true,
        }
    }
}

/// A glob pattern for paths that tools must not touch.
///
/// Patterns are matched against the canonical absolute path, so a pattern
/// that should apply anywhere starts with `**/`, such as `**/.git/**`. An
/// absolute pattern such as `/etc/**` applies to that location only. `*`
/// and `?` do not match `/`; `**` matches any number of directories.
///
/// A pattern ending in `/**` also protects the directory itself, so that
/// the directory cannot be renamed or deleted as a whole. A check covers the
/// path it is given: a tool that changes a directory tree recursively must
/// check what the tree contains.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProtectedPath {
    /// The glob pattern.
    pub pattern: String,
    /// Which kinds of access the pattern refuses.
    pub protection: Protection,
}

impl ProtectedPath {
    /// A pattern that refuses writes and allows reads.
    #[must_use]
    pub fn write_only(pattern: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
            protection: Protection::WriteOnly,
        }
    }

    /// A pattern that refuses reads and writes.
    #[must_use]
    pub fn read_write(pattern: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
            protection: Protection::ReadWrite,
        }
    }
}

/// Git internals: readable, never written by file tools.
const DEFAULT_WRITE_PROTECTED: &[&str] = &["**/.git", "**/.git/**"];

/// Credential and secret files: neither read nor written.
const DEFAULT_READ_WRITE_PROTECTED: &[&str] = &[
    "**/.env",
    "**/.env.*",
    "**/.ssh/**",
    "**/.gnupg/**",
    "**/.aws/credentials",
    "**/.config/gcloud/**",
    "**/.azure/**",
    "**/.kube/config",
    "**/.docker/config.json",
    "**/.config/gh/hosts.yml",
    "**/.git-credentials",
    "**/.netrc",
    "**/.pgpass",
    "**/*.pem",
    "**/*.key",
    "**/*.p12",
    "**/*.pfx",
    "**/id_rsa",
    "**/id_dsa",
    "**/id_ecdsa",
    "**/id_ed25519",
];

/// Templates that look like secret files but are meant to be shared.
const DEFAULT_EXEMPT: &[&str] = &[
    "**/.env.example",
    "**/.env.sample",
    "**/.env.template",
    "**/.env.dist",
];

/// The protected paths a [`PathPolicy`] starts with: `.git/` internals
/// (write-protected) and common credential files (read- and
/// write-protected).
#[must_use]
pub fn default_protected_paths() -> Vec<ProtectedPath> {
    DEFAULT_WRITE_PROTECTED
        .iter()
        .map(|p| ProtectedPath::write_only(*p))
        .chain(
            DEFAULT_READ_WRITE_PROTECTED
                .iter()
                .map(|p| ProtectedPath::read_write(*p)),
        )
        .collect()
}

/// The exemptions a [`PathPolicy`] starts with: shared templates such as
/// `.env.example` that would otherwise match `**/.env.*`.
#[must_use]
pub fn default_exempt_paths() -> Vec<String> {
    DEFAULT_EXEMPT.iter().map(|p| (*p).to_owned()).collect()
}

/// An error building a [`PathPolicy`].
#[derive(Debug, thiserror::Error)]
pub enum PathPolicyError {
    /// A root could not be canonicalized, usually because it does not exist.
    #[error("cannot resolve root {path}: {source}")]
    Root {
        /// The root as given.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// A protected or exempt pattern is not a valid glob.
    #[error("invalid path pattern {pattern:?}: {source}")]
    Pattern {
        /// The pattern as given.
        pattern: String,
        /// The underlying error.
        #[source]
        source: globset::Error,
    },
}

/// Why [`PathPolicy::check`] refused a path.
#[derive(Debug, thiserror::Error)]
pub enum PathViolation {
    /// The resolved path is outside the workspace and every allowed root.
    #[error("{path} is outside the workspace")]
    OutsideWorkspace {
        /// The canonical path.
        path: PathBuf,
    },
    /// The resolved path is inside a read-only root and a write was asked.
    #[error("{path} is in a read-only root ({root})")]
    ReadOnlyRoot {
        /// The canonical path.
        path: PathBuf,
        /// The canonical read-only root that contains it.
        root: PathBuf,
    },
    /// The resolved path matches a protected pattern for this access.
    #[error("{access} access to {path} is refused: it matches protected pattern {pattern:?}")]
    Protected {
        /// The canonical path.
        path: PathBuf,
        /// The access that was asked.
        access: Access,
        /// The first protected pattern that matched.
        pattern: String,
    },
    /// A path that does not exist yet uses `..` after its first missing
    /// component, so it cannot be resolved safely.
    #[error("{path} uses `..` below a directory that does not exist")]
    ParentOfMissing {
        /// The path as given.
        path: PathBuf,
    },
    /// Resolving the path followed too many symlinks.
    #[error("{path} has too many levels of symbolic links")]
    SymlinkLoop {
        /// The path as given.
        path: PathBuf,
    },
    /// The file system refused to resolve the path, for example because a
    /// component is a regular file or a directory is not searchable.
    #[error("cannot resolve {path}: {source}")]
    Unresolvable {
        /// The path being resolved when the error happened.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
}

/// A path that [`PathPolicy::check`] allowed.
///
/// A `CheckedPath` is proof of a policy decision, so only
/// [`PathPolicy::check`] and [`PathPolicy::check_after_unlink`] make one. Its
/// fields are private, and code outside this crate cannot build one from an
/// arbitrary path:
///
/// ```compile_fail,E0451
/// use std::path::PathBuf;
/// use verona_permissions::paths::{Access, CheckedPath, PathPolicy};
/// # fn policy() -> PathPolicy { unimplemented!() }
///
/// let policy = policy();
/// let path = PathBuf::from("/etc/shadow");
/// let checked: CheckedPath = CheckedPath { canonical: path, exists: true }; // error: private fields
/// assert!(checked.exists());
/// ```
///
/// The same code with the path checked by the policy compiles:
///
/// ```no_run
/// use std::path::PathBuf;
/// use verona_permissions::paths::{Access, CheckedPath, PathPolicy};
/// # fn policy() -> PathPolicy { unimplemented!() }
///
/// let policy = policy();
/// let path = PathBuf::from("/etc/shadow");
/// let checked: CheckedPath = policy.check(&path, Access::Read).unwrap();
/// assert!(checked.exists());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedPath {
    canonical: PathBuf,
    exists: bool,
}

impl CheckedPath {
    /// The canonical absolute path, with every symlink resolved. For a path
    /// that does not exist yet, the deepest existing ancestor is canonical
    /// and the missing components follow it as given.
    #[must_use]
    pub fn canonical(&self) -> &Path {
        &self.canonical
    }

    /// Whether the path existed when it was checked.
    #[must_use]
    pub fn exists(&self) -> bool {
        self.exists
    }
}

#[derive(Debug, Clone)]
struct AllowedRoot {
    path: PathBuf,
    access: RootAccess,
}

/// Builds a [`PathPolicy`]. Start from [`PathPolicy::builder`].
#[derive(Debug, Clone)]
pub struct PathPolicyBuilder {
    workspace: PathBuf,
    allowed: Vec<(PathBuf, RootAccess)>,
    protected: Vec<ProtectedPath>,
    exempt: Vec<String>,
    case_insensitive: bool,
}

impl PathPolicyBuilder {
    /// Adds a root outside the workspace that tools may use.
    #[must_use]
    pub fn allow_root(mut self, path: impl Into<PathBuf>, access: RootAccess) -> Self {
        self.allowed.push((path.into(), access));
        self
    }

    /// Adds a protected pattern.
    #[must_use]
    pub fn protect(mut self, protected: ProtectedPath) -> Self {
        self.protected.push(protected);
        self
    }

    /// Adds a pattern that is never treated as protected, even when a
    /// protected pattern matches it.
    #[must_use]
    pub fn exempt(mut self, pattern: impl Into<String>) -> Self {
        self.exempt.push(pattern.into());
        self
    }

    /// Drops the default protected patterns and exemptions. Patterns added
    /// through [`protect`](Self::protect) and [`exempt`](Self::exempt) are
    /// kept, unless they repeat a default.
    #[must_use]
    pub fn without_defaults(mut self) -> Self {
        let defaults = default_protected_paths();
        self.protected.retain(|p| !defaults.contains(p));
        let exempt = default_exempt_paths();
        self.exempt.retain(|p| !exempt.contains(p));
        self
    }

    /// Sets whether patterns ignore case. Defaults to `true` on macOS and
    /// Windows, whose default file systems ignore case, and `false`
    /// elsewhere.
    #[must_use]
    pub fn case_insensitive(mut self, yes: bool) -> Self {
        self.case_insensitive = yes;
        self
    }

    /// Canonicalizes the roots and compiles the patterns.
    ///
    /// # Errors
    ///
    /// Returns [`PathPolicyError::Root`] if a root cannot be canonicalized
    /// and [`PathPolicyError::Pattern`] if a pattern is not a valid glob.
    pub fn build(self) -> Result<PathPolicy, PathPolicyError> {
        let canonical_root = |path: PathBuf| {
            std::fs::canonicalize(&path).map_err(|source| PathPolicyError::Root { path, source })
        };
        let workspace = canonical_root(self.workspace)?;
        let allowed = self
            .allowed
            .into_iter()
            .map(|(path, access)| {
                Ok(AllowedRoot {
                    path: canonical_root(path)?,
                    access,
                })
            })
            .collect::<Result<Vec<_>, PathPolicyError>>()?;

        let case_insensitive = self.case_insensitive;
        let compile = |pattern: &str| {
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .case_insensitive(case_insensitive)
                .build()
                .map_err(|source| PathPolicyError::Pattern {
                    pattern: pattern.to_owned(),
                    source,
                })
        };
        // A pattern for a directory's contents (`dir/**`) also covers the
        // directory itself, so it cannot be renamed or deleted wholesale.
        let mut protected_index = Vec::new();
        let mut protected_globs = Vec::new();
        for (index, protected) in self.protected.iter().enumerate() {
            protected_index.push(index);
            protected_globs.push(compile(&protected.pattern));
            if let Some(dir) = protected.pattern.strip_suffix("/**")
                && !dir.is_empty()
                && !dir.ends_with("**")
            {
                protected_index.push(index);
                protected_globs.push(compile(dir));
            }
        }
        let protected_set = build_set(protected_globs.into_iter())?;
        let exempt_set = build_set(self.exempt.iter().map(|p| compile(p)))?;

        Ok(PathPolicy {
            workspace,
            allowed,
            protected: self.protected,
            protected_index,
            protected_set,
            exempt_set,
        })
    }
}

fn build_set(
    globs: impl Iterator<Item = Result<Glob, PathPolicyError>>,
) -> Result<GlobSet, PathPolicyError> {
    let mut builder = GlobSetBuilder::new();
    for glob in globs {
        builder.add(glob?);
    }
    builder.build().map_err(|source| PathPolicyError::Pattern {
        pattern: String::from("<set>"),
        source,
    })
}

/// The workspace boundary and protected-path list for one session.
///
/// See the [module documentation](self) for what a check does.
#[derive(Debug, Clone)]
pub struct PathPolicy {
    workspace: PathBuf,
    allowed: Vec<AllowedRoot>,
    protected: Vec<ProtectedPath>,
    /// Maps each glob in `protected_set` to its entry in `protected`.
    protected_index: Vec<usize>,
    protected_set: GlobSet,
    exempt_set: GlobSet,
}

impl PathPolicy {
    /// Starts a policy for `workspace` with the default protected patterns
    /// and exemptions.
    #[must_use]
    pub fn builder(workspace: impl Into<PathBuf>) -> PathPolicyBuilder {
        PathPolicyBuilder {
            workspace: workspace.into(),
            allowed: Vec::new(),
            protected: default_protected_paths(),
            exempt: default_exempt_paths(),
            case_insensitive: cfg!(any(target_os = "macos", target_os = "windows")),
        }
    }

    /// A policy for `workspace` with the defaults and no other roots.
    ///
    /// # Errors
    ///
    /// Returns [`PathPolicyError::Root`] if `workspace` cannot be
    /// canonicalized.
    pub fn new(workspace: impl Into<PathBuf>) -> Result<Self, PathPolicyError> {
        Self::builder(workspace).build()
    }

    /// The canonical workspace root.
    #[must_use]
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// The protected patterns, in the order they were added.
    #[must_use]
    pub fn protected_paths(&self) -> &[ProtectedPath] {
        &self.protected
    }

    /// Checks whether `access` to `path` is allowed.
    ///
    /// A relative `path` is taken relative to the workspace root, not the
    /// process's current directory. The path need not exist: see
    /// [`resolve`] for how a missing path is resolved.
    ///
    /// # Errors
    ///
    /// Returns a [`PathViolation`] saying why the access is refused, or why
    /// the path could not be resolved.
    pub fn check(&self, path: &Path, access: Access) -> Result<CheckedPath, PathViolation> {
        let absolute = self.workspace.join(path);
        let (canonical, exists) = resolve(&absolute)?;
        self.check_target(canonical, exists, access)
    }

    /// Authorize a target which may become reachable after an earlier unlink.
    /// A regular file can become a directory during a multi-file patch. Its
    /// replacement occupies the entry in its real parent, even for a final symlink.
    ///
    /// # Errors
    /// Returns the ordinary path violation for inaccessible or protected targets.
    pub fn check_after_unlink(
        &self,
        path: &Path,
        removed: &Path,
        access: Access,
    ) -> Result<CheckedPath, PathViolation> {
        let failed = match self.check(path, access) {
            Ok(checked) => return Ok(checked),
            Err(err) => err,
        };
        if !matches!(&failed, PathViolation::Unresolvable { source, .. } if source.kind() == io::ErrorKind::NotADirectory)
        {
            return Err(failed);
        }
        let absolute = self.workspace.join(path);
        let removed = self.workspace.join(removed);
        let Some(parent) = removed.parent() else {
            return Err(failed);
        };
        if !absolute.starts_with(&removed) || absolute == removed {
            return Err(failed);
        }
        let Ok(suffix) = absolute.strip_prefix(parent) else {
            return Err(failed);
        };
        if !suffix
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return Err(failed);
        }
        let (real_parent, _) = resolve(parent)?;
        self.check_target(real_parent.join(suffix), false, access)
    }

    fn check_target(
        &self,
        canonical: PathBuf,
        exists: bool,
        access: Access,
    ) -> Result<CheckedPath, PathViolation> {
        if !canonical.starts_with(&self.workspace) {
            let root = self
                .allowed
                .iter()
                .filter(|root| canonical.starts_with(&root.path))
                .max_by_key(|root| root.path.components().count())
                .ok_or_else(|| PathViolation::OutsideWorkspace {
                    path: canonical.clone(),
                })?;
            if !root.access.admits(access) {
                return Err(PathViolation::ReadOnlyRoot {
                    path: canonical,
                    root: root.path.clone(),
                });
            }
        }

        if !self.exempt_set.is_match(&canonical) {
            let refused = self
                .protected_set
                .matches(&canonical)
                .into_iter()
                .map(|glob| &self.protected[self.protected_index[glob]])
                .find(|p| p.protection.refuses(access));
            if let Some(protected) = refused {
                return Err(PathViolation::Protected {
                    path: canonical,
                    access,
                    pattern: protected.pattern.clone(),
                });
            }
        }

        Ok(CheckedPath { canonical, exists })
    }
}

/// Resolves `path` to a canonical absolute path, whether or not it exists.
///
/// For an existing path this is [`std::fs::canonicalize`]. Otherwise the
/// deepest existing ancestor is canonicalized and the missing components are
/// appended. If that ancestor is a dangling symlink, its target is resolved
/// in turn, up to 40 links. A `..` after the first missing component is
/// refused, because its meaning would depend on directories that do not
/// exist yet. Returns the path and whether it existed.
///
/// A relative `path` is resolved against the process's current directory.
///
/// # Errors
///
/// Returns [`PathViolation::ParentOfMissing`], [`PathViolation::SymlinkLoop`],
/// or [`PathViolation::Unresolvable`].
pub fn resolve(path: &Path) -> Result<(PathBuf, bool), PathViolation> {
    resolve_hops(path, path, 0)
}

fn resolve_hops(
    original: &Path,
    path: &Path,
    hops: usize,
) -> Result<(PathBuf, bool), PathViolation> {
    if hops > MAX_SYMLINK_HOPS {
        return Err(PathViolation::SymlinkLoop {
            path: original.to_path_buf(),
        });
    }
    // Rebuilding from components drops `.` and trailing separators. Both
    // make the OS follow a final symlink, which would hide a dangling link
    // from the `symlink_metadata` probe below.
    let normalized: PathBuf = path.components().collect();
    let path = normalized.as_path();
    let unresolvable = |at: &Path, source| PathViolation::Unresolvable {
        path: at.to_path_buf(),
        source,
    };

    for ancestor in path.ancestors() {
        if ancestor.as_os_str().is_empty() {
            // A relative path ran out of components: resolve from the
            // current directory.
            let cwd = std::env::current_dir().map_err(|e| unresolvable(path, e))?;
            return resolve_hops(original, &cwd.join(path), hops);
        }
        let base = match std::fs::canonicalize(ancestor) {
            Ok(base) => base,
            Err(canon_err) => match std::fs::symlink_metadata(ancestor) {
                // A component is a regular file, or a directory is not
                // searchable: the access would fail anyway.
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotADirectory | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    return Err(unresolvable(ancestor, e));
                }
                // Missing, or below a looping symlink (`ELOOP` has no
                // stable `ErrorKind`): try the next ancestor up. The walk
                // reaches the link itself, which is followed by hand below.
                Err(_) => continue,
                // Present but not resolvable: a dangling or looping symlink
                // is followed by hand; anything else is an error.
                Ok(meta) if meta.file_type().is_symlink() => {
                    let target =
                        std::fs::read_link(ancestor).map_err(|e| unresolvable(ancestor, e))?;
                    let parent = ancestor.parent().unwrap_or(ancestor);
                    let rest = path.strip_prefix(ancestor).unwrap_or(Path::new(""));
                    let next = parent.join(target).join(rest);
                    return resolve_hops(original, &next, hops + 1);
                }
                Ok(_) => return Err(unresolvable(ancestor, canon_err)),
            },
        };

        let exists = ancestor == path;
        let rest = path.strip_prefix(ancestor).unwrap_or(Path::new(""));
        let mut resolved = base;
        for component in rest.components() {
            match component {
                Component::Normal(name) => resolved.push(name),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(PathViolation::ParentOfMissing {
                        path: original.to_path_buf(),
                    });
                }
            }
        }
        return Ok((resolved, exists));
    }

    // Only reached if no ancestor, not even the root, could be found.
    Err(unresolvable(
        path,
        io::Error::new(io::ErrorKind::NotFound, "no ancestor exists"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A temporary directory removed on drop. The crate has no `tempfile`
    /// dependency, so the tests keep their own.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("verona-paths-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self(fs::canonicalize(&path).expect("canonicalize temp dir"))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A workspace `ws` and a sibling `outside`, both under one temp dir.
    fn fixture() -> (TempDir, PathBuf, PathBuf) {
        let tmp = TempDir::new();
        let ws = tmp.path().join("ws");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(ws.join("src")).expect("mkdir");
        fs::create_dir_all(&outside).expect("mkdir");
        fs::write(ws.join("src/main.rs"), "fn main() {}").expect("write");
        fs::write(outside.join("secret.txt"), "s").expect("write");
        (tmp, ws, outside)
    }

    fn policy(ws: &Path) -> PathPolicy {
        PathPolicy::new(ws).expect("policy")
    }

    #[test]
    fn allows_existing_and_new_files_in_the_workspace() {
        let (_tmp, ws, _) = fixture();
        let policy = policy(&ws);

        let read = policy
            .check(Path::new("src/main.rs"), Access::Read)
            .expect("read allowed");
        assert_eq!(read.canonical(), ws.join("src/main.rs"));
        assert!(read.exists());

        let new = policy
            .check(Path::new("src/new/deep/file.rs"), Access::Write)
            .expect("write allowed");
        assert_eq!(new.canonical(), ws.join("src/new/deep/file.rs"));
        assert!(!new.exists());
    }

    #[test]
    fn refuses_paths_outside_the_workspace() {
        let (_tmp, ws, outside) = fixture();
        let policy = policy(&ws);

        let err = policy
            .check(&outside.join("secret.txt"), Access::Read)
            .expect_err("outside");
        assert!(matches!(err, PathViolation::OutsideWorkspace { .. }));

        let err = policy
            .check(Path::new("../outside/new.txt"), Access::Write)
            .expect_err("dot-dot escape");
        assert!(matches!(err, PathViolation::OutsideWorkspace { .. }));
    }

    #[test]
    fn refuses_dot_dot_below_a_missing_directory() {
        let (_tmp, ws, _) = fixture();
        let err = policy(&ws)
            .check(Path::new("missing/../../outside/x"), Access::Write)
            .expect_err("unresolvable");
        assert!(matches!(err, PathViolation::ParentOfMissing { .. }));
    }

    #[test]
    fn refuses_a_path_below_a_regular_file() {
        let (_tmp, ws, _) = fixture();
        let err = policy(&ws)
            .check(Path::new("src/main.rs/new.rs"), Access::Write)
            .expect_err("not a directory");
        assert!(matches!(err, PathViolation::Unresolvable { .. }), "{err}");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn protected_patterns_use_the_host_default_case_policy() {
        let (_tmp, ws, _) = fixture();
        let policy = policy(&ws);
        assert!(matches!(
            policy.check(Path::new(".env"), Access::Write),
            Err(PathViolation::Protected { .. })
        ));
        let upper = policy.check(Path::new(".ENV"), Access::Write);
        if cfg!(target_os = "macos") {
            assert!(
                matches!(upper, Err(PathViolation::Protected { .. })),
                "{upper:?}"
            );
        } else {
            upper.expect("case-sensitive globs on Linux");
        }
    }

    #[test]
    fn refuses_a_write_to_a_protected_path() {
        let (_tmp, ws, _) = fixture();
        fs::create_dir_all(ws.join(".git")).expect("mkdir");
        fs::write(ws.join(".git/config"), "[core]").expect("write");
        let policy = policy(&ws);

        // Git internals are readable but not writable, existing or not.
        policy
            .check(Path::new(".git/config"), Access::Read)
            .expect("read .git/config");
        for target in [".git/config", ".git/hooks/pre-commit", ".git"] {
            let err = policy
                .check(Path::new(target), Access::Write)
                .expect_err(target);
            assert!(
                matches!(
                    err,
                    PathViolation::Protected {
                        access: Access::Write,
                        ..
                    }
                ),
                "{target}: {err}"
            );
        }

        // Credential files are neither readable nor writable.
        fs::write(ws.join(".env"), "KEY=1").expect("write");
        for access in [Access::Read, Access::Write] {
            let err = policy.check(Path::new(".env"), access).expect_err(".env");
            assert!(matches!(err, PathViolation::Protected { .. }));
        }
        // A protected directory cannot be renamed or deleted as a whole.
        fs::create_dir_all(ws.join(".ssh")).expect("mkdir");
        let err = policy
            .check(Path::new(".ssh"), Access::Write)
            .expect_err(".ssh dir");
        assert!(matches!(err, PathViolation::Protected { .. }));

        let err = policy
            .check(Path::new("certs/server.pem"), Access::Write)
            .expect_err("new pem");
        assert!(matches!(err, PathViolation::Protected { .. }));

        // A shared template is exempt.
        policy
            .check(Path::new(".env.example"), Access::Write)
            .expect(".env.example");
    }

    #[test]
    fn custom_protection_and_without_defaults() {
        let (_tmp, ws, _) = fixture();
        let policy = PathPolicy::builder(&ws)
            .without_defaults()
            .protect(ProtectedPath::write_only("**/Cargo.lock"))
            .build()
            .expect("policy");

        policy
            .check(Path::new(".env"), Access::Read)
            .expect("defaults dropped");
        policy
            .check(Path::new("Cargo.lock"), Access::Read)
            .expect("read lock");
        let err = policy
            .check(Path::new("Cargo.lock"), Access::Write)
            .expect_err("write lock");
        assert!(matches!(err, PathViolation::Protected { .. }));
    }

    #[test]
    fn allowed_roots_respect_their_access() {
        let (tmp, ws, outside) = fixture();
        let rw = tmp.path().join("scratch");
        fs::create_dir_all(&rw).expect("mkdir");
        let policy = PathPolicy::builder(&ws)
            .allow_root(&outside, RootAccess::ReadOnly)
            .allow_root(&rw, RootAccess::ReadWrite)
            .build()
            .expect("policy");

        policy
            .check(&outside.join("secret.txt"), Access::Read)
            .expect("read-only root reads");
        let err = policy
            .check(&outside.join("secret.txt"), Access::Write)
            .expect_err("read-only root writes");
        assert!(matches!(err, PathViolation::ReadOnlyRoot { .. }));
        policy
            .check(&rw.join("new.txt"), Access::Write)
            .expect("read-write root writes");
    }

    #[test]
    fn rejects_a_missing_workspace_and_a_bad_pattern() {
        let (tmp, ws, _) = fixture();
        assert!(matches!(
            PathPolicy::new(tmp.path().join("nope")),
            Err(PathPolicyError::Root { .. })
        ));
        assert!(matches!(
            PathPolicy::builder(&ws)
                .protect(ProtectedPath::read_write("a/[b"))
                .build(),
            Err(PathPolicyError::Pattern { .. })
        ));
    }

    #[cfg(unix)]
    mod symlinks {
        use super::*;
        use std::os::unix::fs::symlink;

        #[test]
        fn refuses_a_symlink_escape() {
            let (_tmp, ws, outside) = fixture();
            symlink(&outside, ws.join("escape")).expect("symlink dir");
            symlink(outside.join("secret.txt"), ws.join("link.txt")).expect("symlink file");
            let policy = policy(&ws);

            for target in ["escape/secret.txt", "link.txt", "escape"] {
                for access in [Access::Read, Access::Write] {
                    let err = policy.check(Path::new(target), access).expect_err(target);
                    assert!(
                        matches!(err, PathViolation::OutsideWorkspace { .. }),
                        "{target}: {err}"
                    );
                }
            }
        }

        #[test]
        fn resolves_a_new_file_under_a_symlinked_directory() {
            let (_tmp, ws, outside) = fixture();
            symlink(&outside, ws.join("escape")).expect("symlink out");
            symlink(ws.join("src"), ws.join("alias")).expect("symlink in");
            let policy = policy(&ws);

            // Through a link that leaves the workspace: refused.
            let err = policy
                .check(Path::new("escape/new/file.txt"), Access::Write)
                .expect_err("new file outside");
            assert!(matches!(err, PathViolation::OutsideWorkspace { .. }));

            // Through a link that stays inside: allowed, at the real path.
            let ok = policy
                .check(Path::new("alias/new/file.rs"), Access::Write)
                .expect("new file inside");
            assert_eq!(ok.canonical(), ws.join("src/new/file.rs"));
            assert!(!ok.exists());
        }

        #[test]
        fn follows_a_dangling_symlink_to_its_target() {
            let (_tmp, ws, outside) = fixture();
            symlink(outside.join("created.txt"), ws.join("dangling")).expect("symlink");
            symlink("src/later.rs", ws.join("relative")).expect("symlink");
            let policy = policy(&ws);

            // A trailing separator or `.` must not hide the link.
            for target in ["dangling", "dangling/", "dangling/.", "./dangling"] {
                let err = policy
                    .check(Path::new(target), Access::Write)
                    .expect_err(target);
                assert!(
                    matches!(err, PathViolation::OutsideWorkspace { .. }),
                    "{target}: {err}"
                );
            }

            let ok = policy
                .check(Path::new("relative"), Access::Write)
                .expect("dangling inside");
            assert_eq!(ok.canonical(), ws.join("src/later.rs"));
        }

        #[test]
        fn refuses_a_symlink_into_a_protected_path() {
            let (_tmp, ws, _) = fixture();
            fs::create_dir_all(ws.join(".git")).expect("mkdir");
            fs::write(ws.join(".git/config"), "[core]").expect("write");
            symlink(ws.join(".git/config"), ws.join("innocent")).expect("symlink");

            let err = policy(&ws)
                .check(Path::new("innocent"), Access::Write)
                .expect_err("protected via link");
            assert!(matches!(err, PathViolation::Protected { .. }));
        }

        #[test]
        fn reports_a_symlink_loop() {
            let (_tmp, ws, _) = fixture();
            symlink(ws.join("b"), ws.join("a")).expect("symlink");
            symlink(ws.join("a"), ws.join("b")).expect("symlink");

            let err = policy(&ws)
                .check(Path::new("a/file"), Access::Write)
                .expect_err("loop");
            assert!(matches!(err, PathViolation::SymlinkLoop { .. }), "{err}");
        }
    }
}
