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
//! # Every hop
//!
//! The policy answers both questions for every hop on the way as well
//! ([`verona_types::links`], #869): the path as given, each symlink, and
//! where each one points. So a chain of links that passes through a
//! protected directory is refused even when it leads back out to an ordinary
//! file, and so is one that leaves the workspace and returns.
//!
//! A symlink may still lead to a root itself or to a directory above one, and
//! may then lie outside every root, because it is part of another name for
//! that root. A checkout under `/var/folders` on macOS has its real path under
//! `/private/var`, and a workspace can be opened through a link to it. A path,
//! or an absolute link inside the workspace, may use such a name.
//!
//! # Missing paths
//!
//! [`PathPolicy::check`] also works for a path that does not exist yet, such
//! as a file a write tool is about to create. It resolves the deepest
//! ancestor that exists, then appends the remaining components. A dangling
//! symlink along the way is followed to its target, so a link that points
//! outside the workspace cannot be used to create a file there.
//!
//! # Not a sandbox
//!
//! This is a policy check, not a sandbox. The file system can change between
//! the check and the access, so the OS sandbox (`verona-sandbox`) remains the
//! enforcement layer for anything a process does on its own.

use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};

use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use verona_types::NormalizedPath;
use verona_types::links::{Hop, HopKind, LinkWalk, TooManyLinks};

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
/// Patterns are matched against absolute paths: the canonical path, and each
/// name the path had on the way there. So a pattern that should apply
/// anywhere starts with `**/`, such as `**/.git/**`. An absolute pattern such
/// as `/etc/**` applies to that location only. `*` and `?` do not match `/`;
/// `**` matches any number of directories.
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
    #[error("cannot resolve root {path}")]
    Root {
        /// The root as given.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// A protected or exempt pattern is not a valid glob.
    #[error("invalid path pattern {pattern:?}")]
    Pattern {
        /// The pattern as given.
        pattern: String,
        /// The underlying error.
        #[source]
        source: globset::Error,
    },
}

