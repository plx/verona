//! Storage layout and platform paths. Owned by #69.
//!
//! This module is the one place that knows where Verona keeps its files.
//! [`StorageLayout`] holds five root directories:
//!
//! | Root | `VERONA_HOME` set | Linux and other Unix (XDG) | macOS |
//! | --- | --- | --- | --- |
//! | config | `$VERONA_HOME/config` | `$XDG_CONFIG_HOME/verona` | `~/Library/Application Support/Verona/config` |
//! | data | `$VERONA_HOME/data` | `$XDG_DATA_HOME/verona` | `~/Library/Application Support/Verona/data` |
//! | state | `$VERONA_HOME/state` | `$XDG_STATE_HOME/verona` | `~/Library/Application Support/Verona/state` |
//! | cache | `$VERONA_HOME/cache` | `$XDG_CACHE_HOME/verona` | `~/Library/Caches/Verona` |
//! | logs | `$VERONA_HOME/logs` | `$XDG_STATE_HOME/verona/logs` | `~/Library/Logs/Verona` |
//!
//! The XDG variables fall back to their usual defaults (`~/.config`,
//! `~/.local/share`, `~/.local/state`, `~/.cache`) when unset or relative.
//! On Windows the roots sit under the known folders that `etcetera` reports,
//! with state and logs under the data root.
//!
//! `~` in the table is the user's home directory as [`home_dir`] resolves
//! it. That function is the one place Verona finds the home directory, so
//! the storage roots, `~` in permission rules, key file paths and instruction
//! imports, and the other harnesses' user directories all agree. It accepts
//! [`std::env::home_dir`] only when that is an absolute path. On Unix that is
//! `HOME` when it is set and not empty, and otherwise the account's home
//! directory from the user database. A relative `HOME` is not used, and the
//! home directory is then unknown: the platform roots need `VERONA_HOME`, and
//! nothing expands `~`.
//!
//! Each project gets a state directory, `<state>/projects/<key>`, where the
//! key is derived from a hash of the project's canonical root (see
//! [`project_key`]). The key depends only on that path, so it is the same on
//! every run.
//!
//! Each project also has a personal settings file under the config directory,
//! `<config>/projects/<key>/config.toml`, whose key every worktree of the
//! project shares. [`crate::personal`] (#347) resolves that key and the file.
//!
//! Each project also has a data directory, `<data>/projects/<project_id>`,
//! that holds its sessions, objects and catalog (spec 3.7, #355). The
//! project id comes from the repository's normalized origin URL, then the
//! repository root, then the working directory (see [`ProjectSource`]), so
//! every clone of one repository shares a data directory.
//! [`ProjectDataPaths`] holds the id and that directory:
//! `verona_store::layout` names the files inside it.
//!
//! The user configuration file is `<config>/config.toml`
//! ([`StorageLayout::user_file`]). The user's changes to the model catalog are
//! in `<config>/models.json` ([`StorageLayout::model_overrides_file`]).
//!
//! Everything here is a pure path computation except [`home_dir`] and
//! [`StorageLayout::from_env`] (which read the environment and the home
//! directory),
//! [`StorageLayout::project`] (which canonicalizes the root),
//! [`ProjectSource::infer`] and [`StorageLayout::project_data`] (which read
//! the repository's git config), and the `ensure` methods and
//! [`create_private_dir`] (which create directories).

use std::borrow::Cow;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, DirBuilder};
use std::io;
use std::path::{Component, Path, PathBuf};

use etcetera::BaseStrategy;
use verona_types::{ProjectId, layout::GIT_MARKER};

use crate::personal::ProjectIdentity;

/// The environment variable that moves every Verona root under one directory.
pub const HOME_ENV: &str = "VERONA_HOME";

/// The directory name used under the XDG and Windows base directories.
const APP_DIR: &str = "verona";

/// The directory name used under `~/Library` on macOS.
const APPLE_APP_DIR: &str = "Verona";

/// The name of the directory, under the state root, that holds project state,
/// and under the config directory, that holds personal project settings.
pub(crate) const PROJECTS_DIR: &str = "projects";

/// The file name of the database, inside the data root.
const DATABASE_FILE: &str = "verona.db";

/// The user configuration file's name, inside the config directory.
pub const USER_FILE: &str = "config.toml";

/// The name of the file with the user's model catalog overrides, inside the
/// config directory.
const MODEL_OVERRIDES_FILE: &str = "models.json";

/// The domain-separation context for project ids derived from an origin URL.
/// Changing it changes every such id, so it carries a version.
const ORIGIN_KEY_CONTEXT: &str = "verona 2026-12-10 project origin key v1";

/// The domain-separation context for project keys. Changing it changes every
/// key, so it carries a version.
const PROJECT_KEY_CONTEXT: &str = "verona 2026-12-10 project state key v1";

/// How many hex digits of the hash a project key keeps (64 bits).
const PROJECT_KEY_HASH_HEX_LEN: usize = 16;

/// The longest readable prefix a project key keeps from the root's name.
const PROJECT_KEY_NAME_MAX: usize = 32;

/// The user's home directory, or `None` if it is unknown.
///
/// Verona resolves the home directory here and nowhere else (see the
/// [module documentation](self)). The value is [`std::env::home_dir`],
/// accepted only if it is an absolute path. On Unix that is `HOME` when it is
/// set and not empty, and otherwise the account's home directory. A relative
/// `HOME`, or an empty home directory in the user database, gives `None`
/// rather than a path that would resolve against the working directory.
#[must_use]
#[expect(
    clippy::disallowed_methods,
    reason = "verona-config is where the home directory is resolved"
)]
pub fn home_dir() -> Option<PathBuf> {
    absolute_home(std::env::home_dir())
}

/// The rule [`home_dir`] applies: a home directory must be absolute. An empty
/// path is relative, so it is refused too.
fn absolute_home(candidate: Option<PathBuf>) -> Option<PathBuf> {
    candidate.filter(|path| path.is_absolute())
}

/// An error from resolving or creating Verona's directories.
#[derive(Debug, thiserror::Error)]
pub enum PathsError {
    /// No `VERONA_HOME` was set and [`home_dir`] found no home directory.
    #[error(
        "could not locate an absolute home directory; set {HOME_ENV} to choose where Verona keeps its files"
    )]
    NoHomeDir,
    /// `VERONA_HOME` was set to a relative path.
    #[error("{HOME_ENV} must be an absolute path, got {0:?}")]
    RelativeHome(PathBuf),
    /// A filesystem operation on `path` failed.
    #[error("{action} {path:?}")]
    Io {
        /// What was being done, such as "create directory".
        action: &'static str,
        /// The path the operation was on.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
}

