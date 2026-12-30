//! The process environment Verona interprets, read once. Owned by #752.
//!
//! An [`EnvSnapshot`] holds the environment variables that give Verona a
//! location or an endpoint outside its own configuration: the user's home
//! directory, the other harnesses' user directories ([`CLAUDE_CONFIG_DIR`]
//! and [`CODEX_HOME`]), the user's shell ([`SHELL`]), the program search path
//! ([`PATH`]) and the base-URL variables of the built-in providers. The host
//! reads it once with [`EnvSnapshot::read`] and passes the values down, so
//! the crates below it read none of these variables themselves. Tests build
//! one from explicit pairs with [`EnvSnapshot::from_pairs`], without touching
//! the process environment.
//!
//! Every value follows the same two rules:
//!
//! - **Empty means unset.** A variable set to the empty string counts as not
//!   set at all.
//! - **Paths must be absolute.** A value that names a file or directory (the
//!   home directory, `CLAUDE_CONFIG_DIR`, `CODEX_HOME` and `SHELL`) is
//!   ignored when it is a relative path, and so is each relative entry of
//!   `PATH`, including an empty one. A relative path would resolve against
//!   whichever directory the process happens to run in.
//!
//! The home directory is the one [`paths::home_dir`] resolves, which applies
//! the same rules. Every nonempty base URL is parsed as an [`ApiRoot`].
//! [`EnvSnapshot::base_url`] applies the adapter's policy to the parsed URL.
//! A bad override affects only that provider. For a malformed API root the
//! snapshot retains the validation error and discards the supplied text.
//!
//! Other variables have other owners: [`crate::paths`] reads `VERONA_HOME`,
//! [`crate::load`] reads the `VERONA_*` configuration layer,
//! `verona-credentials` reads the credential variables, and
//! `verona-telemetry` reads `VERONA_LOG`, `VERONA_LOG_PRIVATE`, `RUST_LOG`
//! and `NO_COLOR`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use verona_types::{
    HttpEndpoint, InvalidEndpoint,
    endpoint::{ApiRoot, EndpointPolicy},
};

use crate::paths;

/// The variable [`EnvSnapshot::from_pairs`] takes the home directory from.
/// [`EnvSnapshot::read`] uses [`paths::home_dir`] instead.
pub const HOME: &str = "HOME";

/// The variable that moves Claude Code's user configuration directory.
pub const CLAUDE_CONFIG_DIR: &str = "CLAUDE_CONFIG_DIR";

/// The variable that moves Codex's user configuration directory.
pub const CODEX_HOME: &str = "CODEX_HOME";

/// The variable that names the user's login shell.
pub const SHELL: &str = "SHELL";

/// The variable that lists the directories searched for programs.
pub const PATH: &str = "PATH";

/// A base-URL variable whose value is not valid Unicode, so it cannot be a
/// URL.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{name} must be UTF-8")]
pub struct NotUnicode {
    /// The variable's name.
    pub name: String,
}

/// An invalid provider override. Keep the variable's name and the rule,
/// since the rejected value may contain credentials.
#[derive(Debug, thiserror::Error)]
pub enum BaseUrlError {
    /// A provider variable was not valid Unicode.
    #[error(transparent)]
    Encoding(#[from] NotUnicode),
    /// The URL violates the provider's endpoint policy.
    #[error("invalid endpoint in {name}")]
    Invalid {
        /// The variable's name.
        name: String,
        /// The rule that failed.
        #[source]
        source: InvalidEndpoint,
    },
}

/// The process environment Verona interprets. See the
/// [module documentation](self) for the variables it holds and the rules
/// applied to their values.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvSnapshot {
    home: Option<PathBuf>,
    claude_config_dir: Option<PathBuf>,
    codex_home: Option<PathBuf>,
    shell: Option<PathBuf>,
    search_path: Vec<PathBuf>,
    base_urls: BTreeMap<String, Result<HttpEndpoint<ApiRoot>, InvalidEndpoint>>,
}