/// Why [`PathPolicy::check`] refused a path.
///
/// The first three name the path that was refused. It is the canonical path,
/// or a hop on the way to it when the canonical path itself is allowed.
#[derive(Debug, thiserror::Error)]
pub enum PathViolation {
    /// The path is outside the workspace and every allowed root.
    #[error("{path} is outside the workspace")]
    OutsideWorkspace {
        /// The canonical path or the hop.
        path: PathBuf,
    },
    /// The path is inside a read-only root and a write was asked.
    #[error("{path} is in a read-only root ({root})")]
    ReadOnlyRoot {
        /// The canonical path or the hop.
        path: PathBuf,
        /// The canonical read-only root that contains it.
        root: PathBuf,
    },
    /// The path matches a protected pattern for this access.
    #[error("{access} access to {path} is refused: it matches protected pattern {pattern:?}")]
    Protected {
        /// The canonical path or the hop.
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
    #[error("cannot resolve {path}")]
    Unresolvable {
        /// The path as given.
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
/// let checked: CheckedPath = CheckedPath { canonical: path, exists: true, route: vec![] }; // error: private fields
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
    route: Vec<PathBuf>,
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

    /// The names the path had on the way to its canonical path, absolute and
    /// in order, without repeats: the path as given, then the name each
    /// symlink gave it. It is empty for a path given by its canonical name.
    ///
    /// The policy allowed each of them. A permission rule that denies or asks
    /// must be held against them too, since the policy knows no rules.
    #[must_use]
    pub fn route(&self) -> &[PathBuf] {
        &self.route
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

    /// Sets whether patterns ignore case. Defaults to
    /// [`NormalizedPath::HOST_IGNORES_CASE`]: `true` on macOS and Windows,
    /// whose default file systems ignore case, and `false` elsewhere.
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
            case_insensitive: NormalizedPath::HOST_IGNORES_CASE,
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

    /// The same policy, which also admits reads of `path`, a canonical file or
    /// directory. Its protected patterns still apply there.
    #[must_use]
    pub fn admit_reads(mut self, path: PathBuf) -> Self {
        self.allowed.push(AllowedRoot {
            path,
            access: RootAccess::ReadOnly,
        });
        self
    }

    /// Checks whether `access` to `path` is allowed, at every hop of its
    /// resolution.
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
        let path = self.workspace.join(path);
        let followed = self.follow(&path);
        if access == Access::Read && !followed.as_ref().is_ok_and(|followed| followed.exists) {
            check_spelling(&path)?;
        }
        self.check_followed(followed?, access)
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
            .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(failed);
        }
        // Follow the links of the directory that stays, and take what will be
        // below it as spelled, at each hop.
        let mut followed = self.follow(parent)?;
        followed.canonical.push(suffix);
        followed.exists = false;
        for hop in &mut followed.hops {
            hop.rest.push(suffix);
        }
        self.check_followed(followed, access)
    }

    /// The violation for a name of `path`, whatever is behind that name: the
    /// first protected name on the way, the path as given first, or else the
    /// path as given when a read-only root holds it. `None` when `path` has no
    /// such name.
    ///
    /// This is for a caller that words a refusal by [`check`](Self::check) for
    /// someone who may not learn what is at a path. `check` looks at the end
    /// of the path first, so its answer for a link that it refuses depends on
    /// where that link leads. This one is the same whether a file, a link or
    /// nothing is there. `None` authorizes nothing.
    #[must_use]
    pub fn refused_by_name(&self, path: &Path, access: Access) -> Option<PathViolation> {
        let path = self.workspace.join(path);
        // `check` returns the error of a path that cannot be followed to its
        // end. The names up to there count here.
        let (walk, _) = walk_links(&path, self.root_of(&path).map(|(root, _)| root));
        let hops = walk.finish().hops;
        hops.iter()
            .filter(|hop| hop.kind != HopKind::Final)
            .flat_map(Hop::names)
            .find_map(|name| self.check_protection(&name, access).err())
            .or_else(|| {
                // A path in no root can be another name for one.
                self.root_of(&path)?;
                self.check_boundary(&path, access).err()
            })
    }

    /// Where `path` goes on below a file, what [`check`](Self::check) would say
    /// with nothing at that file. `None` when `path` is not below a file.
    ///
    /// This is for a caller that words a refusal, as
    /// [`refused_by_name`](Self::refused_by_name) is, and authorizes nothing.
    /// It is also `None` for a link that leaves the file with `..`. For a link
    /// whose own target goes on below the file, the names are the error that
    /// `check` returns with the file there.
    #[must_use]
    pub fn below_file(&self, path: &Path, access: Access) -> Option<BelowFile> {
        let path = self.workspace.join(path);
        // `check` refuses such a spelling whatever is there.
        check_spelling(&path).ok()?;
        let (walk, followed) = walk_links(&path, self.root_of(&path).map(|(root, _)| root));
        if !matches!(&followed, Err(PathViolation::Unresolvable { source, .. })
            if source.kind() == io::ErrorKind::NotADirectory)
        {
            return None;
        }
        let walked = walk.finish();
        let below = walked.missing;
        if !below
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        {
            return None;
        }
        let without = Followed {
            // absent-ok: for a caller that only words a refusal, a file that is
            // gone by now is as good as none.
            canonical: std::fs::canonicalize(&walked.existing).ok()?.join(&below),
            exists: false,
            hops: walked.hops,
        };
        let path_names = self.check_followed(without, access).map(|checked| {
            let mut names = vec![checked.canonical];
            names.extend(checked.route);
            names
        });
        let file_names: Vec<PathBuf> = path_names
            .iter()
            .flatten()
            .filter(|name| name.ends_with(&below))
            .filter_map(|name| name.ancestors().nth(below.components().count()))
            .map(Path::to_path_buf)
            .collect();
        Some(BelowFile {
            is_protected: file_names
                .iter()
                .any(|name| self.check_protection(name, access).is_err()),
            file_names,
            path_names,
        })
    }

    /// Follows `path`, an absolute path, from below the root that holds it.
    fn follow(&self, path: &Path) -> Result<Followed, PathViolation> {
        follow(path, self.root_of(path).map(|(root, _)| root))
    }

    /// The root that holds `path` and what it admits: the workspace, or else
    /// the deepest allowed root.
    fn root_of(&self, path: &Path) -> Option<(&Path, RootAccess)> {
        if path.starts_with(&self.workspace) {
            return Some((&self.workspace, RootAccess::ReadWrite));
        }
        self.allowed
            .iter()
            .filter(|root| path.starts_with(&root.path))
            .max_by_key(|root| root.path.components().count())
            .map(|root| (root.path.as_path(), root.access))
    }

    fn check_followed(
        &self,
        followed: Followed,
        access: Access,
    ) -> Result<CheckedPath, PathViolation> {
        let Followed {
            canonical,
            exists,
            hops,
        } = followed;
        // The end comes first: when it is refused, it says the most about why.
        self.check_boundary(&canonical, access)?;
        self.check_protection(&canonical, access)?;

        let mut route = Vec::new();
        for hop in &hops {
            match hop.kind {
                HopKind::Link => self.check_link(&hop.path, access)?,
                HopKind::Spelled | HopKind::Target => {}
                // The canonical path stands for it.
                HopKind::Final => continue,
            }
            for name in hop.names() {
                if name != canonical && !route.contains(&name) {
                    self.check_protection(&name, access)?;
                    route.push(name);
                }
            }
        }
        Ok(CheckedPath {
            canonical,
            exists,
            route,
        })
    }

    /// Checks the boundary for a symlink on the way: both where `link` is and
    /// where it leads.
    ///
    /// What counts is where the link really leads, not how its target is
    /// spelled. The target can go through another name for a root, or through
    /// a link that a `..` then leaves.
    fn check_link(&self, link: &Path, access: Access) -> Result<(), PathViolation> {
        // The same walk as for the whole path, and not `canonicalize`, which
        // on macOS gives up after 32 links and so before the walk does.
        let leads_to = self.follow(link)?.canonical;
        let at = self.location(link)?;
        // A root, or a directory above one, is on the way to that root.
        let is_the_way = self.workspace.starts_with(&leads_to)
            || self
                .allowed
                .iter()
                .any(|root| root.path.starts_with(&leads_to));
        if is_the_way {
            return match self.root_of(&at) {
                Some(_) => self.check_boundary(&at, access),
                None => Ok(()),
            };
        }
        self.check_boundary(&at, access)?;
        self.check_boundary(&leads_to, access)
    }

    /// Where `link` really is. The walk has already followed every link above
    /// it, so this differs only where one directory has several spellings
    /// without links, as letter case gives it on macOS.
    fn location(&self, link: &Path) -> Result<PathBuf, PathViolation> {
        if self.root_of(link).is_some() {
            return Ok(link.to_path_buf());
        }
        stored_name(link)
    }

    fn check_boundary(&self, path: &Path, access: Access) -> Result<(), PathViolation> {
        let (root, admitted) =
            self.root_of(path)
                .ok_or_else(|| PathViolation::OutsideWorkspace {
                    path: path.to_path_buf(),
                })?;
        if admitted.admits(access) {
            Ok(())
        } else {
            Err(PathViolation::ReadOnlyRoot {
                path: path.to_path_buf(),
                root: root.to_path_buf(),
            })
        }
    }

    fn check_protection(&self, path: &Path, access: Access) -> Result<(), PathViolation> {
        if self.exempt_set.is_match(path) {
            return Ok(());
        }
        let refused = self
            .protected_set
            .matches(path)
            .into_iter()
            .map(|glob| &self.protected[self.protected_index[glob]])
            .find(|p| p.protection.refuses(access));
        match refused {
            None => Ok(()),
            Some(protected) => Err(PathViolation::Protected {
                path: path.to_path_buf(),
                access,
                pattern: protected.pattern.clone(),
            }),
        }
    }
}

/// A path that goes on below a file, as [`PathPolicy::below_file`] finds it.
///
/// The names are absolute, the canonical one first and then those on the way,
/// as [`CheckedPath::route`] has them.
#[derive(Debug)]
pub struct BelowFile {
    /// Whether a protected pattern refuses the file under one of its names.
    pub is_protected: bool,
    /// The names of the file.
    pub file_names: Vec<PathBuf>,
    /// The names of the whole path, or why the policy would refuse it with
    /// nothing at the file.
    pub path_names: Result<Vec<PathBuf>, PathViolation>,
}

/// Where a path leads, and how it gets there.
struct Followed {
    canonical: PathBuf,
    exists: bool,
    hops: Vec<Hop>,
}

/// Resolves `path` to a canonical absolute path, whether or not it exists.
///
/// The path is followed one symlink at a time, up to
/// [`MAX_LINK_HOPS`](verona_types::links::MAX_LINK_HOPS) of them. What exists
/// of it is canonicalized and the missing components are appended, so a
/// dangling symlink leads to its target. A `..` after the first missing
/// component is refused, because its meaning would depend on directories that
/// do not exist yet. Returns the path and whether it existed.
///
/// This says where a path leads, not whether a tool may use it. A policy
/// checks every hop on the way too, as [`PathPolicy::check`] does.
///
/// A relative `path` is resolved against the process's current directory.
///
/// # Errors
///
/// Returns [`PathViolation::ParentOfMissing`], [`PathViolation::SymlinkLoop`],
/// or [`PathViolation::Unresolvable`].
pub fn resolve(path: &Path) -> Result<(PathBuf, bool), PathViolation> {
    let followed = follow_from_cwd(path)?;
    Ok((followed.canonical, followed.exists))
}

/// Follows `path`, which can be relative to the process's current directory.
fn follow_from_cwd(path: &Path) -> Result<Followed, PathViolation> {
    if path.is_absolute() {
        return follow(path, None);
    }
    let cwd = std::env::current_dir().map_err(|source| PathViolation::Unresolvable {
        path: path.to_path_buf(),
        source,
    })?;
    follow(&cwd.join(path), None)
}

/// The first name on the way to `path` that lies in `dir`, a canonical
/// directory. `None` when the way does not lead into it.
///
/// Whoever can change what is in `dir` decides where the path leads from that
/// name on. What counts is where each symlink is and where the path ends, not
/// how a link spells its target. The name is either a symlink in `dir`, with
/// the rest of the path below it, or the canonical path.
///
/// This asks nothing about access. A policy checks the name that it returns.
/// A relative `path` is taken as [`resolve`] takes it.
///
/// # Errors
///
/// Returns the errors of [`resolve`], when the way cannot be followed.
pub fn first_inside(path: &Path, dir: &Path) -> Result<Option<PathBuf>, PathViolation> {
    let followed = follow_from_cwd(path)?;
    for hop in followed.hops {
        let at = match hop.kind {
            HopKind::Link => stored_name(&hop.path)?,
            HopKind::Final => followed.canonical.clone(),
            HopKind::Spelled | HopKind::Target => continue,
        };
        if at.starts_with(dir) {
            let whole = hop.rest.as_os_str().is_empty();
            return Ok(Some(if whole { at } else { at.join(hop.rest) }));
        }
    }
    Ok(None)
}

/// Where the symlink `link` really is, when no link is left above it. This
/// gives its directory the stored letter case.
fn stored_name(link: &Path) -> Result<PathBuf, PathViolation> {
    let (Some(parent), Some(name)) = (link.parent(), link.file_name()) else {
        return Ok(link.to_path_buf());
    };
    let parent = std::fs::canonicalize(parent).map_err(|source| PathViolation::Unresolvable {
        path: link.to_path_buf(),
        source,
    })?;
    Ok(parent.join(name))
}

/// Refuses a `path` that the system does not look up at all, because it is too
/// long or has a NUL byte in it. The walk notices that only where it finds
/// something on the way, so its answer would show whether something is there.
fn check_spelling(path: &Path) -> Result<(), PathViolation> {
    use io::ErrorKind::{InvalidFilename, InvalidInput};
    match std::fs::symlink_metadata(path) {
        Err(source) if matches!(source.kind(), InvalidFilename | InvalidInput) => {
            Err(PathViolation::Unresolvable {
                path: path.to_path_buf(),
                source,
            })
        }
        // absent-ok: the walk has reported any other error, or the tool will.
        Ok(_) | Err(_) => Ok(()),
    }
}

/// Walks the symlinks in `path`, an absolute path, from below `root` when that
/// holds it. Returns the walk up to where it ended, and why it could not go on.
fn walk_links(path: &Path, root: Option<&Path>) -> (LinkWalk, Result<(), PathViolation>) {
    let unresolvable = |source| PathViolation::Unresolvable {
        path: path.to_path_buf(),
        source,
    };
    let mut walk = LinkWalk::new(path, root);
    while let Some(entry) = walk.entry() {
        let found = std::fs::symlink_metadata(entry).and_then(|meta| {
            let target = meta.is_symlink().then(|| std::fs::read_link(entry));
            Ok((target.transpose()?, meta.is_dir()))
        });
        match found {
            // No directory to leave. Any other name below a file fails when
            // the walk asks about it.
            Ok((None, false)) if walk.rest().starts_with("..") => {
                let source = io::ErrorKind::NotADirectory.into();
                return (walk, Err(unresolvable(source)));
            }
            Ok((target, _)) => {
                if let Err(TooManyLinks) = walk.found(target) {
                    let path = path.to_path_buf();
                    return (walk, Err(PathViolation::SymlinkLoop { path }));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => break,
            // The entry may be a link, and what it leads to is unknown. The
            // access would fail anyway.
            Err(err) => return (walk, Err(unresolvable(err))),
        }
    }
    (walk, Ok(()))
}

/// Follows `path`, an absolute path, from below `root` when that holds it.
fn follow(path: &Path, root: Option<&Path>) -> Result<Followed, PathViolation> {
    let (walk, followed) = walk_links(path, root);
    followed?;
    let unresolvable = |source| PathViolation::Unresolvable {
        path: path.to_path_buf(),
        source,
    };
    let walked = walk.finish();
    // No link is left to follow. This gives a name its stored letter case on
    // a file system that ignores case.
    let mut canonical = std::fs::canonicalize(&walked.existing).map_err(unresolvable)?;
    for component in walked.missing.components() {
        match component {
            Component::Normal(name) => canonical.push(name),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(PathViolation::ParentOfMissing {
                    path: path.to_path_buf(),
                });
            }
        }
    }
    Ok(Followed {
        canonical,
        exists: walked.missing.as_os_str().is_empty(),
        hops: walked.hops,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A temporary directory, removed on drop. Its path is resolved (macOS
    /// `/var` is a link), so it matches the resolved paths the policy checks.
    struct TempRoot {
        path: PathBuf,
        _dir: tempfile::TempDir,
    }

    impl TempRoot {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("create temp dir");
            let path = fs::canonicalize(dir.path()).expect("canonicalize temp dir");
            Self { path, _dir: dir }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    /// A workspace `ws` and a sibling `outside`, both under one temp dir.
    fn fixture() -> (TempRoot, PathBuf, PathBuf) {
        let tmp = TempRoot::new();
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
    fn an_admitted_file_can_be_read_and_nothing_beside_it() {
        let (_tmp, ws, outside) = fixture();
        fs::write(outside.join("other.txt"), "o").expect("write");
        fs::write(outside.join(".env"), "e").expect("write");
        let policy = policy(&ws)
            .admit_reads(outside.join("secret.txt"))
            .admit_reads(outside.join(".env"));

        let secret = outside.join("secret.txt");
        policy.check(&secret, Access::Read).expect("read allowed");
        assert!(matches!(
            policy.check(&secret, Access::Write),
            Err(PathViolation::ReadOnlyRoot { .. })
        ));
        assert!(matches!(
            policy.check(&outside.join("other.txt"), Access::Read),
            Err(PathViolation::OutsideWorkspace { .. })
        ));
        assert!(matches!(
            policy.check(&outside.join(".env"), Access::Read),
            Err(PathViolation::Protected { .. })
        ));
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
        for path in ["src/main.rs/new.rs", "src/main.rs/..", "src/main.rs/../new"] {
            let err = policy(&ws)
                .check(Path::new(path), Access::Write)
                .expect_err(path);
            assert!(
                matches!(
                    &err,
                    PathViolation::Unresolvable { source, .. }
                        if source.kind() == io::ErrorKind::NotADirectory
                ),
                "{path}: {err}"
            );
        }
    }

    /// A read gets the same answer for a path that the system never looks up,
    /// with and without a file on the way.
    #[cfg(unix)]
    #[test]
    fn a_read_refuses_a_spelling_that_cannot_be_looked_up_whatever_is_there() {
        let (_tmp, ws, _) = fixture();
        let long = vec!["n".repeat(200); 25].join("/");
        for (below, kind) in [
            ("a\0b", io::ErrorKind::InvalidInput),
            (long.as_str(), io::ErrorKind::InvalidFilename),
        ] {
            for place in ["missing", "src/main.rs"] {
                let path = Path::new(place).join(below);
                let err = policy(&ws).check(&path, Access::Read).expect_err(place);
                assert!(
                    matches!(&err, PathViolation::Unresolvable { source, .. } if source.kind() == kind),
                    "{place}: {err}"
                );
                assert!(policy(&ws).below_file(&path, Access::Read).is_none());
            }
        }
    }

    /// Only an entry that is not there counts as missing. One that cannot be
    /// looked at may be a link.
    #[cfg(unix)]
    #[test]
    fn refuses_an_entry_it_cannot_look_at() {
        let (_tmp, ws, _) = fixture();
        let too_long = "n".repeat(300);
        for path in [too_long.clone(), format!("{too_long}/new.rs")] {
            let err = policy(&ws)
                .check(Path::new(&path), Access::Write)
                .expect_err("not a name");
            assert!(matches!(err, PathViolation::Unresolvable { .. }), "{err}");
        }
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

    #[test]
    fn a_relative_path_resolves_from_the_current_directory() {
        let cwd = fs::canonicalize(".").expect("canonicalize");
        // Cargo starts a test in its package, Bazel above every package.
        let dir = if cwd.join("src").is_dir() {
            "src"
        } else {
            "crates"
        };
        assert_eq!(
            resolve(Path::new(&format!("{dir}/../{dir}"))).expect("resolves"),
            (cwd.join(dir), true)
        );
        let new = format!("{dir}/missing/new.rs");
        assert_eq!(
            resolve(Path::new(&new)).expect("resolves"),
            (cwd.join(&new), false)
        );
    }

    #[cfg(unix)]
    mod symlinks {
        use super::*;
        use std::os::unix::fs::symlink;
        use verona_types::links::MAX_LINK_HOPS;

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

        /// A link into a protected directory, to a link there that leads
        /// back out to an ordinary file (#869).
        #[test]
        fn refuses_a_chain_through_a_protected_directory() {
            let (_tmp, ws, _) = fixture();
            for (dir, chain) in [(".git", "git-chain"), (".ssh", "ssh-chain")] {
                fs::create_dir_all(ws.join(dir)).expect("mkdir");
                symlink("../src/main.rs", ws.join(dir).join("out")).expect("symlink out");
                symlink(Path::new(dir).join("out"), ws.join(chain)).expect("symlink in");
            }
            let policy = policy(&ws);

            for (chain, access, pattern) in [
                ("git-chain", Access::Write, "**/.git/**"),
                ("ssh-chain", Access::Read, "**/.ssh/**"),
                ("ssh-chain", Access::Write, "**/.ssh/**"),
            ] {
                let err = policy.check(Path::new(chain), access).expect_err(chain);
                let out = ws.join(pattern.trim_matches(['*', '/'])).join("out");
                assert!(
                    matches!(
                        &err,
                        PathViolation::Protected { path, pattern: found, .. }
                            if *path == out && found == pattern
                    ),
                    "{chain}: {err}"
                );
            }
            // Git internals are readable, so a read may pass through them.
            policy
                .check(Path::new("git-chain"), Access::Read)
                .expect("read through .git");
        }

        /// A link out of the workspace to a link that leads back in (#869).
        #[test]
        fn refuses_a_chain_that_leaves_the_workspace_and_returns() {
            let (_tmp, ws, outside) = fixture();
            symlink(ws.join("src/main.rs"), outside.join("file")).expect("symlink back");
            symlink(ws.join("src"), outside.join("dir")).expect("symlink back");
            symlink(outside.join("file"), ws.join("file-chain")).expect("symlink out");
            symlink(outside.join("dir"), ws.join("dir-chain")).expect("symlink out");
            // The same for a file that a write would create.
            symlink(ws.join("src/later.rs"), outside.join("later")).expect("symlink back");
            symlink(outside.join("later"), ws.join("later-chain")).expect("symlink out");
            let policy = policy(&ws);

            for (chain, hop) in [
                ("file-chain", "file"),
                ("dir-chain", "dir"),
                ("dir-chain/main.rs", "dir"),
                ("dir-chain/new.rs", "dir"),
                ("later-chain", "later"),
            ] {
                for access in [Access::Read, Access::Write] {
                    let err = policy.check(Path::new(chain), access).expect_err(chain);
                    assert!(
                        matches!(
                            &err,
                            PathViolation::OutsideWorkspace { path } if *path == outside.join(hop)
                        ),
                        "{chain}: {err}"
                    );
                }
            }
        }

        /// Each hop is checked by the full name it gives the file, whichever
        /// part of that name the pattern is about.
        #[test]
        fn checks_the_whole_name_each_link_gives_the_file() {
            let (_tmp, ws, _) = fixture();
            fs::create_dir_all(ws.join("kubefiles")).expect("mkdir");
            fs::write(ws.join("kubefiles/config"), "token").expect("write");
            symlink("kubefiles", ws.join(".kube")).expect("symlink");
            symlink(".kube", ws.join("k")).expect("symlink");
            fs::write(ws.join("dev.txt"), "KEY=1").expect("write");
            symlink("dev.txt", ws.join(".env")).expect("symlink");
            fs::create_dir_all(ws.join(".git/hooks")).expect("mkdir");
            symlink(".git/hooks", ws.join("hooks")).expect("symlink");
            symlink("hooks/../../dev.txt", ws.join("climb")).expect("symlink");
            let policy = policy(&ws);

            for (target, access, named) in [
                // Named by the path as given, though the file is ordinary.
                (".env", Access::Read, ".env"),
                (".kube/config", Access::Read, ".kube/config"),
                // Named only once the first link is followed.
                ("k/config", Access::Read, ".kube/config"),
                // Passes through the directory and climbs back out of it.
                ("climb", Access::Write, ".git/hooks"),
            ] {
                let err = policy.check(Path::new(target), access).expect_err(target);
                assert!(
                    matches!(
                        &err,
                        PathViolation::Protected { path, .. } if *path == ws.join(named)
                    ),
                    "{target}: {err}"
                );
            }
            for target in ["dev.txt", "kubefiles/config"] {
                policy
                    .check(Path::new(target), Access::Write)
                    .expect(target);
            }
        }

        #[test]
        fn links_that_stay_inside_the_workspace_still_work() {
            let (_tmp, ws, _) = fixture();
            symlink("src", ws.join("alias")).expect("symlink");
            symlink("alias/main.rs", ws.join("chain")).expect("symlink");
            symlink(ws.join("alias"), ws.join("absolute")).expect("symlink");
            // `.env` protects a file of that name, not a directory's contents.
            fs::create_dir_all(ws.join(".env")).expect("mkdir");
            fs::write(ws.join(".env/pyvenv.cfg"), "home = /usr").expect("write");
            symlink(".env", ws.join("venv")).expect("symlink");
            // Up to the directory above the workspace and back down.
            symlink("..", ws.join("up")).expect("symlink");
            let policy = policy(&ws);

            for (target, canonical, route) in [
                ("src/main.rs", "src/main.rs", vec![]),
                ("chain", "src/main.rs", vec!["chain", "alias/main.rs"]),
                (
                    "absolute/new.rs",
                    "src/new.rs",
                    vec!["absolute/new.rs", "alias/new.rs"],
                ),
                (
                    "venv/pyvenv.cfg",
                    ".env/pyvenv.cfg",
                    vec!["venv/pyvenv.cfg"],
                ),
                (
                    "up/ws/src/main.rs",
                    "src/main.rs",
                    vec!["up/ws/src/main.rs"],
                ),
            ] {
                for access in [Access::Read, Access::Write] {
                    let checked = policy.check(Path::new(target), access).expect(target);
                    assert_eq!(checked.canonical(), ws.join(canonical), "{target}");
                    let route: Vec<_> = route.iter().map(|name| ws.join(name)).collect();
                    assert_eq!(checked.route(), route, "{target}");
                }
            }
        }

        /// `..` in a link target leaves the directory that a link leads to.
        /// Read without following that link first, this target would be
        /// outside the workspace.
        #[test]
        fn a_target_that_climbs_out_of_a_link_stays_inside() {
            let (tmp, ws, _) = fixture();
            fs::create_dir_all(ws.join("a/b")).expect("mkdir");
            symlink("a/b", ws.join("deep")).expect("symlink");
            symlink("deep/../../src", ws.join("climb")).expect("symlink");
            let checked = policy(&ws)
                .check(Path::new("climb/main.rs"), Access::Write)
                .expect("inside");
            assert_eq!(checked.canonical(), ws.join("src/main.rs"));
            assert_eq!(
                checked.route(),
                [
                    ws.join("climb/main.rs"),
                    tmp.path().join("src/main.rs"),
                    ws.join("deep"),
                    ws.join("a/b"),
                ]
            );
        }

        #[test]
        fn the_first_protected_name_does_not_depend_on_what_is_behind_it() {
            let (_tmp, ws, outside) = fixture();
            let policy = policy(&ws);
            symlink("server.key", ws.join("door")).expect("symlink");
            fs::write(ws.join("other.pem"), "").expect("write");
            let protected = |path: &str| {
                let found = policy.refused_by_name(Path::new(path), Access::Read);
                found.map(|violation| match violation {
                    PathViolation::Protected { path, pattern, .. } => (path, pattern),
                    other => panic!("{other}"),
                })
            };
            let expected = Some((ws.join("server.key"), "**/*.key".to_owned()));
            let key = ws.join("server.key");
            for target in [
                None,
                Some(outside.join("secret.txt")),
                Some(ws.join("other.pem")),
                Some(ws.join("src/main.rs")),
                Some(ws.join("src/main.rs/below")),
                Some(key.clone()),
            ] {
                if let Some(target) = &target {
                    symlink(target, &key).expect("symlink");
                }
                assert_eq!(protected("server.key"), expected, "{target:?}");
                assert_eq!(protected("src/../server.key"), expected, "{target:?}");
                assert_eq!(protected("door"), expected, "{target:?}");
                if target.is_some() {
                    fs::remove_file(&key).expect("remove");
                }
            }
            assert_eq!(protected("src/main.rs"), None);
            // Git internals are readable.
            assert_eq!(protected(".git/config"), None);
        }

        #[test]
        fn a_path_below_a_file_has_the_names_of_one_with_nothing_there() {
            let (_tmp, ws, outside) = fixture();
            let policy = policy(&ws);
            fs::write(ws.join(".env"), "").expect("write");
            symlink(".env", ws.join("link")).expect("symlink");
            symlink("src/main.rs/../lib.rs", ws.join("climb")).expect("symlink");
            symlink(outside.join("secret.txt"), ws.join("out")).expect("symlink");
            let below = |path: &str| policy.below_file(Path::new(path), Access::Read);
            for (path, files, is_protected) in [
                (".env/x/y", vec![".env"], true),
                ("link/x/y", vec![".env", "link"], true),
                ("src/main.rs/x/y", vec!["src/main.rs"], false),
            ] {
                let found = below(path).expect(path);
                let files: Vec<PathBuf> = files.iter().map(|file| ws.join(file)).collect();
                let whole: Vec<PathBuf> = files.iter().map(|file| file.join("x/y")).collect();
                assert_eq!(found.is_protected, is_protected, "{path}");
                assert_eq!(found.file_names, files, "{path}");
                assert_eq!(found.path_names.expect(path), whole, "{path}");
            }
            assert!(matches!(
                below("out/x").expect("below a file").path_names,
                Err(PathViolation::OutsideWorkspace { path }) if path == outside.join("secret.txt/x")
            ));
            for path in [".env", "src/new.rs", "missing/x", "climb"] {
                assert!(below(path).is_none(), "{path}");
            }

            // Letter case counts as it does for the protected names.
            fs::write(ws.join("API.KEY"), "").expect("write");
            for ignores_case in [false, true] {
                let policy = PathPolicy::builder(&ws).case_insensitive(ignores_case);
                let found = policy
                    .build()
                    .expect("policy")
                    .below_file(Path::new("API.KEY/x"), Access::Read);
                assert_eq!(found.expect("below a file").is_protected, ignores_case);
            }
        }

        #[test]
        fn a_name_in_a_read_only_root_refuses_a_write_whatever_is_behind_it() {
            let (_tmp, ws, outside) = fixture();
            let policy = PathPolicy::builder(&ws)
                .allow_root(&outside, RootAccess::ReadOnly)
                .build()
                .expect("policy");
            symlink(ws.join("src"), outside.join("back")).expect("symlink");
            symlink("loop", outside.join("loop")).expect("symlink");
            symlink(&outside, ws.join("out")).expect("symlink");
            for name in ["new.txt", "back/new.txt", "loop"] {
                let path = outside.join(name);
                policy.check(&path, Access::Write).expect_err(name);
                match policy.refused_by_name(&path, Access::Write) {
                    Some(PathViolation::ReadOnlyRoot { path: at, root }) => {
                        assert_eq!((at, root), (path.clone(), outside.clone()));
                    }
                    other => panic!("{name}: {other:?}"),
                }
                assert!(policy.refused_by_name(&path, Access::Read).is_none());
            }
            // What is behind these names decides, or no root has them.
            for path in [ws.join("out/new.txt"), ws.join("../elsewhere")] {
                assert!(policy.refused_by_name(&path, Access::Write).is_none());
            }
        }

        /// A root may be reached through links of its own, as `/var` is on
        /// macOS. Another name for it does not leave it, in the path as given
        /// or in a link inside it.
        #[test]
        fn other_names_for_a_root_are_not_outside_it() {
            let (tmp, ws, outside) = fixture();
            let shared = tmp.path().join("shared");
            fs::create_dir_all(&shared).expect("mkdir");
            fs::write(shared.join("lib.rs"), "").expect("write");
            // The workspace itself, a directory above it, and both in a row.
            symlink(&ws, tmp.path().join("project")).expect("symlink");
            symlink(tmp.path(), tmp.path().join("var")).expect("symlink");
            symlink("var/project", tmp.path().join("twice")).expect("symlink");
            symlink("var/shared", tmp.path().join("shared-too")).expect("symlink");
            let names = ["project", "var/ws", "var/project", "twice"];
            for (n, name) in names.iter().enumerate() {
                let root = tmp.path().join(name);
                symlink(root.join("src/main.rs"), ws.join(format!("file-{n}"))).expect("symlink");
                symlink(root.join("src"), ws.join(format!("dir-{n}"))).expect("symlink");
                symlink(&root, ws.join(format!("root-{n}"))).expect("symlink");
            }
            symlink(tmp.path().join("shared-too/lib.rs"), ws.join("lib.rs")).expect("symlink");

            for given in names.iter().copied().chain(["ws"]) {
                let policy = PathPolicy::builder(tmp.path().join(given))
                    .allow_root(tmp.path().join("shared-too"), RootAccess::ReadOnly)
                    .build()
                    .expect("policy");
                assert_eq!(policy.workspace(), ws);
                for n in 0..names.len() {
                    for (path, canonical) in [
                        (format!("file-{n}"), "src/main.rs"),
                        (format!("dir-{n}/main.rs"), "src/main.rs"),
                        (format!("dir-{n}/new.rs"), "src/new.rs"),
                        (format!("root-{n}/src/new.rs"), "src/new.rs"),
                    ] {
                        let checked = policy.check(Path::new(&path), Access::Write).expect(&path);
                        assert_eq!(checked.canonical(), ws.join(canonical), "{path}");
                    }
                }
                for name in names {
                    let path = tmp.path().join(name).join("src/main.rs");
                    let checked = policy.check(&path, Access::Write).expect(name);
                    assert_eq!(checked.canonical(), ws.join("src/main.rs"));
                }
                policy
                    .check(Path::new("lib.rs"), Access::Read)
                    .expect("read the other root");
                assert!(matches!(
                    policy.check(Path::new("lib.rs"), Access::Write),
                    Err(PathViolation::ReadOnlyRoot { .. })
                ));
            }

            // Another name for a directory inside the workspace is a link
            // outside it that leads back in.
            symlink(ws.join("src"), outside.join("sources")).expect("symlink");
            symlink(outside.join("sources/main.rs"), ws.join("back")).expect("symlink");
            let policy = policy(&ws);
            for path in [ws.join("back"), outside.join("sources/main.rs")] {
                assert!(
                    matches!(
                        policy.check(&path, Access::Read),
                        Err(PathViolation::OutsideWorkspace { .. })
                    ),
                    "{}",
                    path.display()
                );
            }
        }

        /// A target can be spelled like another name for the workspace and
        /// still go elsewhere first. So can a path that passes through a
        /// directory outside and climbs back.
        #[test]
        fn refuses_a_detour_spelled_like_the_workspace() {
            let (tmp, ws, outside) = fixture();
            symlink(&ws, tmp.path().join("project")).expect("symlink");
            fs::create_dir_all(outside.join("deep")).expect("mkdir");
            symlink(outside.join("deep"), tmp.path().join("detour")).expect("symlink");
            symlink(ws.join("src"), outside.join("project")).expect("symlink");
            let target = tmp.path().join("detour/../project/main.rs");
            symlink(&target, ws.join("chain")).expect("symlink");
            symlink(outside.join("deep"), ws.join("inner")).expect("symlink");
            symlink("inner/../../ws/src/main.rs", ws.join("climb")).expect("symlink");
            let policy = policy(&ws);

            for (path, hop) in [
                ("chain", tmp.path().join("detour")),
                ("climb", outside.join("deep")),
                ("inner/../../ws/src/main.rs", outside.join("deep")),
            ] {
                assert_eq!(
                    fs::canonicalize(ws.join(path)).expect("canonicalize"),
                    ws.join("src/main.rs"),
                    "{path}"
                );
                let err = policy.check(Path::new(path), Access::Read).expect_err(path);
                assert!(
                    matches!(&err, PathViolation::OutsideWorkspace { path } if *path == hop),
                    "{path}: {err}"
                );
            }
        }

        /// macOS itself follows at most 32 links in a path, fewer than the
        /// walk does. Beyond that, a link is still checked where it leads.
        #[test]
        fn a_long_chain_is_still_checked_where_it_leads() {
            let (_tmp, ws, outside) = fixture();
            fs::create_dir_all(outside.join("deep")).expect("mkdir");
            symlink("src", ws.join("hop-1")).expect("symlink");
            for n in 2..=MAX_LINK_HOPS - 4 {
                symlink(format!("hop-{}", n - 1), ws.join(format!("hop-{n}"))).expect("symlink");
            }
            // No link is outside, and none but `far` leads there.
            let long = format!("hop-{}", MAX_LINK_HOPS - 4);
            symlink(format!("{long}/../../outside/deep"), ws.join("far")).expect("symlink");
            symlink("far/../../ws/src/main.rs", ws.join("climb")).expect("symlink");
            symlink(format!("{long}/main.rs"), ws.join("near")).expect("symlink");
            let policy = policy(&ws);

            let err = policy
                .check(Path::new("climb"), Access::Write)
                .expect_err("climbs back from outside");
            assert!(
                matches!(&err, PathViolation::OutsideWorkspace { path } if *path == outside.join("deep")),
                "{err}"
            );
            let checked = policy
                .check(Path::new("near"), Access::Write)
                .expect("stays inside");
            assert_eq!(checked.canonical(), ws.join("src/main.rs"));
        }

        /// macOS volumes ignore case by default, so an absolute link can
        /// spell the workspace in another case without a link to blame.
        #[cfg(target_os = "macos")]
        #[test]
        fn another_letter_case_of_the_workspace_is_not_outside_it() {
            let (tmp, ws, _) = fixture();
            let upper = tmp.path().join("WS");
            if !upper.exists() {
                // A volume that tells case apart has no such spelling.
                return;
            }
            symlink("main.rs", ws.join("src/inner")).expect("symlink");
            symlink(upper.join("src/inner"), ws.join("chain")).expect("symlink");
            let checked = policy(&ws)
                .check(Path::new("chain"), Access::Write)
                .expect("inside");
            assert_eq!(checked.canonical(), ws.join("src/main.rs"));
        }

        /// A link inside an allowed root is a hop there, so its access counts.
        #[test]
        fn a_chain_through_a_read_only_root_refuses_writes() {
            let (_tmp, ws, outside) = fixture();
            symlink(ws.join("src/main.rs"), outside.join("back")).expect("symlink back");
            symlink(outside.join("back"), ws.join("chain")).expect("symlink out");
            // Even one that is only another name for the workspace.
            symlink(&ws, outside.join("project")).expect("symlink back");
            symlink(outside.join("project/src/main.rs"), ws.join("named")).expect("symlink out");
            let policy = |access| {
                PathPolicy::builder(&ws)
                    .allow_root(&outside, access)
                    .build()
                    .expect("policy")
            };

            let read_only = policy(RootAccess::ReadOnly);
            let read = read_only
                .check(Path::new("chain"), Access::Read)
                .expect("read");
            assert_eq!(read.route(), [ws.join("chain"), outside.join("back")]);
            for (target, hop) in [("chain", "back"), ("named", "project")] {
                read_only
                    .check(Path::new(target), Access::Read)
                    .expect(target);
                let err = read_only
                    .check(Path::new(target), Access::Write)
                    .expect_err(target);
                assert!(
                    matches!(&err, PathViolation::ReadOnlyRoot { path, .. } if *path == outside.join(hop)),
                    "{target}: {err}"
                );
                policy(RootAccess::ReadWrite)
                    .check(Path::new(target), Access::Write)
                    .expect(target);
            }
        }

        /// A patch can replace a file with a directory. The links on the way
        /// to the file's own directory still count.
        #[test]
        fn a_target_after_an_unlink_is_checked_at_every_hop() {
            let (_tmp, ws, outside) = fixture();
            for dir in [".git", ".ssh"] {
                fs::create_dir_all(ws.join(dir)).expect("mkdir");
                symlink("../src", ws.join(dir).join("out")).expect("symlink out");
            }
            symlink(ws.join("src"), outside.join("back")).expect("symlink back");
            symlink("src", ws.join("alias")).expect("symlink");
            symlink(".git/out", ws.join("git-chain")).expect("symlink");
            symlink(outside.join("back"), ws.join("out-chain")).expect("symlink");
            let policy = policy(&ws);
            let check = |dir: &str| {
                let removed = Path::new(dir).join("main.rs");
                policy.check_after_unlink(&removed.join("new.rs"), &removed, Access::Write)
            };

            let checked = check("alias").expect("stays inside");
            assert_eq!(checked.canonical(), ws.join("src/main.rs/new.rs"));
            assert_eq!(checked.route(), [ws.join("alias/main.rs/new.rs")]);
            assert!(!checked.exists());
            assert!(matches!(
                check("git-chain"),
                Err(PathViolation::Protected { path, .. })
                    if path == ws.join(".git/out/main.rs/new.rs")
            ));
            assert!(matches!(
                check("out-chain"),
                Err(PathViolation::OutsideWorkspace { path }) if path == outside.join("back")
            ));
        }

        #[test]
        fn follows_as_many_links_as_the_limit_and_no_more() {
            let (_tmp, ws, _) = fixture();
            symlink("src/main.rs", ws.join("hop-1")).expect("symlink");
            for n in 2..=MAX_LINK_HOPS + 1 {
                symlink(format!("hop-{}", n - 1), ws.join(format!("hop-{n}"))).expect("symlink");
            }
            let policy = policy(&ws);

            let last = format!("hop-{MAX_LINK_HOPS}");
            let checked = policy
                .check(Path::new(&last), Access::Read)
                .expect("at the limit");
            assert_eq!(checked.canonical(), ws.join("src/main.rs"));
            let over = format!("hop-{}", MAX_LINK_HOPS + 1);
            assert!(matches!(
                policy.check(Path::new(&over), Access::Read),
                Err(PathViolation::SymlinkLoop { path }) if path == ws.join(&over)
            ));
        }

        /// Where the way enters the directory, whatever it does before and
        /// after that.
        #[test]
        fn finds_the_first_name_inside_a_directory() {
            let (_tmp, ws, outside) = fixture();
            let file = ws.join("src/main.rs");
            let secret = outside.join("secret.txt");
            let link = |target: &Path, at: PathBuf| {
                symlink(target, &at).expect("symlink");
                at
            };
            // Out of the directory again, and through a directory in it.
            let out = link(&secret, ws.join("out"));
            let dir = link(&outside, ws.join("dir"));
            let into = link(&file, outside.join("into"));
            let through = link(&out, outside.join("through"));
            let whole = link(&ws, outside.join("ws"));
            for (path, expected) in [
                (file.clone(), Some(file.clone())),
                (ws.join("new.rs"), Some(ws.join("new.rs"))),
                (into, Some(file.clone())),
                (whole.join("src/main.rs"), Some(file)),
                (out.clone(), Some(out.clone())),
                (through, Some(out)),
                (dir.join("secret.txt"), Some(dir.join("secret.txt"))),
                (secret, None),
                (whole.join("../secret.txt"), None),
            ] {
                let found = first_inside(&path, &ws).expect("the way can be followed");
                assert_eq!(found, expected, "{}", path.display());
            }
            let end = link(Path::new("loop"), outside.join("loop"));
            let failed = first_inside(&end, &ws);
            assert!(matches!(failed, Err(PathViolation::SymlinkLoop { .. })));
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