impl PathsError {
    /// The message for a reader outside of the host, such as a client of a
    /// server, without a path. As in the whole message, the cause is only in
    /// [`std::error::Error::source`].
    #[must_use]
    pub fn without_paths(&self) -> String {
        match self {
            Self::NoHomeDir => self.to_string(),
            Self::RelativeHome(_) => format!("{HOME_ENV} must be an absolute path"),
            Self::Io { action, .. } => format!("cannot {action}"),
        }
    }
}

/// Where Verona keeps config, data, state, cache and logs.
///
/// Build one with [`StorageLayout::from_env`] in the binary, or with
/// [`StorageLayout::under_home`] in tests and tools that want an isolated
/// tree. Nothing is created on disk until [`StorageLayout::ensure`] runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageLayout {
    config: PathBuf,
    data: PathBuf,
    state: PathBuf,
    cache: PathBuf,
    logs: PathBuf,
}

impl StorageLayout {
    /// Resolves the layout for this process.
    ///
    /// When `VERONA_HOME` is set and not empty, every root sits under it (see
    /// [`StorageLayout::under_home`]). Otherwise the platform's directories
    /// are used, as the module documentation describes.
    ///
    /// # Errors
    ///
    /// Returns [`PathsError::RelativeHome`] if `VERONA_HOME` is relative, and
    /// [`PathsError::NoHomeDir`] if it is unset and [`home_dir`] finds no home
    /// directory.
    #[expect(clippy::disallowed_methods, reason = "verona-config owns VERONA_HOME")]
    pub fn from_env() -> Result<Self, PathsError> {
        // This module owns `VERONA_HOME`; nothing else reads it.
        let verona_home = std::env::var_os(HOME_ENV);
        Self::resolve(verona_home.as_deref(), BaseDirs::native)
    }

    /// Puts every root under `home`: `config`, `data`, `state`, `cache` and
    /// `logs` subdirectories. This is the layout `VERONA_HOME` selects.
    #[must_use]
    pub fn under_home(home: impl AsRef<Path>) -> Self {
        let home = home.as_ref();
        Self {
            config: home.join("config"),
            data: home.join("data"),
            state: home.join("state"),
            cache: home.join("cache"),
            logs: home.join("logs"),
        }
    }

    /// Chooses between the override and the platform directories. The
    /// platform lookup runs only when there is no usable override.
    fn resolve(
        verona_home: Option<&OsStr>,
        platform: impl FnOnce() -> Result<BaseDirs, PathsError>,
    ) -> Result<Self, PathsError> {
        match verona_home.filter(|value| !value.is_empty()) {
            Some(home) => {
                let home = Path::new(home);
                if home.is_absolute() {
                    Ok(Self::under_home(home))
                } else {
                    Err(PathsError::RelativeHome(home.to_path_buf()))
                }
            }
            None => Ok(Self::from_base_dirs(&platform()?)),
        }
    }

    /// Lays the roots out under a platform's base directories.
    fn from_base_dirs(base: &BaseDirs) -> Self {
        match base.style {
            DirStyle::Xdg => {
                let state = base.state.join(APP_DIR);
                Self {
                    config: base.config.join(APP_DIR),
                    data: base.data.join(APP_DIR),
                    logs: state.join("logs"),
                    state,
                    cache: base.cache.join(APP_DIR),
                }
            }
            DirStyle::Apple => {
                let library = base.home.join("Library");
                let support = library.join("Application Support").join(APPLE_APP_DIR);
                Self {
                    config: support.join("config"),
                    data: support.join("data"),
                    state: support.join("state"),
                    cache: library.join("Caches").join(APPLE_APP_DIR),
                    logs: library.join("Logs").join(APPLE_APP_DIR),
                }
            }
            DirStyle::Windows => {
                let data = base.data.join(APP_DIR);
                Self {
                    config: base.config.join(APP_DIR),
                    state: data.join("state"),
                    logs: data.join("logs"),
                    data,
                    cache: base.cache.join(APP_DIR),
                }
            }
        }
    }

    /// The directory for user configuration files.
    #[must_use]
    pub fn config_dir(&self) -> &Path {
        &self.config
    }

    /// The user configuration file, `<config>/config.toml`. The configuration
    /// loader reads the user layer from it, and approvals remembered for the
    /// user are written to it.
    #[must_use]
    pub fn user_file(&self) -> PathBuf {
        self.config.join(USER_FILE)
    }

    /// The file with the user's model catalog overrides,
    /// `<config>/models.json` (#1391). No setting names it, so a checkout can
    /// neither supply it nor point to another one.
    #[must_use]
    pub fn model_overrides_file(&self) -> PathBuf {
        self.config.join(MODEL_OVERRIDES_FILE)
    }

    /// The directory for data worth keeping, such as the database.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data
    }

    /// The directory for state that can be rebuilt or lost without harm to
    /// the user's work, including per-project state.
    #[must_use]
    pub fn state_dir(&self) -> &Path {
        &self.state
    }

    /// The directory for caches that may be deleted at any time.
    #[must_use]
    pub fn cache_dir(&self) -> &Path {
        &self.cache
    }

    /// The directory for log files.
    #[must_use]
    pub fn log_dir(&self) -> &Path {
        &self.logs
    }

    /// The path of the database file, inside the data directory.
    #[must_use]
    pub fn database_path(&self) -> PathBuf {
        self.data.join(DATABASE_FILE)
    }

    /// The directory that holds every project's state directory.
    #[must_use]
    pub fn projects_dir(&self) -> PathBuf {
        self.state.join(PROJECTS_DIR)
    }

    /// The state paths for a project whose root is already canonical.
    ///
    /// This is pure: it neither checks nor canonicalizes `canonical_root`. Use
    /// [`StorageLayout::project`] when the root may be relative or contain
    /// symlinks.
    #[must_use]
    pub fn project_for_canonical_root(&self, canonical_root: impl Into<PathBuf>) -> ProjectPaths {
        let root = canonical_root.into();
        let key = project_key(&root);
        let dir = self.projects_dir().join(key.as_str());
        ProjectPaths { root, key, dir }
    }

    /// The state paths for the project at `root`, which is canonicalized
    /// first so that every spelling of the same directory maps to one key.
    ///
    /// # Errors
    ///
    /// Returns [`PathsError::Io`] if `root` cannot be canonicalized, for
    /// example because it does not exist.
    pub fn project(&self, root: impl AsRef<Path>) -> Result<ProjectPaths, PathsError> {
        let root = root.as_ref();
        let canonical = root.canonicalize().map_err(|source| PathsError::Io {
            action: "canonicalize project root",
            path: root.to_path_buf(),
            source,
        })?;
        Ok(self.project_for_canonical_root(canonical))
    }

    /// Creates every root directory that does not exist yet. On Unix new
    /// directories are readable only by the owner, because logs and the
    /// database can hold conversation content.
    ///
    /// # Errors
    ///
    /// Returns [`PathsError::Io`] for the first directory that cannot be
    /// created.
    pub fn ensure(&self) -> Result<(), PathsError> {
        [
            &self.config,
            &self.data,
            &self.state,
            &self.cache,
            &self.logs,
        ]
        .into_iter()
        .try_for_each(|dir| create_dir(dir))
    }
}