impl EnvSnapshot {
    /// Reads this process's environment: the home directory that
    /// [`paths::home_dir`] resolves, the variables this module names, and
    /// each variable in `base_url_vars` except the reserved disclosure request.
    #[must_use]
    #[expect(
        clippy::disallowed_methods,
        reason = "the snapshot is where verona-config reads the variables Verona interprets"
    )]
    pub fn read(base_url_vars: &[&str]) -> Self {
        // The one place Verona reads these variables. Everything that
        // interprets them receives the values from this snapshot.
        Self::from_lookup(
            paths::home_dir(),
            |name| std::env::var_os(name),
            base_url_vars,
        )
    }

    /// Builds a snapshot as if `pairs` were the whole process environment.
    ///
    /// The home directory is the value of [`HOME`], with no lookup of the
    /// account's home directory. The base URLs are the values of the
    /// variables in `base_url_vars`, excluding the disclosure request.
    /// Pairs with other names are ignored. The last pair for each name wins.
    #[must_use]
    pub fn from_pairs<K, V>(pairs: impl IntoIterator<Item = (K, V)>, base_url_vars: &[&str]) -> Self
    where
        K: AsRef<OsStr>,
        V: AsRef<OsStr>,
    {
        let vars: BTreeMap<OsString, OsString> = pairs
            .into_iter()
            .map(|(name, value)| (name.as_ref().to_owned(), value.as_ref().to_owned()))
            .collect();
        let lookup = |name: &str| vars.get(OsStr::new(name)).cloned();
        Self::from_lookup(absolute(lookup(HOME)), lookup, base_url_vars)
    }

    /// Applies the module's rules to the values `lookup` returns. `home` has
    /// already been resolved.
    fn from_lookup(
        home: Option<PathBuf>,
        lookup: impl Fn(&str) -> Option<OsString>,
        base_url_vars: &[&str],
    ) -> Self {
        let search_path = lookup(PATH).map_or_default(|value| {
            std::env::split_paths(&value)
                .filter(|entry| entry.is_absolute())
                .collect()
        });
        let base_urls = base_url_vars
            .iter()
            .filter(|name| !verona_types::is_log_private_env_var(name))
            .filter_map(|&name| {
                let value = set(lookup(name))?;
                let parsed = value
                    .to_str()
                    .ok_or(InvalidEndpoint::Encoding)
                    .and_then(str::parse);
                Some((name.to_owned(), parsed))
            })
            .collect();
        Self {
            home,
            claude_config_dir: absolute(lookup(CLAUDE_CONFIG_DIR)),
            codex_home: absolute(lookup(CODEX_HOME)),
            shell: absolute(lookup(SHELL)),
            search_path,
            base_urls,
        }
    }

    /// The user's home directory, if it is known.
    #[must_use]
    pub fn home(&self) -> Option<&Path> {
        self.home.as_deref()
    }

    /// Claude Code's user configuration directory from [`CLAUDE_CONFIG_DIR`],
    /// if that is set to an absolute path.
    #[must_use]
    pub fn claude_config_dir(&self) -> Option<&Path> {
        self.claude_config_dir.as_deref()
    }

    /// Codex's user configuration directory from [`CODEX_HOME`], if that is
    /// set to an absolute path.
    #[must_use]
    pub fn codex_home(&self) -> Option<&Path> {
        self.codex_home.as_deref()
    }

    /// The user's shell from [`SHELL`], if that is set to an absolute path.
    /// Whether it exists, and whether it is a shell Verona can use, is for
    /// the execution environment to decide.
    #[must_use]
    pub fn shell(&self) -> Option<&Path> {
        self.shell.as_deref()
    }

    /// The absolute directories in [`PATH`], in order. Empty when `PATH` is
    /// unset or names no absolute directory.
    #[must_use]
    pub fn search_path(&self) -> &[PathBuf] {
        &self.search_path
    }

    /// The provider root in `name`, checked against the adapter's policy.
    /// Returns `None` for an unset, empty or unrequested variable.
    ///
    /// # Errors
    ///
    /// Returns [`BaseUrlError`] for invalid Unicode or an invalid API root.
    pub fn base_url<P: EndpointPolicy>(
        &self,
        name: &str,
    ) -> Result<Option<HttpEndpoint<P>>, BaseUrlError> {
        self.base_urls
            .get(name)
            .cloned()
            .map(|root| root.and_then(HttpEndpoint::for_policy))
            .transpose()
            .map_err(|source| match source {
                InvalidEndpoint::Encoding => BaseUrlError::Encoding(NotUnicode {
                    name: name.to_owned(),
                }),
                source => BaseUrlError::Invalid {
                    name: name.to_owned(),
                    source,
                },
            })
    }
}

/// The empty-means-unset rule.
fn set(value: Option<OsString>) -> Option<OsString> {
    value.filter(|value| !value.is_empty())
}

