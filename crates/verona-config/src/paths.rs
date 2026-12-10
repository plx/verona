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
//! Each project gets a state directory, `<state>/projects/<key>`, where the
//! key is derived from a hash of the project's canonical root (see
//! [`project_key`]). The key depends only on that path, so it is the same on
//! every run.
//!
//! Each project also has a personal settings file under the config root,
//! `<config>/projects/<key>/config.toml`, whose key every worktree of the
//! project shares. [`crate::personal`] (#347) resolves that key and the file.
//!
//! Everything here is a pure path computation except [`StorageLayout::from_env`]
//! (which reads the environment and the home directory),
//! [`StorageLayout::project`] (which canonicalizes the root), and the
//! `ensure` methods (which create directories).

use std::ffi::OsStr;
use std::fs::DirBuilder;
use std::io;
use std::path::{Path, PathBuf};

use etcetera::BaseStrategy;

/// The environment variable that moves every Verona root under one directory.
pub const HOME_ENV: &str = "VERONA_HOME";

/// The directory name used under the XDG and Windows base directories.
const APP_DIR: &str = "verona";

/// The directory name used under `~/Library` on macOS.
const APPLE_APP_DIR: &str = "Verona";

/// The name of the directory, under the state root, that holds project state,
/// and under the config root, that holds personal project settings.
pub(crate) const PROJECTS_DIR: &str = "projects";

/// The file name of the database, inside the data root.
const DATABASE_FILE: &str = "verona.db";

/// The domain-separation context for project keys. Changing it changes every
/// key, so it carries a version.
const PROJECT_KEY_CONTEXT: &str = "verona 2026-12-10 project state key v1";

/// How many hex digits of the hash a project key keeps (64 bits).
const PROJECT_KEY_HASH_HEX_LEN: usize = 16;

/// The longest readable prefix a project key keeps from the root's name.
const PROJECT_KEY_NAME_MAX: usize = 32;

/// An error from resolving or creating Verona's directories.
#[derive(Debug, thiserror::Error)]
pub enum PathsError {
    /// No `VERONA_HOME` was set and the user's home directory is unknown.
    #[error(
        "could not locate the home directory; set {HOME_ENV} to choose where Verona keeps its files"
    )]
    NoHomeDir,
    /// `VERONA_HOME` was set to a relative path.
    #[error("{HOME_ENV} must be an absolute path, got {0:?}")]
    RelativeHome(PathBuf),
    /// A filesystem operation on `path` failed.
    #[error("{action} {path:?}: {source}")]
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
    /// [`PathsError::NoHomeDir`] if it is unset and the home directory cannot
    /// be found.
    pub fn from_env() -> Result<Self, PathsError> {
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
        let dir = self.projects_dir().join(&key);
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
    key: String,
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
    pub fn key(&self) -> &str {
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
pub fn project_key(canonical_root: &Path) -> String {
    let mut hasher = blake3::Hasher::new_derive_key(PROJECT_KEY_CONTEXT);
    hasher.update(&path_bytes(canonical_root));
    let hex = hasher.finalize().to_hex();
    let hash = &hex[..PROJECT_KEY_HASH_HEX_LEN];

    let name: String = canonical_root
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default()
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

/// Creates `dir` and any missing parents, owner-only on Unix.
pub(crate) fn create_dir(dir: &Path) -> Result<(), PathsError> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir).map_err(|source| PathsError::Io {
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
    fn native() -> Result<Self, PathsError> {
        let strategy =
            etcetera::base_strategy::choose_native_strategy().map_err(|_| PathsError::NoHomeDir)?;
        let style = if cfg!(windows) {
            DirStyle::Windows
        } else if cfg!(any(target_os = "macos", target_os = "ios")) {
            DirStyle::Apple
        } else {
            DirStyle::Xdg
        };
        Ok(Self::from_strategy(style, &strategy))
    }

    /// Copies the directories out of an `etcetera` strategy. Strategies
    /// without a state directory fall back to the data directory.
    fn from_strategy(style: DirStyle, strategy: &impl BaseStrategy) -> Self {
        let data = strategy.data_dir();
        Self {
            style,
            home: strategy.home_dir().to_path_buf(),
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

    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fresh directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("verona-paths-{label}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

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
    fn project_key_is_stable() {
        // Pinned values: if these change, every user's project state moves.
        assert_eq!(
            project_key(Path::new("/home/ada/src/verona")),
            "verona-691889fcb8e66f2b"
        );
        // The root has no name, so its key is the bare hash. It is compared as
        // a number because the spell checker reads some hex runs as words.
        let root = project_key(Path::new("/"));
        assert_eq!(u64::from_str_radix(&root, 16), Ok(0x7ba6_2534_d19d_a08c));
    }

    #[test]
    fn project_key_shape() {
        let key = project_key(Path::new("/work/My Project (copy)"));
        let (name, hash) = key.rsplit_once('-').expect("name-hash");
        assert_eq!(name, "My_Project__copy_");
        assert_eq!(hash.len(), PROJECT_KEY_HASH_HEX_LEN);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));

        let long = project_key(Path::new(&format!("/work/{}", "x".repeat(100))));
        assert_eq!(
            long.len(),
            PROJECT_KEY_NAME_MAX + 1 + PROJECT_KEY_HASH_HEX_LEN
        );

        let hidden = project_key(Path::new("/work/.dotfiles"));
        assert!(hidden.starts_with("dotfiles-"), "{hidden}");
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
            project_key(Path::new("/home/ada/src/verona"))
        );
        assert_eq!(
            project.state_dir(),
            Path::new("/vh/state/projects").join(project.key())
        );
    }

    #[test]
    fn project_canonicalizes_its_root() {
        let tmp = TempDir::new("canon");
        let root = tmp.0.join("repo");
        std::fs::create_dir_all(root.join("sub")).expect("mkdir");
        let layout = StorageLayout::under_home(tmp.0.join("vh"));

        let direct = layout.project(&root).expect("direct");
        let roundabout = layout.project(root.join("sub/..")).expect("roundabout");
        assert_eq!(direct, roundabout);
        assert_eq!(direct.root(), root.canonicalize().expect("canonical"));

        let missing = layout.project(tmp.0.join("missing"));
        assert!(matches!(missing, Err(PathsError::Io { .. })));
    }

    #[test]
    fn ensure_creates_every_directory() {
        let tmp = TempDir::new("ensure");
        let layout = StorageLayout::under_home(tmp.0.join("vh"));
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

        let project = layout.project(&tmp.0).expect("project");
        project.ensure().expect("project ensure");
        assert!(project.state_dir().is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(layout.data_dir())
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "data dir is owner-only: {mode:o}");
        }
    }

    #[test]
    fn ensure_reports_the_failing_path() {
        let tmp = TempDir::new("blocked");
        let file = tmp.0.join("file");
        std::fs::write(&file, b"").expect("write");
        let layout = StorageLayout::under_home(&file);
        let err = layout.ensure().expect_err("cannot create under a file");
        assert!(
            matches!(&err, PathsError::Io { path, .. } if path.starts_with(&file)),
            "{err}"
        );
    }
}