/// The state paths for one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectPaths {
    root: PathBuf,
    key: ProjectKey,
    dir: PathBuf,
}

impl ProjectPaths {
    /// The project's canonical root.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The project's key, as [`project_key`] computes it.
    #[must_use]
    pub fn key(&self) -> &ProjectKey {
        &self.key
    }

    /// The project's state directory, `<state>/projects/<key>`.
    #[must_use]
    pub fn state_dir(&self) -> &Path {
        &self.dir
    }

    /// Creates the project's state directory if it does not exist yet, with
    /// the same permissions as [`StorageLayout::ensure`].
    ///
    /// # Errors
    ///
    /// Returns [`PathsError::Io`] if the directory cannot be created.
    pub fn ensure(&self) -> Result<(), PathsError> {
        create_dir(&self.dir)
    }
}

/// The key that names a project's state directory, its personal settings
/// directory and the trust record of a checkout.
///
/// Only [`project_key`] makes one, from a path. A session does not record it,
/// but the project's [`ProjectId`], which is another value if it comes from an
/// origin URL. So a key does not stand in for an id:
///
/// ```
/// use std::path::Path;
/// use verona_config::paths::{ProjectSource, project_key};
/// use verona_types::ProjectId;
///
/// fn same_project(recorded: &ProjectId, current: &ProjectId) -> bool {
///     recorded == current
/// }
///
/// let root = Path::new("/work/verona");
/// let id = ProjectSource::WorkingDirectory(root.into()).project_id();
/// let key = project_key(root);
/// # let _ = &key;
/// assert!(same_project(&id, &id));
/// ```
///
/// ```compile_fail,E0308
/// use std::path::Path;
/// use verona_config::paths::{ProjectSource, project_key};
/// use verona_types::ProjectId;
///
/// fn same_project(recorded: &ProjectId, current: &ProjectId) -> bool {
///     recorded == current
/// }
///
/// let root = Path::new("/work/verona");
/// let id = ProjectSource::WorkingDirectory(root.into()).project_id();
/// let key = project_key(root);
/// # let _ = &key;
/// assert!(same_project(&id, &key));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectKey(String);

impl ProjectKey {
    /// The key as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The id, with the same text, of a project that is identified by this
    /// key's path. It is private because an id that comes from an origin URL
    /// has another text. Other code takes an id from
    /// [`ProjectSource::project_id`].
    fn into_project_id(self) -> ProjectId {
        ProjectId::new(self.0)
    }
}

impl fmt::Display for ProjectKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The key for a project's state directory, derived from its canonical root.
///
/// The key is `<name>-<hash>`: a readable prefix taken from the root's last
/// component (ASCII letters, digits, `-`, `_` and `.` kept, anything else
/// replaced by `_`, at most 32 characters), then 16 hex digits of a keyed
/// BLAKE3 hash of the full path. The hash reads the path's raw bytes (UTF-16
/// units on Windows), so the key is the same on every run and every build for
/// the same path. Pass a canonical path: the function does not touch the
/// filesystem, so two spellings of one directory give two keys.
#[must_use]
pub fn project_key(canonical_root: &Path) -> ProjectKey {
    let name = canonical_root
        .file_name()
        .map_or_default(|name| name.to_string_lossy());
    ProjectKey(readable_key(
        PROJECT_KEY_CONTEXT,
        &path_bytes(canonical_root),
        &name,
    ))
}

/// A name of the form `<name>-<hash>`, as [`project_key`] describes, hashing
/// `bytes` under `context` and taking the readable prefix from `name`.
fn readable_key(context: &str, bytes: &[u8], name: &str) -> String {
    let mut hasher = blake3::Hasher::new_derive_key(context);
    hasher.update(bytes);
    let hex = hasher.finalize().to_hex();
    let hash = &hex[..PROJECT_KEY_HASH_HEX_LEN];

    let name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(PROJECT_KEY_NAME_MAX)
        .collect();
    // A leading dot would hide the directory on Unix.
    let name = name.trim_start_matches('.');

    if name.is_empty() {
        hash.to_owned()
    } else {
        format!("{name}-{hash}")
    }
}

/// What a project's identity comes from (spec 3.7), in the order inference
/// tries them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ProjectSource {
    /// The repository's origin URL, normalized by [`normalize_origin_url`].
    /// Every clone of the repository shares it.
    Origin(String),
    /// The repository's root in its main checkout, for a repository without
    /// a usable origin.
    RepositoryRoot(PathBuf),
    /// The working directory, outside any repository.
    WorkingDirectory(PathBuf),
}

impl ProjectSource {
    /// Infers the source for the project that `identity` names, reading the
    /// repository's git config but never running git.
    ///
    /// The repository is the nearest directory at or above
    /// [`ProjectIdentity::path`] with a `.git` directory. Its origin is the
    /// first `url` of `[remote "origin"]` in `.git/config`, if it normalizes.
    /// A `.git` file (a submodule, or a checkout made with
    /// `--separate-git-dir`) is not followed, so that checkout is identified
    /// by its root. A linked worktree's identity already points into its main
    /// checkout, so it shares the main checkout's source. With no repository
    /// at all, the source is the identity's path.
    ///
    /// Only a missing `.git` entry or `.git/config` counts as absent. The
    /// config is read as bytes, so a byte that is not UTF-8 elsewhere in the
    /// file does not change the origin. An origin URL that is not valid UTF-8
    /// is not usable, so such a repository is identified by its root.
    ///
    /// # Errors
    ///
    /// Returns [`PathsError::Io`] if a `.git` entry at or above the path, or
    /// the repository's `.git/config`, exists but cannot be read.
    pub fn infer(identity: &ProjectIdentity) -> Result<Self, PathsError> {
        let path = identity.path();
        for dir in path.ancestors() {
            let dot_git = dir.join(GIT_MARKER);
            let Some(meta) = if_exists(fs::symlink_metadata(&dot_git), READ_GIT, &dot_git)? else {
                continue;
            };
            if !meta.is_dir() {
                return Ok(Self::RepositoryRoot(dir.to_path_buf()));
            }
            let config = dot_git.join("config");
            let origin = if_exists(fs::read(&config), READ_GIT, &config)?
                .and_then(|bytes| config_origin(&bytes));
            return Ok(origin.map_or_else(|| Self::RepositoryRoot(dir.to_path_buf()), Self::Origin));
        }
        Ok(Self::WorkingDirectory(path.to_path_buf()))
    }