/// The absolute-path rule. An empty path is relative, so this applies the
/// empty-means-unset rule too.
fn absolute(value: Option<OsString>) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|path| path.is_absolute())
}

#[cfg(test)]
mod tests {
    use super::*;

    const URLS: &[&str] = &["EXAMPLE_BASE_URL", "OTHER_BASE_URL"];

    /// A temporary directory, whose path is absolute on this platform.
    fn absolute_root() -> tempfile::TempDir {
        tempfile::tempdir().expect("create temp dir")
    }

    #[test]
    fn disclosure_is_never_looked_up_as_a_base_url() {
        let neighbor = "VERONA_LOG_PRIVATE_OTHER";
        let alias = "verona_log_private";
        let malformed = format!("{}=alias", verona_types::LOG_PRIVATE_ENV_VAR);
        let vars = [
            verona_types::LOG_PRIVATE_ENV_VAR,
            alias,
            neighbor,
            &malformed,
        ];
        let snapshot = EnvSnapshot::from_lookup(
            None,
            |name| {
                assert_ne!(name, verona_types::LOG_PRIVATE_ENV_VAR);
                assert_ne!(name, malformed);
                if cfg!(windows) {
                    assert_ne!(name, alias);
                }
                vars.contains(&name)
                    .then(|| "https://fixture.example/v1".into())
            },
            &vars,
        );
        assert!(snapshot.base_url::<ApiRoot>(neighbor).unwrap().is_some());
        assert_eq!(
            snapshot.base_url::<ApiRoot>(alias).unwrap().is_none(),
            cfg!(windows)
        );
    }

    #[test]
    fn absolute_values_are_kept() {
        let root = absolute_root();
        let home = root.path().join("home");
        let claude = root.path().join("claude");
        let codex = root.path().join("codex");
        let shell = root.path().join("bin").join("zsh");
        let env = EnvSnapshot::from_pairs(
            [
                (HOME, home.as_os_str()),
                (CLAUDE_CONFIG_DIR, claude.as_os_str()),
                (CODEX_HOME, codex.as_os_str()),
                (SHELL, shell.as_os_str()),
                ("EXAMPLE_BASE_URL", OsStr::new("https://gateway.example/v1")),
            ],
            URLS,
        );
        assert_eq!(env.home(), Some(home.as_path()));
        assert_eq!(env.claude_config_dir(), Some(claude.as_path()));
        assert_eq!(env.codex_home(), Some(codex.as_path()));
        assert_eq!(env.shell(), Some(shell.as_path()));
        assert_eq!(
            env.base_url::<ApiRoot>("EXAMPLE_BASE_URL")
                .unwrap()
                .unwrap()
                .as_str(),
            "https://gateway.example/v1"
        );
        assert!(env.base_url::<ApiRoot>("OTHER_BASE_URL").unwrap().is_none());
    }

    #[test]
    fn a_rejected_override_does_not_keep_the_value_or_hide_other_providers() {
        use verona_types::{endpoint::TlsOrLoopback, error::ErrorChain};
        for invalid in ["https://user:private@host", "http://localhost?private"] {
            let env = EnvSnapshot::from_pairs(
                [
                    ("EXAMPLE_BASE_URL", invalid),
                    ("OTHER_BASE_URL", "http://gateway.example/v1"),
                ],
                URLS,
            );
            let error = env.base_url::<ApiRoot>("EXAMPLE_BASE_URL").unwrap_err();
            let diagnostic = format!("{env:?} {error:?} {}", ErrorChain::new(&error));
            assert!(!diagnostic.contains("private"), "{diagnostic}");
            assert!(error.to_string().contains("EXAMPLE_BASE_URL"));
            assert!(env.base_url::<ApiRoot>("OTHER_BASE_URL").unwrap().is_some());
            assert!(matches!(
                env.base_url::<TlsOrLoopback>("OTHER_BASE_URL"),
                Err(BaseUrlError::Invalid {
                    source: InvalidEndpoint::HttpsRequiredOffLoopback,
                    ..
                })
            ));
        }
    }