    /// The project id this source gives: a readable name, a dash, and 16 hex
    /// digits of a keyed hash, as [`project_key`] describes. An origin's name
    /// is the last segment of its path, and its hash covers the normalized
    /// URL. A path's id has the text of its [`project_key`].
    #[must_use]
    pub fn project_id(&self) -> ProjectId {
        match self {
            Self::Origin(url) => {
                let name = url.rsplit('/').next().unwrap_or_default();
                ProjectId::new(readable_key(ORIGIN_KEY_CONTEXT, url.as_bytes(), name))
            }
            Self::RepositoryRoot(path) | Self::WorkingDirectory(path) => {
                project_key(path).into_project_id()
            }
        }
    }
}

/// The normalized origin URL in the bytes of a git config file, if it has a
/// usable one. Bytes that are not UTF-8 are replaced before parsing, so they
/// affect only the value they are in: an origin URL that decoding changed is
/// not usable. A file that is valid UTF-8 is parsed exactly as written.
fn config_origin(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let replaced = matches!(text, Cow::Owned(_));
    let url = origin_url(&text)?;
    if replaced && url.contains(char::REPLACEMENT_CHARACTER) {
        return None;
    }
    normalize_origin_url(&url)
}

/// The `url` of `[remote "origin"]` in the text of a git config file, if it
/// has one. Only the plain syntax git writes is read: includes, `insteadOf`
/// rewrites and escapes inside quoted values are not applied.
fn origin_url(config: &str) -> Option<String> {
    let mut in_origin = false;
    for line in config.lines() {
        let line = line.trim();
        if let Some(header) = line.strip_prefix('[') {
            let header = header.split(']').next().unwrap_or_default().trim();
            in_origin = header
                .split_once(char::is_whitespace)
                .is_some_and(|(section, sub)| {
                    section.eq_ignore_ascii_case("remote") && sub.trim() == "\"origin\""
                });
            continue;
        }
        if !in_origin {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim().eq_ignore_ascii_case("url") {
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .unwrap_or(value);
            return Some(value.to_owned());
        }
    }
    None
}

/// Normalizes a repository's origin URL so that every way of naming one
/// repository gives one string: `<host>/<path>`, with the host in lower
/// case, and without the scheme, credentials, port, trailing slashes or
/// `.git` suffix. `https://user@GitHub.com/plx/verona.git`,
/// `git@github.com:plx/verona` and `ssh://git@github.com:22/plx/verona/`
/// all give `github.com/plx/verona`.
///
/// Returns `None` for a URL with no host, such as a local path or a
/// `file://` URL, because such a path names a place on one machine rather
/// than a repository.
#[must_use]
pub fn normalize_origin_url(url: &str) -> Option<String> {
    let url = url.trim();
    let (authority, path) = if let Some((scheme, rest)) = url.split_once("://") {
        if scheme.eq_ignore_ascii_case("file") {
            return None;
        }
        rest.split_once('/').unwrap_or((rest, ""))
    } else {
        // The scp-like syntax, `[user@]host:path`. A colon after a slash, or
        // none at all, makes it a local path.
        let (authority, path) = url.split_once(':')?;
        if authority.contains('/') || authority.contains('\\') || authority.len() < 2 {
            // A single letter before the colon is a Windows drive.
            return None;
        }
        (authority, path)
    };
    let host = authority.rsplit('@').next().unwrap_or_default();
    // Drop a port, but keep a bracketed IPv6 address whole.
    let host = match host.rfind(':') {
        Some(colon) if !host[colon..].contains(']') => &host[..colon],
        _ => host,
    };
    if host.is_empty() {
        return None;
    }
    let path = path.trim_matches('/');
    let path = path
        .strip_suffix(".git")
        .unwrap_or(path)
        .trim_end_matches('/');
    if path.is_empty() {
        return None;
    }
    Some(format!("{}/{path}", host.to_ascii_lowercase()))
}

/// The data directory of one project, `<data>/projects/<project_id>`, which
/// holds its sessions, objects and catalog (spec 3.7).
///
/// This names the directory only. `verona_store::layout` names the files
/// inside it and creates them when the project is opened. A [`StorageLayout`]
/// makes it, so [`dir`](Self::dir) always ends in [`id`](Self::id).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectDataPaths {
    id: ProjectId,
    dir: PathBuf,
}

impl ProjectDataPaths {
    /// The project id, which is the name of the directory.
    #[must_use]
    pub fn id(&self) -> &ProjectId {
        &self.id
    }

    /// The project's data directory, `<data>/projects/<project_id>`.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl StorageLayout {
    /// The directory that holds every project's data directory,
    /// `<data>/projects`.
    #[must_use]
    pub fn project_data_root(&self) -> PathBuf {
        self.data.join(PROJECTS_DIR)
    }

    /// The data paths for the project that `identity` names, with its source
    /// inferred by [`ProjectSource::infer`].
    ///
    /// # Errors
    ///
    /// Returns [`PathsError::Io`] if the project's Git metadata exists but
    /// cannot be read, as [`ProjectSource::infer`] describes.
    pub fn project_data(&self, identity: &ProjectIdentity) -> Result<ProjectDataPaths, PathsError> {
        Ok(self.project_data_for(&ProjectSource::infer(identity)?))
    }

    /// The data paths for a project with a known source, such as one the user
    /// declared because inference gets it wrong.
    #[must_use]
    pub fn project_data_for(&self, source: &ProjectSource) -> ProjectDataPaths {
        self.project_data_named(source.project_id())
    }

    /// The data paths for the project with this id, such as one that was found
    /// by the name of its directory in [`StorageLayout::project_data_root`].
    ///
    /// Returns `None` if the id is not the name of one directory. A session can
    /// have recorded such an id, for example `github.com/plx/verona` or `..`,
    /// and its path would be another directory than the project's.
    #[must_use]
    pub fn project_data_by_id(&self, id: ProjectId) -> Option<ProjectDataPaths> {
        let mut components = Path::new(id.as_str()).components();
        let is_name = matches!(
            (components.next(), components.next()),
            // `components` ignores a slash or a `/.` at the end.
            (Some(Component::Normal(name)), None) if name == id.as_str()
        );
        is_name.then(|| self.project_data_named(id))
    }

    /// The data paths for an id that is the name of one directory.
    fn project_data_named(&self, id: ProjectId) -> ProjectDataPaths {
        let dir = self.project_data_root().join(id.as_str());
        ProjectDataPaths { id, dir }
    }
}

/// The bytes of a path in a form that does not change between runs or Rust
/// versions (unlike `OsStr::as_encoded_bytes`, whose encoding is unspecified).
fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect()
    }
    #[cfg(not(any(unix, windows)))]
    {
        path.to_string_lossy().into_owned().into_bytes()
    }
}

/// The action [`PathsError::Io`] names when Git metadata cannot be read.
pub(crate) const READ_GIT: &str = "read Git metadata";