    #[test]
    fn empty_values_count_as_unset() {
        let env = EnvSnapshot::from_pairs(
            [
                HOME,
                CLAUDE_CONFIG_DIR,
                CODEX_HOME,
                SHELL,
                PATH,
                "EXAMPLE_BASE_URL",
            ]
            .map(|name| (name, "")),
            URLS,
        );
        assert_eq!(env, EnvSnapshot::default());
        assert!(
            env.base_url::<ApiRoot>("EXAMPLE_BASE_URL")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn relative_paths_are_ignored() {
        let env = EnvSnapshot::from_pairs(
            [
                (HOME, "relative/home"),
                (CLAUDE_CONFIG_DIR, ".claude"),
                (CODEX_HOME, "codex"),
                (SHELL, "zsh"),
                (PATH, "bin"),
            ],
            URLS,
        );
        assert_eq!(env, EnvSnapshot::default());
    }

    #[test]
    fn the_search_path_keeps_only_absolute_entries_in_order() {
        let root = absolute_root();
        let first = root.path().join("first");
        let second = root.path().join("second");
        let path = std::env::join_paths([
            first.clone(),
            PathBuf::new(),
            PathBuf::from("relative"),
            second.clone(),
        ])
        .expect("join");
        let env = EnvSnapshot::from_pairs([(PATH, path)], URLS);
        assert_eq!(env.search_path(), [first, second]);
    }

    #[test]
    fn only_the_named_base_url_variables_are_read() {
        let env = EnvSnapshot::from_pairs(
            [
                ("EXAMPLE_BASE_URL", "https://a.example"),
                ("UNNAMED_BASE_URL", "https://b.example"),
            ],
            URLS,
        );
        assert_eq!(
            env.base_url::<ApiRoot>("EXAMPLE_BASE_URL")
                .unwrap()
                .unwrap()
                .as_str(),
            "https://a.example/"
        );
        assert!(
            env.base_url::<ApiRoot>("UNNAMED_BASE_URL")
                .unwrap()
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_base_url_that_is_not_unicode_is_an_error() {
        use std::os::unix::ffi::OsStrExt;
        let env = EnvSnapshot::from_pairs(
            [(OsStr::new("EXAMPLE_BASE_URL"), OsStr::from_bytes(b"\xff"))],
            URLS,
        );
        let err = env
            .base_url::<ApiRoot>("EXAMPLE_BASE_URL")
            .expect_err("not Unicode");
        assert_eq!(err.to_string(), "EXAMPLE_BASE_URL must be UTF-8");
    }

    #[test]
    fn the_last_pair_for_a_name_wins() {
        let root = absolute_root();
        let first = root.path().join("first");
        let env = EnvSnapshot::from_pairs(
            [
                (CODEX_HOME, first.as_os_str()),
                (CODEX_HOME, OsStr::new("")),
            ],
            URLS,
        );
        assert_eq!(env.codex_home(), None);
    }

    /// Runs this test binary again with a known environment, so that `read`
    /// sees a real one without mutating this process's.
    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test reruns itself with the variables set in the child's environment"
    )]
    fn read_applies_the_same_rules_to_the_process_environment() {
        const CHILD: &str = "VERONA_ENV_SNAPSHOT_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let env = EnvSnapshot::read(URLS);
            assert_eq!(env.home(), Some(Path::new("/srv/verona-user")));
            assert_eq!(env.claude_config_dir(), Some(Path::new("/srv/claude")));
            assert_eq!(env.codex_home(), None);
            assert_eq!(env.shell(), Some(Path::new("/bin/sh")));
            assert_eq!(
                env.search_path(),
                [Path::new("/usr/bin"), Path::new("/bin")]
            );
            assert_eq!(
                env.base_url::<ApiRoot>("EXAMPLE_BASE_URL")
                    .unwrap()
                    .unwrap()
                    .as_str(),
                "http://127.0.0.1:1/"
            );
            assert!(env.base_url::<ApiRoot>("OTHER_BASE_URL").unwrap().is_none());
            return;
        }
        let exe = std::env::current_exe().expect("current exe");
        let output = std::process::Command::new(exe)
            .args([
                "--exact",
                "env_snapshot::tests::read_applies_the_same_rules_to_the_process_environment",
                "--test-threads=1",
            ])
            .env_clear()
            .env(CHILD, "1")
            .env(HOME, "/srv/verona-user")
            .env(CLAUDE_CONFIG_DIR, "/srv/claude")
            .env(CODEX_HOME, "relative/codex")
            .env(SHELL, "/bin/sh")
            .env(PATH, "/usr/bin::relative:/bin")
            .env("EXAMPLE_BASE_URL", "http://127.0.0.1:1")
            .env("OTHER_BASE_URL", "")
            .output()
            .expect("run child test");
        assert!(
            output.status.success(),
            "child test failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