/// The value of an I/O operation on `path`, `None` if the path does not
/// exist, and [`PathsError::Io`] for any other error.
pub(crate) fn if_exists<T>(
    result: io::Result<T>,
    action: &'static str,
    path: &Path,
) -> Result<Option<T>, PathsError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(PathsError::Io {
            action,
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Creates `dir` and any missing parents. On Unix, each directory this
/// creates is owner-only (mode `0o700`). A directory that already exists
/// keeps its mode.
///
/// Verona creates the directories that can hold conversation content, such
/// as the roots in [`StorageLayout::ensure`] and a project's data
/// directories, this way.
///
/// # Errors
///
/// Returns the error from creating a directory, for example because a file
/// is in the way or the parent is not writable.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// [`create_private_dir`], reporting a failure as [`PathsError::Io`].
pub(crate) fn create_dir(dir: &Path) -> Result<(), PathsError> {
    create_private_dir(dir).map_err(|source| PathsError::Io {
        action: "create directory",
        path: dir.to_path_buf(),
        source,
    })
}

/// Which platform convention the base directories follow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirStyle {
    /// The XDG base directory spec, used on Linux and other Unix systems.
    Xdg,
    /// macOS, under `~/Library`.
    Apple,
    /// Windows known folders.
    Windows,
}

/// The platform base directories, before Verona's own names are added.
#[derive(Debug, Clone)]
struct BaseDirs {
    style: DirStyle,
    home: PathBuf,
    config: PathBuf,
    data: PathBuf,
    state: PathBuf,
    cache: PathBuf,
}

impl BaseDirs {
    /// Reads the base directories for this platform through `etcetera`.
    ///
    /// Fails with [`PathsError::NoHomeDir`] when [`home_dir`] finds no home,
    /// before `etcetera` can build roots from an empty or relative one.
    /// `etcetera` reads the same [`std::env::home_dir`] value, so its
    /// directories sit under the accepted home.
    fn native() -> Result<Self, PathsError> {
        let home = home_dir().ok_or(PathsError::NoHomeDir)?;
        #[expect(
            clippy::map_err_ignore,
            reason = "HomeDirError has one meaning, which NoHomeDir names"
        )]
        let strategy =
            etcetera::base_strategy::choose_native_strategy().map_err(|_| PathsError::NoHomeDir)?;
        let style = if cfg!(windows) {
            DirStyle::Windows
        } else if cfg!(any(target_os = "macos", target_os = "ios")) {
            DirStyle::Apple
        } else {
            DirStyle::Xdg
        };
        Ok(Self::from_strategy(style, home, &strategy))
    }

    /// Copies the directories out of an `etcetera` strategy. Strategies
    /// without a state directory fall back to the data directory.
    fn from_strategy(style: DirStyle, home: PathBuf, strategy: &impl BaseStrategy) -> Self {
        let data = strategy.data_dir();
        Self {
            style,
            home,
            config: strategy.config_dir(),
            state: strategy.state_dir().unwrap_or_else(|| data.clone()),
            data,
            cache: strategy.cache_dir(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unreachable_platform() -> Result<BaseDirs, PathsError> {
        panic!("the platform lookup must not run when VERONA_HOME is set")
    }

    fn base(style: DirStyle) -> BaseDirs {
        let home = PathBuf::from("/home/ada");
        BaseDirs {
            style,
            config: home.join(".config"),
            data: home.join(".local/share"),
            state: home.join(".local/state"),
            cache: home.join(".cache"),
            home,
        }
    }

    #[test]
    fn override_puts_every_root_under_verona_home() {
        let layout =
            StorageLayout::resolve(Some(OsStr::new("/opt/vh")), unreachable_platform).expect("ok");
        assert_eq!(layout.config_dir(), Path::new("/opt/vh/config"));
        assert_eq!(layout.user_file(), Path::new("/opt/vh/config/config.toml"));
        assert_eq!(
            layout.model_overrides_file(),
            Path::new("/opt/vh/config/models.json")
        );
        assert_eq!(layout.data_dir(), Path::new("/opt/vh/data"));
        assert_eq!(layout.state_dir(), Path::new("/opt/vh/state"));
        assert_eq!(layout.cache_dir(), Path::new("/opt/vh/cache"));
        assert_eq!(layout.log_dir(), Path::new("/opt/vh/logs"));
        assert_eq!(layout.database_path(), Path::new("/opt/vh/data/verona.db"));
        assert_eq!(layout.projects_dir(), Path::new("/opt/vh/state/projects"));
    }

    #[test]
    fn override_must_be_absolute() {
        let err = StorageLayout::resolve(Some(OsStr::new("rel/home")), unreachable_platform)
            .expect_err("relative override");
        assert!(matches!(err, PathsError::RelativeHome(path) if path == Path::new("rel/home")));
    }

    #[test]
    fn empty_override_falls_back_to_platform() {
        let layout =
            StorageLayout::resolve(Some(OsStr::new("")), || Ok(base(DirStyle::Xdg))).expect("ok");
        assert_eq!(layout.config_dir(), Path::new("/home/ada/.config/verona"));
    }

    #[test]
    fn missing_home_is_reported() {
        let err = StorageLayout::resolve(None, || Err(PathsError::NoHomeDir)).expect_err("no home");
        assert!(matches!(err, PathsError::NoHomeDir));
    }

    #[test]
    fn xdg_layout() {
        let layout = StorageLayout::resolve(None, || Ok(base(DirStyle::Xdg))).expect("ok");
        assert_eq!(layout.config_dir(), Path::new("/home/ada/.config/verona"));
        assert_eq!(
            layout.user_file(),
            Path::new("/home/ada/.config/verona/config.toml")
        );
        assert_eq!(
            layout.data_dir(),
            Path::new("/home/ada/.local/share/verona")
        );
        assert_eq!(
            layout.state_dir(),
            Path::new("/home/ada/.local/state/verona")
        );
        assert_eq!(layout.cache_dir(), Path::new("/home/ada/.cache/verona"));
        assert_eq!(
            layout.log_dir(),
            Path::new("/home/ada/.local/state/verona/logs")
        );
        assert_eq!(
            layout.database_path(),
            Path::new("/home/ada/.local/share/verona/verona.db")
        );
    }

    #[test]
    fn apple_layout() {
        let layout = StorageLayout::from_base_dirs(&base(DirStyle::Apple));
        let support = Path::new("/home/ada/Library/Application Support/Verona");
        assert_eq!(layout.config_dir(), support.join("config"));
        assert_eq!(layout.data_dir(), support.join("data"));
        assert_eq!(layout.state_dir(), support.join("state"));
        assert_eq!(
            layout.cache_dir(),
            Path::new("/home/ada/Library/Caches/Verona")
        );
        assert_eq!(layout.log_dir(), Path::new("/home/ada/Library/Logs/Verona"));
    }

    #[test]
    fn windows_layout() {
        let layout = StorageLayout::from_base_dirs(&base(DirStyle::Windows));
        let data = Path::new("/home/ada/.local/share/verona");
        assert_eq!(layout.config_dir(), Path::new("/home/ada/.config/verona"));
        assert_eq!(layout.data_dir(), data);
        assert_eq!(layout.state_dir(), data.join("state"));
        assert_eq!(layout.log_dir(), data.join("logs"));
        assert_eq!(layout.cache_dir(), Path::new("/home/ada/.cache/verona"));
    }

    #[test]
    fn roots_are_distinct_in_every_style() {
        let layouts = [
            StorageLayout::under_home("/vh"),
            StorageLayout::from_base_dirs(&base(DirStyle::Xdg)),
            StorageLayout::from_base_dirs(&base(DirStyle::Apple)),
            StorageLayout::from_base_dirs(&base(DirStyle::Windows)),
        ];
        for layout in layouts {
            let roots = [
                layout.config_dir(),
                layout.data_dir(),
                layout.state_dir(),
                layout.cache_dir(),
                layout.log_dir(),
            ];
            for (i, a) in roots.iter().enumerate() {
                for b in &roots[i + 1..] {
                    assert_ne!(a, b, "{layout:?}");
                }
            }
        }
    }

    #[test]
    fn native_platform_resolves() {
        // Only checks that the etcetera lookup works here; the exact
        // directories depend on the machine running the tests.
        if let Ok(base) = BaseDirs::native() {
            let layout = StorageLayout::from_base_dirs(&base);
            assert!(layout.config_dir().is_absolute());
            assert!(layout.log_dir().is_absolute());
        }
    }

    /// Runs this test binary again with `VERONA_HOME` set, so that
    /// `from_env` reads a real environment without mutating this process's.
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test reruns itself with VERONA_HOME set in the child's environment"
    )]
    fn from_env_reads_verona_home() {
        const CHILD: &str = "VERONA_PATHS_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let layout = StorageLayout::from_env().expect("from_env");
            assert_eq!(layout, StorageLayout::under_home("/srv/verona-home"));
            return;
        }
        let exe = std::env::current_exe().expect("current exe");
        let output = std::process::Command::new(exe)
            .args([
                "--exact",
                "paths::tests::from_env_reads_verona_home",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .env(HOME_ENV, "/srv/verona-home")
            .output()
            .expect("run child test");
        assert!(
            output.status.success(),
            "child test failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn home_must_be_absolute() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let absolute = dir.path().to_path_buf();
        assert!(absolute.is_absolute());
        assert_eq!(absolute_home(Some(absolute.clone())), Some(absolute));
        assert_eq!(absolute_home(Some(PathBuf::new())), None);
        assert_eq!(absolute_home(Some(PathBuf::from("relative/home"))), None);
        assert_eq!(absolute_home(None), None);
    }

    /// Runs this test binary again with each `HOME`, so that `home_dir` and
    /// `from_env` read a real environment without mutating this process's.
    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test reruns itself with HOME set in the child's environment"
    )]
    fn home_dir_and_platform_roots_refuse_a_relative_home() {
        const CHILD: &str = "VERONA_PATHS_TEST_HOME_CHILD";
        if let Some(expected) = std::env::var_os(CHILD) {
            let layout = StorageLayout::from_env();
            if expected.is_empty() {
                assert_eq!(home_dir(), None);
                assert!(matches!(layout, Err(PathsError::NoHomeDir)), "{layout:?}");
            } else {
                let expected = PathBuf::from(expected);
                assert_eq!(home_dir().as_ref(), Some(&expected));
                let layout = layout.expect("platform roots");
                for root in [
                    layout.config_dir(),
                    layout.data_dir(),
                    layout.state_dir(),
                    layout.cache_dir(),
                    layout.log_dir(),
                ] {
                    assert!(root.starts_with(&expected), "{root:?}");
                }
            }
            return;
        }
        let exe = std::env::current_exe().expect("current exe");
        for (home, expected) in [
            ("/srv/verona-user", "/srv/verona-user"),
            ("relative/home", ""),
        ] {
            let output = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "paths::tests::home_dir_and_platform_roots_refuse_a_relative_home",
                    "--test-threads=1",
                ])
                .env(CHILD, expected)
                .env("HOME", home)
                .env_remove(HOME_ENV)
                .env_remove("XDG_CONFIG_HOME")
                .env_remove("XDG_DATA_HOME")
                .env_remove("XDG_STATE_HOME")
                .env_remove("XDG_CACHE_HOME")
                .output()
                .expect("run child test");
            assert!(
                output.status.success(),
                "child test with HOME={home:?} failed:\n{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn project_key_is_stable() {
        // Pinned values: if these change, every user's project state moves.
        assert_eq!(
            project_key(Path::new("/home/ada/src/verona")).as_str(),
            "verona-691889fcb8e66f2b"
        );
        // The root has no name, so its key is the bare hash. It is compared as
        // a number because the spell checker reads some hex runs as words.
        let root = project_key(Path::new("/"));
        assert_eq!(
            u64::from_str_radix(root.as_str(), 16),
            Ok(0x7ba6_2534_d19d_a08c)
        );
    }

    #[test]
    fn project_key_shape() {
        let key = project_key(Path::new("/work/My Project (copy)"));
        let (name, hash) = key.as_str().rsplit_once('-').expect("name-hash");
        assert_eq!(name, "My_Project__copy_");
        assert_eq!(hash.len(), PROJECT_KEY_HASH_HEX_LEN);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));

        let long = project_key(Path::new(&format!("/work/{}", "x".repeat(100))));
        assert_eq!(
            long.as_str().len(),
            PROJECT_KEY_NAME_MAX + 1 + PROJECT_KEY_HASH_HEX_LEN
        );

        let hidden = project_key(Path::new("/work/.dotfiles"));
        assert!(hidden.as_str().starts_with("dotfiles-"), "{hidden}");
    }

    #[test]
    fn project_key_separates_same_named_roots() {
        assert_ne!(
            project_key(Path::new("/a/app")),
            project_key(Path::new("/b/app"))
        );
    }

    #[test]
    fn project_paths_sit_under_state() {
        let layout = StorageLayout::under_home("/vh");
        let project = layout.project_for_canonical_root("/home/ada/src/verona");
        assert_eq!(project.root(), Path::new("/home/ada/src/verona"));
        assert_eq!(
            project.key(),
            &project_key(Path::new("/home/ada/src/verona"))
        );
        assert_eq!(
            project.state_dir(),
            Path::new("/vh/state/projects").join(project.key().as_str())
        );
    }

    #[test]
    fn project_canonicalizes_its_root() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let root = tmp.path().join("repo");
        fs::create_dir_all(root.join("sub")).expect("mkdir");
        let layout = StorageLayout::under_home(tmp.path().join("vh"));

        let direct = layout.project(&root).expect("direct");
        let roundabout = layout.project(root.join("sub/..")).expect("roundabout");
        assert_eq!(direct, roundabout);
        assert_eq!(direct.root(), root.canonicalize().expect("canonical"));

        let missing = layout.project(tmp.path().join("missing"));
        assert!(matches!(missing, Err(PathsError::Io { .. })));
    }

    #[test]
    fn ensure_creates_every_directory() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let layout = StorageLayout::under_home(tmp.path().join("vh"));
        layout.ensure().expect("ensure");
        layout.ensure().expect("ensure is idempotent");
        for dir in [
            layout.config_dir(),
            layout.data_dir(),
            layout.state_dir(),
            layout.cache_dir(),
            layout.log_dir(),
        ] {
            assert!(dir.is_dir(), "{dir:?}");
        }

        let project = layout.project(tmp.path()).expect("project");
        project.ensure().expect("project ensure");
        assert!(project.state_dir().is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(layout.data_dir())
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "data dir is owner-only: {mode:o}");
        }
    }

    #[test]
    fn ensure_reports_the_failing_path() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let file = tmp.path().join("file");
        fs::write(&file, b"").expect("write");
        let layout = StorageLayout::under_home(&file);
        let err = layout.ensure().expect_err("cannot create under a file");
        assert!(
            matches!(&err, PathsError::Io { path, .. } if path.starts_with(&file)),
            "{err}"
        );
    }

    #[test]
    fn origin_urls_normalize_to_host_and_path() {
        for url in [
            "https://github.com/plx/verona.git",
            "https://user:token@GitHub.com/plx/verona/",
            "git@github.com:plx/verona.git",
            "github.com:plx/verona",
            "ssh://git@github.com:22/plx/verona",
            "git://github.com/plx/verona.git/",
        ] {
            assert_eq!(
                normalize_origin_url(url).as_deref(),
                Some("github.com/plx/verona"),
                "{url}"
            );
        }
        assert_eq!(
            normalize_origin_url("ssh://[::1]:2222/srv/repo.git").as_deref(),
            Some("[::1]/srv/repo")
        );
        assert_eq!(
            normalize_origin_url("git@Example.org:team/repo.GIT").as_deref(),
            Some("example.org/team/repo.GIT")
        );
        for local in [
            "/srv/git/verona.git",
            "../verona",
            "file:///srv/git/verona.git",
            "C:\\repos\\verona",
            "C:/repos/verona",
            "https://github.com/",
            "",
        ] {
            assert_eq!(normalize_origin_url(local), None, "{local}");
        }
    }

    #[test]
    fn origin_url_reads_the_origin_remote_only() {
        let config = "[core]\n\tbare = false\n\
                      [remote \"upstream\"]\n\turl = https://example.com/up.git\n\
                      [Remote \"origin\"]\n\tfetch = +refs/heads/*:refs/remotes/origin/*\n\
                      \tURL = \"git@example.com:me/fork.git\"\n\
                      [branch \"main\"]\n\tremote = origin\n";
        assert_eq!(
            origin_url(config).as_deref(),
            Some("git@example.com:me/fork.git")
        );
        assert_eq!(origin_url("[remote \"upstream\"]\nurl = x\n"), None);
    }

    fn git_repo(root: &Path, origin: Option<&str>) {
        fs::create_dir_all(root.join(".git")).expect("mkdir .git");
        let mut config = String::from("[core]\n\tbare = false\n");
        if let Some(url) = origin {
            config.push_str("[remote \"origin\"]\n\turl = ");
            config.push_str(url);
            config.push('\n');
        }
        fs::write(root.join(".git/config"), config).expect("write config");
    }

    #[test]
    fn project_source_prefers_origin_then_repository_then_directory() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let clone_a = tmp.path().join("a/verona");
        let clone_b = tmp.path().join("b/verona-copy");
        let local = tmp.path().join("local");
        let plain = tmp.path().join("plain");
        git_repo(&clone_a, Some("https://github.com/plx/verona.git"));
        git_repo(&clone_b, Some("git@github.com:plx/verona"));
        git_repo(&local, None);
        fs::create_dir_all(local.join("sub/dir")).expect("mkdir sub");
        fs::create_dir_all(&plain).expect("mkdir plain");

        let identity = |dir: &Path| ProjectIdentity::resolve(dir).expect("identity");
        let infer = |dir: &Path| ProjectSource::infer(&identity(dir)).expect("infer");
        let source_a = infer(&clone_a);
        assert_eq!(
            source_a,
            ProjectSource::Origin("github.com/plx/verona".to_owned())
        );
        assert_eq!(infer(&clone_b), source_a);

        let local_root = local.canonicalize().expect("canonical");
        assert_eq!(
            infer(&local.join("sub/dir")),
            ProjectSource::RepositoryRoot(local_root)
        );

        // The temp dir must not sit inside a repository for this case.
        let plain_identity = identity(&plain);
        if !plain_identity
            .path()
            .ancestors()
            .any(|dir| dir.join(".git").exists())
        {
            assert_eq!(
                ProjectSource::infer(&plain_identity).expect("infer"),
                ProjectSource::WorkingDirectory(plain_identity.path().to_path_buf())
            );
        }
    }

    #[test]
    fn bytes_that_are_not_utf8_affect_only_their_own_value() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let repo = tmp.path().join("repo");
        git_repo(&repo, None);
        let mut config = b"[core]\n\tbare = false\n[user]\n\tname = Ren\xe9e\n".to_vec();
        config
            .extend_from_slice(b"[remote \"origin\"]\n\turl = https://github.com/plx/verona.git\n");
        fs::write(repo.join(".git/config"), &config).expect("write config");
        let identity = ProjectIdentity::resolve(&repo).expect("identity");
        assert_eq!(
            ProjectSource::infer(&identity).expect("infer"),
            ProjectSource::Origin("github.com/plx/verona".to_owned())
        );

        // An origin URL that is not UTF-8 itself is unusable, as before.
        fs::write(
            repo.join(".git/config"),
            b"[remote \"origin\"]\n\turl = https://example.com/caf\xe9.git\n",
        )
        .expect("write config");
        assert_eq!(
            ProjectSource::infer(&identity).expect("infer"),
            ProjectSource::RepositoryRoot(identity.path().to_path_buf())
        );
    }

    #[test]
    fn unreadable_git_config_is_an_error() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let repo = tmp.path().join("repo");
        // A directory gives an I/O error other than "not found" when read,
        // even for root, which file permissions would not stop.
        fs::create_dir_all(repo.join(".git/config")).expect("config directory");
        let identity = ProjectIdentity::resolve(&repo).expect("identity");
        let err = ProjectSource::infer(&identity).expect_err("unreadable config");
        let config = identity.path().join(".git/config");
        assert!(
            matches!(&err, PathsError::Io { path, .. } if *path == config),
            "{err}"
        );
        assert!(err.to_string().contains(".git/config"), "{err}");
        let layout = StorageLayout::under_home(tmp.path().join("vh"));
        assert!(layout.project_data(&identity).is_err());

        // A repository without a config file has no origin.
        fs::remove_dir(&config).expect("remove config directory");
        assert_eq!(
            ProjectSource::infer(&identity).expect("infer"),
            ProjectSource::RepositoryRoot(identity.path().to_path_buf())
        );
    }

    #[test]
    fn project_ids_are_stable_and_separate_sources() {
        let origin = ProjectSource::Origin("github.com/plx/verona".to_owned());
        let id = origin.project_id();
        // Pinned: if this changes, every user's project data moves.
        assert_eq!(id.as_str(), "verona-c9fe821e9a7b969e");
        assert_ne!(
            ProjectSource::Origin("gitlab.com/plx/verona".to_owned()).project_id(),
            id
        );

        let root = Path::new("/home/ada/src/verona");
        let path_id = project_key(root).into_project_id();
        assert_eq!(path_id.as_str(), "verona-691889fcb8e66f2b");
        assert_eq!(
            ProjectSource::RepositoryRoot(root.to_path_buf()).project_id(),
            path_id
        );
        assert_eq!(
            ProjectSource::WorkingDirectory(root.to_path_buf()).project_id(),
            path_id
        );
    }

    #[test]
    fn project_data_paths_follow_the_spec_layout() {
        let layout = StorageLayout::under_home("/vh");
        let source = ProjectSource::Origin("github.com/plx/verona".to_owned());
        let paths = layout.project_data_for(&source);
        let dir = Path::new("/vh/data/projects").join(source.project_id().as_str());
        assert_eq!(layout.project_data_root(), Path::new("/vh/data/projects"));
        assert_eq!(paths.id(), &source.project_id());
        assert_eq!(paths.dir(), dir);
        assert_eq!(layout.project_data_by_id(source.project_id()), Some(paths));
    }

    #[test]
    fn project_data_by_id_takes_only_the_name_of_one_directory() {
        let layout = StorageLayout::under_home("/vh");
        for name in ["verona-c9fe821e9a7b969e", "c9fe821e9a7b969e", "a b", "..."] {
            let paths = layout
                .project_data_by_id(ProjectId::new(name))
                .expect("the name of a directory");
            assert_eq!(paths.id().as_str(), name);
            assert_eq!(paths.dir(), layout.project_data_root().join(name));
        }
        // A session can have recorded any of these.
        for text in [
            "",
            ".",
            "..",
            "/",
            "/etc",
            "a/",
            "a/.",
            "../a",
            "github.com/plx/verona",
        ] {
            assert_eq!(
                layout.project_data_by_id(ProjectId::new(text)),
                None,
                "{text}"
            );
        }
    }

    #[test]
    fn project_data_infers_its_source_without_creating_anything() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        git_repo(
            &tmp.path().join("repo"),
            Some("https://example.com/team/app.git"),
        );
        let layout = StorageLayout::under_home(tmp.path().join("vh"));
        let identity = ProjectIdentity::resolve(tmp.path().join("repo")).expect("identity");
        let paths = layout.project_data(&identity).expect("project data");
        let source = ProjectSource::Origin("example.com/team/app".to_owned());
        assert_eq!(paths, layout.project_data_for(&source));
        assert!(!layout.data_dir().exists());
    }

    #[test]
    fn private_dirs_are_owner_only_and_keep_an_existing_mode() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let nested = tmp.path().join("a/b");
        create_private_dir(&nested).expect("create");
        create_private_dir(&nested).expect("creating again is a no-op");
        assert!(nested.is_dir());

        let blocked = tmp.path().join("file");
        fs::write(&blocked, b"").expect("write");
        assert!(create_private_dir(&blocked.join("dir")).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |dir: &Path| fs::metadata(dir).expect("metadata").permissions().mode();
            for dir in [tmp.path().join("a"), nested.clone()] {
                assert_eq!(mode(&dir) & 0o077, 0, "{dir:?}: {:o}", mode(&dir));
            }
            let shared = tmp.path().join("shared");
            fs::create_dir(&shared).expect("mkdir");
            fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).expect("chmod");
            create_private_dir(&shared).expect("existing");
            assert_eq!(mode(&shared) & 0o777, 0o755);
        }
    }
}
