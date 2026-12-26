//! API key resolution from overrides, the environment, files and helpers.
//!
//! Owned by #54: Resolve API keys from environment and config.
//!
//! [`CredentialResolver`] finds the key for a provider by walking a fixed
//! chain and taking the first source that yields a non-blank value:
//!
//! 1. An explicit override set with [`CredentialResolver::set_override`],
//!    such as a key passed on the command line.
//! 2. Environment variables. Each provider has default names (see
//!    [`DEFAULT_ENV_VARS`]); a provider's [`ProviderCredentials::env`] list
//!    replaces them.
//! 3. The file named by [`ProviderCredentials::file`].
//! 4. The helper command named by [`ProviderCredentials::helper`], whose
//!    standard output is the key.
//! 5. The Verona credential store (OS keychain or headless Linux private file).
//! 6. A native OAuth grant, refreshed before expiry.
//!
//! A blank value (empty or only whitespace) counts as absent at every step,
//! so `ANTHROPIC_API_KEY=""` falls through to the next source. Values are
//! trimmed, so a trailing newline in a key file or helper output is dropped.
//! A source that is configured but fails, such as an unreadable file or a
//! helper that exits non-zero, stops the chain with an error rather than
//! falling through, so a misconfiguration is reported instead of hidden.
//!
//! Errors and [`KeySource`] values name where a key came from, never the key.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::hash::BuildHasher;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use secrecy::zeroize::Zeroize;
use serde::{Deserialize, Serialize};

use crate::keychain::{CredentialName, CredentialStore, StoreError};
use crate::oauth::OAuthError;
use verona_config::paths::{PathsError, StorageLayout, home_dir};
use verona_config::schema::{CREDENTIALS, Section, SectionSpec};
use verona_process::RunError;
use verona_types::secret::{ExposeSecret, Secret};
use verona_types::time::{Clock, SystemClock};
use verona_types::{EnvVarName, ProviderId, Secs};

/// Default environment variable names, by provider registration key.
///
/// A provider not listed here has no default and resolves from the
/// environment only if its [`ProviderCredentials::env`] list names a variable.
pub const DEFAULT_ENV_VARS: &[(&str, &[EnvVarName])] = &[
    ("anthropic", &[EnvVarName::from_static("ANTHROPIC_API_KEY")]),
    ("openai", &[EnvVarName::from_static("OPENAI_API_KEY")]),
    ("google", &[EnvVarName::from_static("GEMINI_API_KEY")]),
    (
        "openrouter",
        &[EnvVarName::from_static("OPENROUTER_API_KEY")],
    ),
    (
        "subq",
        &[
            EnvVarName::from_static("SUBQUADRATIC_API_TOKEN"),
            EnvVarName::from_static("SUBQ_API_KEY"),
        ],
    ),
];

/// How long a helper command may run before it is killed.
pub const DEFAULT_HELPER_TIMEOUT: Duration = Duration::from_secs(30);

/// Returns the default environment variable names for `provider`.
///
/// The result is empty for a provider with no default.
#[must_use]
pub fn default_env_vars(provider: &ProviderId) -> &'static [EnvVarName] {
    DEFAULT_ENV_VARS
        .iter()
        .find(|(id, _)| *id == provider.as_str())
        .map_or(&[], |(_, names)| names)
}

/// Credential settings for every provider, keyed by registration key.
///
/// In TOML each provider is a table:
///
/// ```toml
/// [anthropic]
/// env = ["WORK_ANTHROPIC_KEY"]
/// file = "~/.config/verona/anthropic.key"
///
/// [openrouter]
/// helper = ["op", "read", "op://Private/OpenRouter/credential"]
/// helper_timeout_secs = 60
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CredentialsConfig {
    /// Settings for each provider, keyed by registration key such as
    /// `anthropic`.
    pub providers: BTreeMap<ProviderId, ProviderCredentials>,
}

/// The host's `[credentials]` section.
impl Section for CredentialsConfig {
    const SPEC: &'static SectionSpec = &CREDENTIALS;
}

impl CredentialsConfig {
    /// Returns the settings for `provider`, if any are configured.
    #[must_use]
    pub fn provider(&self, provider: &ProviderId) -> Option<&ProviderCredentials> {
        self.providers.get(provider)
    }
}

/// Where to look for one provider's key, beyond the defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCredentials {
    /// Environment variables to check, in order. When set, replaces the
    /// provider's defaults from [`DEFAULT_ENV_VARS`]; an empty list turns
    /// environment lookup off for the provider. The resolver skips
    /// [`verona_types::LOG_PRIVATE_ENV_VAR`], which telemetry owns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<Vec<EnvVarName>>,

    /// A file whose contents are the key. A leading `~/` expands to the
    /// resolver's home directory (see [`CredentialResolver::new`]), and is
    /// left as written when there is none. A relative path resolves against
    /// the working directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,

    /// A command whose standard output is the key, as a program followed by
    /// its arguments. It runs directly, not through a shell, with no input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper: Option<Vec<String>>,

    /// Seconds the helper may run before it is killed, any whole number.
    /// Defaults to [`DEFAULT_HELPER_TIMEOUT`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub helper_timeout_secs: Option<Secs>,
}

impl ProviderCredentials {
    // Telemetry alone reads the disclosure request, even if a credential
    // alias names it. Preserve the distinction between no list and an
    // explicit list with no usable entries.
    pub(crate) fn env_aliases(&self) -> Option<impl Iterator<Item = &EnvVarName>> {
        self.env.as_ref().map(|names| {
            names
                .iter()
                .filter(|name| !verona_types::is_log_private_env_var(name))
        })
    }

    /// Returns the helper timeout, or the default when none is configured.
    #[must_use]
    pub fn helper_timeout(&self) -> Duration {
        self.helper_timeout_secs
            .map_or(DEFAULT_HELPER_TIMEOUT, Secs::duration)
    }
}

/// A source of environment variables.
///
/// [`ProcessEnv`] reads the real environment. Maps implement this trait so
/// tests and embedders can supply their own.
pub trait EnvSource {
    /// Returns the value of `name`, or `None` if it is unset or not valid
    /// Unicode.
    fn var(&self, name: &EnvVarName) -> Option<String>;
}

/// The process environment, excluding the reserved disclosure request.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessEnv;

impl EnvSource for ProcessEnv {
    #[expect(
        clippy::disallowed_methods,
        reason = "ProcessEnv is how verona-credentials reads the credential variables"
    )]
    fn var(&self, name: &EnvVarName) -> Option<String> {
        if verona_types::is_log_private_env_var(name) {
            return None;
        }
        std::env::var(name).ok()
    }
}

impl<S: BuildHasher> EnvSource for HashMap<String, String, S> {
    fn var(&self, name: &EnvVarName) -> Option<String> {
        self.get(name.as_str()).cloned()
    }
}

impl EnvSource for BTreeMap<String, String> {
    fn var(&self, name: &EnvVarName) -> Option<String> {
        self.get(name.as_str()).cloned()
    }
}

impl<T: EnvSource + ?Sized> EnvSource for &T {
    fn var(&self, name: &EnvVarName) -> Option<String> {
        (**self).var(name)
    }
}

/// Where a resolved key came from. Never holds the key itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    /// An explicit override.
    Override,
    /// The named environment variable.
    Env(EnvVarName),
    /// The file at this path, after `~` expansion.
    File(PathBuf),
    /// The helper command with this program name.
    Helper(String),
    /// The host-owned credential store.
    Stored,
    /// A refreshable OAuth bearer credential held in this native account.
    OAuth(crate::oauth::OAuthAccount),
}

impl fmt::Display for KeySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OAuth(_) => f.write_str("OAuth account"),
            Self::Stored => f.write_str("credential store"),
            Self::Override => f.write_str("explicit override"),
            Self::Env(name) => write!(f, "environment variable {name}"),
            Self::File(path) => write!(f, "file {}", path.display()),
            Self::Helper(program) => write!(f, "helper command `{program}`"),
        }
    }
}

/// A key and the source it came from.
///
/// `Debug` shows the source and a redacted key.
#[derive(Debug, Clone)]
pub struct ResolvedKey {
    /// The key.
    pub key: Secret,
    /// Where the key came from.
    pub source: KeySource,
}

/// Why a provider's key could not be resolved.
///
/// Messages name providers, variables, paths and programs, never a key.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    /// A stored OAuth grant could not be used or refreshed.
    #[error(transparent)]
    OAuth(#[from] OAuthError),
    /// The host-owned storage layout could not be resolved.
    #[error("cannot locate host credential storage")]
    Layout(#[from] PathsError),
    /// The configured credential store failed its privacy checks or was unavailable.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// No source yielded a non-blank key.
    #[error("{}", not_found_after(provider, .checked.iter().map(ToString::to_string)))]
    NotFound {
        /// The provider's registration key.
        provider: ProviderId,
        /// The sources checked, in order.
        checked: Vec<KeySource>,
    },

    /// The configured key file could not be read.
    #[error("cannot read key file {} for provider `{provider}`", .path.display())]
    ReadFile {
        /// The provider's registration key.
        provider: ProviderId,
        /// The file path, after `~` expansion.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },

    /// The helper command list is empty.
    #[error("helper command for provider `{provider}` is empty")]
    EmptyHelper {
        /// The provider's registration key.
        provider: ProviderId,
    },

    /// The helper command could not be started.
    #[error("cannot run helper `{program}` for provider `{provider}`")]
    HelperIo {
        /// The provider's registration key.
        provider: ProviderId,
        /// The helper's program name.
        program: String,
        /// The underlying error.
        #[source]
        source: io::Error,
    },

    /// The helper command started, but waiting for it, ending its process
    /// tree or reading from it failed.
    #[error("helper `{program}` for provider `{provider}` started, but running it failed")]
    HelperRun {
        /// The provider's registration key.
        provider: ProviderId,
        /// The helper's program name.
        program: String,
        /// The underlying error.
        #[source]
        source: io::Error,
    },

    /// The helper command exited unsuccessfully.
    #[error("helper `{program}` for provider `{provider}` failed: {status}")]
    HelperFailed {
        /// The provider's registration key.
        provider: ProviderId,
        /// The helper's program name.
        program: String,
        /// The exit status, as text.
        status: String,
    },

    /// The helper command ran past its timeout and was killed.
    #[error("helper `{program}` for provider `{provider}` timed out after {timeout:?}")]
    HelperTimeout {
        /// The provider's registration key.
        provider: ProviderId,
        /// The helper's program name.
        program: String,
        /// The timeout that expired.
        timeout: Duration,
    },

    /// The helper command printed output that is not UTF-8.
    #[error("helper `{program}` for provider `{provider}` printed non-UTF-8 output")]
    HelperOutput {
        /// The provider's registration key.
        provider: ProviderId,
        /// The helper's program name.
        program: String,
    },
}

impl CredentialError {
    /// The error for a reader outside of the host, such as a client of a
    /// server, without the paths that the whole error can hold (#1440). Of a
    /// cause it keeps only what cannot hold one, such as the kind of a
    /// system's error.
    #[must_use]
    pub fn without_paths(&self) -> String {
        match self {
            Self::Store(StoreError::Files(source))
            | Self::OAuth(OAuthError::Storage(StoreError::Files(source))) => {
                format!("{self}: {}", source.kind())
            }
            Self::Layout(source @ PathsError::NoHomeDir) => format!("{self}: {source}"),
            Self::OAuth(OAuthError::Transport(source)) => format!("{self}: {source}"),
            Self::OAuth(_) | Self::Layout(_) | Self::Store(_) | Self::EmptyHelper { .. } => {
                self.to_string()
            }
            Self::NotFound { provider, checked } => not_found_after(
                provider,
                checked.iter().map(|source| match source {
                    KeySource::File(_) => "key file".to_owned(),
                    KeySource::Helper(program) => {
                        KeySource::Helper(program_name(program)).to_string()
                    }
                    KeySource::Override
                    | KeySource::Env(_)
                    | KeySource::Stored
                    | KeySource::OAuth(_) => source.to_string(),
                }),
            ),
            Self::ReadFile {
                provider, source, ..
            } => format!(
                "cannot read the key file for provider `{provider}`: {}",
                source.kind()
            ),
            Self::HelperIo {
                provider,
                program,
                source,
            } => format!(
                "cannot run helper `{}` for provider `{provider}`: {}",
                program_name(program),
                source.kind()
            ),
            Self::HelperRun {
                provider,
                program,
                source,
            } => format!(
                "helper `{}` for provider `{provider}` started, but running it failed: {}",
                program_name(program),
                source.kind()
            ),
            Self::HelperFailed {
                provider,
                program,
                status,
            } => Self::HelperFailed {
                provider: provider.clone(),
                program: program_name(program),
                status: status.clone(),
            }
            .to_string(),
            Self::HelperTimeout {
                provider,
                program,
                timeout,
            } => Self::HelperTimeout {
                provider: provider.clone(),
                program: program_name(program),
                timeout: *timeout,
            }
            .to_string(),
            Self::HelperOutput { provider, program } => Self::HelperOutput {
                provider: provider.clone(),
                program: program_name(program),
            }
            .to_string(),
        }
    }
}

/// The name of `program` without its directory.
fn program_name(program: &str) -> String {
    Path::new(program).file_name().map_or_else(
        || "command".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn not_found_after(provider: &ProviderId, checked: impl Iterator<Item = String>) -> String {
    let mut checked = checked.collect::<Vec<_>>().join(", ");
    if checked.is_empty() {
        checked.push_str("no sources (none configured)");
    }
    format!("no credentials for provider `{provider}`; checked {checked}")
}

/// Answers whether a provider has usable credentials, without revealing them.
///
/// The roles resolver depends on this trait for availability, so tests can
/// stand in a fixed answer.
pub trait CredentialCheck {
    /// Returns `true` if a non-blank key resolves for `provider`.
    fn has_credentials(&self, provider: &ProviderId) -> bool;
}

/// Resolves provider API keys through the chain described in the
/// [module docs](self).
///
/// ```
/// use std::collections::BTreeMap;
/// use verona_credentials::resolve::{CredentialResolver, CredentialsConfig, KeySource};
/// use verona_types::EnvVarName;
///
/// let env = BTreeMap::from([("ANTHROPIC_API_KEY".to_owned(), "sk-ant".to_owned())]);
/// let resolver = CredentialResolver::with_env(CredentialsConfig::default(), env, None);
///
/// assert!(resolver.has_credentials(&"anthropic".into()));
/// assert!(!resolver.has_credentials(&"openai".into()));
/// let resolved = resolver.resolve(&"anthropic".into())?;
/// const NAME: EnvVarName = EnvVarName::from_static("ANTHROPIC_API_KEY");
/// assert_eq!(resolved.source, KeySource::Env(NAME));
/// # Ok::<(), verona_credentials::resolve::CredentialError>(())
/// ```
#[derive(Clone)]
pub struct CredentialResolver<E = ProcessEnv> {
    config: CredentialsConfig,
    env: E,
    home: Option<PathBuf>,
    store: StoreLookup,
    clock: Arc<dyn Clock>,
    overrides: BTreeMap<ProviderId, Secret>,
}

#[derive(Debug, Clone)]
enum StoreLookup {
    None,
    Process,
    Provided(CredentialStore),
}

/// Shows the configuration and which providers have overrides. The
/// environment source is omitted, because a map source holds plain values.
#[expect(
    clippy::missing_fields_in_debug,
    reason = "the clock is left out because it is not configuration"
)]
impl<E> fmt::Debug for CredentialResolver<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialResolver")
            .field("config", &self.config)
            .field("env", &format_args!("<omitted>"))
            .field("home", &self.home)
            .field("store", &self.store)
            .field(
                "overrides",
                &self
                    .overrides
                    .keys()
                    .map(ProviderId::as_str)
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl CredentialResolver<ProcessEnv> {
    /// Creates a resolver over the process environment, the host's credential
    /// store, and the home directory that [`verona_config::paths::home_dir`]
    /// resolves for `~` in key file paths.
    #[must_use]
    pub fn new(config: CredentialsConfig) -> Self {
        let mut resolver = Self::with_env(config, ProcessEnv, home_dir());
        resolver.store = StoreLookup::Process;
        resolver
    }
}

impl<E: EnvSource> CredentialResolver<E> {
    /// Creates an isolated resolver over a custom environment source.
    ///
    /// `home` is the directory a leading `~` in a key file path expands to;
    /// with `None`, such a path is used as written. The resolver never reads
    /// `HOME` from `env`. Use [`Self::with_store`] to attach a specific
    /// credential store.
    #[must_use]
    pub fn with_env(config: CredentialsConfig, env: E, home: Option<PathBuf>) -> Self {
        Self {
            config,
            env,
            home,
            store: StoreLookup::None,
            clock: Arc::new(SystemClock),
            overrides: BTreeMap::new(),
        }
    }

    /// Adds a specific host store as the final source in the resolver chain.
    #[must_use]
    pub fn with_store(mut self, store: CredentialStore) -> Self {
        self.store = StoreLookup::Provided(store);
        self
    }

    /// Decides whether an OAuth grant is fresh, and stamps refreshed grants,
    /// by the time `clock` reads instead of the system's. The account in a
    /// returned [`KeySource::OAuth`] keeps this clock
    /// ([`OAuthAccount::with_clock`](crate::oauth::OAuthAccount::with_clock)).
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Sets an explicit key for `provider`, which wins over every other
    /// source. A blank key is ignored at resolution time.
    pub fn set_override(&mut self, provider: impl Into<ProviderId>, key: Secret) {
        self.overrides.insert(provider.into(), key);
    }

    /// Builder form of [`CredentialResolver::set_override`].
    #[must_use]
    pub fn with_override(mut self, provider: impl Into<ProviderId>, key: Secret) -> Self {
        self.set_override(provider, key);
        self
    }

    /// Removes the override for `provider`, if any.
    pub fn clear_override(&mut self, provider: &ProviderId) {
        self.overrides.remove(provider);
    }

    /// Returns the credential configuration.
    #[must_use]
    pub fn config(&self) -> &CredentialsConfig {
        &self.config
    }

    /// Returns the environment variable names checked for `provider`, in
    /// order: the configured list if there is one, else the defaults.
    #[must_use]
    pub fn env_var_names(&self, provider: &ProviderId) -> Vec<EnvVarName> {
        match self
            .config
            .provider(provider)
            .and_then(ProviderCredentials::env_aliases)
        {
            Some(names) => names.cloned().collect(),
            None => default_env_vars(provider).to_vec(),
        }
    }

    /// Resolves the key for `provider`.
    ///
    /// This may read a file, run a helper command, or access the OS keychain.
    ///
    /// # Errors
    ///
    /// [`CredentialError::NotFound`] if no source yields a non-blank key, or
    /// another variant if a configured file or helper fails.
    pub fn resolve(&self, provider: &ProviderId) -> Result<ResolvedKey, CredentialError> {
        let mut checked = Vec::new();

        if let Some(key) = self.overrides.get(provider) {
            let value = key.expose_secret().trim();
            if !value.is_empty() {
                return Ok(ResolvedKey {
                    key: Secret::from(value),
                    source: KeySource::Override,
                });
            }
            checked.push(KeySource::Override);
        }

        for name in self.env_var_names(provider) {
            if let Some(key) = self.env.var(&name).and_then(non_blank) {
                return Ok(ResolvedKey {
                    key,
                    source: KeySource::Env(name),
                });
            }
            checked.push(KeySource::Env(name));
        }

        let settings = self.config.provider(provider);
        if let Some(file) = settings.and_then(|config| config.file.as_ref()) {
            let path = self.expand_home(file);
            let contents =
                std::fs::read_to_string(&path).map_err(|source| CredentialError::ReadFile {
                    provider: provider.clone(),
                    path: path.clone(),
                    source,
                })?;
            if let Some(key) = non_blank(contents) {
                return Ok(ResolvedKey {
                    key,
                    source: KeySource::File(path),
                });
            }
            checked.push(KeySource::File(path));
        }

        if let Some(settings) = settings
            && let Some(argv) = &settings.helper
        {
            let Some((program, args)) = argv.split_first() else {
                return Err(CredentialError::EmptyHelper {
                    provider: provider.clone(),
                });
            };
            let environment = crate::environment::SecretEnvironment::from_config(&self.config);
            let output = run_helper(
                provider,
                program,
                args,
                settings.helper_timeout(),
                &environment,
            )?;
            let source = KeySource::Helper(program.clone());
            if let Some(key) = non_blank(output) {
                return Ok(ResolvedKey { key, source });
            }
            checked.push(source);
        }

        // The store and OAuth steps look the provider up by its id as a
        // credential name. An id that is not a valid name, such as
        // `openai/compat`, can have nothing filed under it, so both steps
        // are skipped and the error lists only the sources checked so far.
        let Ok(name) = CredentialName::new(provider.as_str()) else {
            return Err(not_found(provider, checked));
        };
        let platform;
        let store = match &self.store {
            StoreLookup::None => return Err(not_found(provider, checked)),
            StoreLookup::Provided(store) => store,
            StoreLookup::Process => {
                platform = CredentialStore::new(&StorageLayout::from_env()?);
                &platform
            }
        };
        if let Some(key) = store.get(&name)?
            && !key.is_blank()
        {
            return Ok(ResolvedKey {
                key,
                source: KeySource::Stored,
            });
        }
        checked.push(KeySource::Stored);
        let account =
            crate::oauth::OAuthAccount::new(store, name).with_clock(Arc::clone(&self.clock));
        let token = account.access_token()?;
        let source = KeySource::OAuth(account);
        if let Some(key) = token {
            return Ok(ResolvedKey { key, source });
        }
        checked.push(source);
        Err(not_found(provider, checked))
    }

    /// Returns `true` if a non-blank key resolves for `provider`.
    ///
    /// The key is discarded. A configured source that fails counts as no
    /// credentials; call [`CredentialResolver::resolve`] to see why. Like
    /// `resolve`, this may read a file or run a helper command.
    #[must_use]
    #[expect(
        clippy::same_name_method,
        reason = "the CredentialCheck impl forwards here, so callers need not import the trait"
    )]
    pub fn has_credentials(&self, provider: &ProviderId) -> bool {
        self.resolve(provider).is_ok()
    }

    fn expand_home(&self, path: &Path) -> PathBuf {
        if let Ok(rest) = path.strip_prefix("~")
            && let Some(home) = &self.home
        {
            return home.join(rest);
        }
        path.to_path_buf()
    }
}

impl<E: EnvSource> CredentialCheck for CredentialResolver<E> {
    fn has_credentials(&self, provider: &ProviderId) -> bool {
        CredentialResolver::has_credentials(self, provider)
    }
}

fn not_found(provider: &ProviderId, checked: Vec<KeySource>) -> CredentialError {
    CredentialError::NotFound {
        provider: provider.clone(),
        checked,
    }
}

/// Trims `raw` and wraps it, or returns `None` if it is blank. `raw` is
/// zeroed before it is dropped.
///
/// The key is always a copy of its exact size. Wrapping `raw` itself would
/// give up its spare capacity, and an allocator that moves the bytes for that
/// leaves the old ones unwiped.
fn non_blank(mut raw: String) -> Option<Secret> {
    let trimmed = raw.trim();
    let key = (!trimmed.is_empty()).then(|| Secret::new(trimmed));
    raw.zeroize();
    key
}

/// Runs a helper and returns its standard output.
///
/// The helper runs in a process tree of its own (see [`verona_process::run`]):
/// when it exits or `timeout` passes, every process it started that is still
/// in the tree is killed.
#[expect(
    clippy::disallowed_methods,
    reason = "builds the helper's command for verona_process::run, which kills its process tree and enforces the timeout"
)]
fn run_helper(
    provider: &ProviderId,
    program: &str,
    args: &[String],
    timeout: Duration,
    environment: &crate::environment::SecretEnvironment,
) -> Result<String, CredentialError> {
    let mut cmd = Command::new(program);
    environment.scrub(&mut cmd);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let output = verona_process::run(cmd, Some(timeout))
        .map_err(|error| helper_error(provider, program, error))?;

    if !output.status.success() {
        #[expect(
            clippy::collection_is_never_read,
            reason = "wipes the helper's output, which can hold the key"
        )]
        let mut stdout = output.stdout;
        stdout.zeroize();
        return Err(CredentialError::HelperFailed {
            provider: provider.clone(),
            program: program.to_owned(),
            status: output.status.to_string(),
        });
    }

    String::from_utf8(output.stdout).map_err(|err| {
        #[expect(
            clippy::collection_is_never_read,
            reason = "wipes the helper's output, which can hold the key"
        )]
        let mut bytes = err.into_bytes();
        bytes.zeroize();
        CredentialError::HelperOutput {
            provider: provider.clone(),
            program: program.to_owned(),
        }
    })
}

/// Why `program` returned no output. Only a helper that did not start points
/// at its program.
fn helper_error(provider: &ProviderId, program: &str, error: RunError) -> CredentialError {
    let provider = provider.clone();
    let program = program.to_owned();
    match error {
        RunError::Spawn(source) => CredentialError::HelperIo {
            provider,
            program,
            source,
        },
        RunError::Io(source) => CredentialError::HelperRun {
            provider,
            program,
            source,
        },
        RunError::TimedOut {
            timeout,
            mut output,
        } => {
            output.stdout.zeroize();
            CredentialError::HelperTimeout {
                provider,
                program,
                timeout,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oauth::TransportFailure;
    use std::thread;
    use std::time::Instant;
    use verona_types::InvalidEnvVarName;

    type Env = BTreeMap<String, String>;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn config(provider: &str, settings: ProviderCredentials) -> CredentialsConfig {
        CredentialsConfig {
            providers: BTreeMap::from([(provider.into(), settings)]),
        }
    }

    /// A temporary file holding `contents`, removed on drop.
    fn temp_file(contents: &str) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().expect("create temp file");
        std::fs::write(file.path(), contents).expect("write temp file");
        file
    }

    fn sh(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    fn resolved(resolver: &CredentialResolver<Env>, provider: &str) -> (String, KeySource) {
        let r = resolver.resolve(&provider.into()).expect("resolves");
        (r.key.expose_secret().to_owned(), r.source)
    }

    #[test]
    fn a_key_never_takes_over_the_buffer_that_it_was_read_into() {
        for text in ["made-up-key", " made-up-key\n"] {
            let mut raw = String::with_capacity(256);
            raw.push_str(text);
            let address = raw.as_ptr();
            let key = non_blank(raw).expect("not blank");
            assert_eq!(key.expose_secret(), "made-up-key");
            // The copy is made while the buffer still exists, so the two can
            // only have one address if the key took the buffer over.
            assert_ne!(key.expose_secret().as_ptr(), address, "{text:?}");
        }
    }

    #[test]
    fn an_error_without_paths_still_says_which_source_failed() {
        const DIR: &str = "/home/ada";
        let io = || io::Error::new(io::ErrorKind::PermissionDenied, DIR);
        let provider = || ProviderId::from("acme");
        let program = || format!("{DIR}/get-key");
        let checked = vec![
            KeySource::Env(EnvVarName::from_static("ACME_KEY")),
            KeySource::File(DIR.into()),
            KeySource::Helper(program()),
            KeySource::Stored,
        ];
        for (error, expected) in [
            (
                not_found(&provider(), checked),
                "no credentials for provider `acme`; checked environment variable ACME_KEY, \
                 key file, helper command `get-key`, credential store",
            ),
            (
                CredentialError::ReadFile {
                    provider: provider(),
                    path: DIR.into(),
                    source: io(),
                },
                "cannot read the key file for provider `acme`: permission denied",
            ),
            (
                CredentialError::HelperIo {
                    provider: provider(),
                    program: program(),
                    source: io(),
                },
                "cannot run helper `get-key` for provider `acme`: permission denied",
            ),
            (
                CredentialError::HelperRun {
                    provider: provider(),
                    program: program(),
                    source: io(),
                },
                "helper `get-key` for provider `acme` started, but running it failed: \
                 permission denied",
            ),
            (
                CredentialError::HelperFailed {
                    provider: provider(),
                    program: program(),
                    status: "exit status: 1".into(),
                },
                "helper `get-key` for provider `acme` failed: exit status: 1",
            ),
            (
                CredentialError::HelperTimeout {
                    provider: provider(),
                    program: program(),
                    timeout: Duration::from_secs(3),
                },
                "helper `get-key` for provider `acme` timed out after 3s",
            ),
            (
                CredentialError::HelperOutput {
                    provider: provider(),
                    program: program(),
                },
                "helper `get-key` for provider `acme` printed non-UTF-8 output",
            ),
            (
                CredentialError::Store(io().into()),
                "cannot access private credential storage: permission denied",
            ),
            (
                CredentialError::OAuth(OAuthError::Storage(io().into())),
                "cannot access private credential storage: permission denied",
            ),
            (
                CredentialError::Layout(PathsError::RelativeHome("home/ada".into())),
                "cannot locate host credential storage",
            ),
        ] {
            let whole = verona_types::error::ErrorChain::new(&error).to_string();
            assert!(whole.contains("home/ada"), "nothing to hide: {whole}");
            assert_eq!(error.without_paths(), expected);
        }
        let empty = not_found(&provider(), vec![]);
        assert_eq!(empty.without_paths(), empty.to_string());
        let refused = OAuthError::Transport(TransportFailure::Refused);
        assert_eq!(
            CredentialError::OAuth(refused).without_paths(),
            "the request to the OAuth endpoint failed: connection refused"
        );
    }

    #[test]
    fn default_env_var_names() {
        for (provider, names) in [
            ("anthropic", &["ANTHROPIC_API_KEY"][..]),
            ("openai", &["OPENAI_API_KEY"]),
            ("google", &["GEMINI_API_KEY"]),
            ("openrouter", &["OPENROUTER_API_KEY"]),
            ("subq", &["SUBQUADRATIC_API_TOKEN", "SUBQ_API_KEY"]),
            ("unknown", &[]),
        ] {
            let defaults = default_env_vars(&provider.into());
            let defaults: Vec<_> = defaults.iter().map(EnvVarName::as_str).collect();
            assert_eq!(defaults, names, "{provider}");
        }
    }

    #[test]
    fn resolves_default_env_vars() {
        let resolver = CredentialResolver::with_env(
            CredentialsConfig::default(),
            env(&[
                ("ANTHROPIC_API_KEY", "a"),
                ("OPENAI_API_KEY", "o"),
                ("GEMINI_API_KEY", "g"),
                ("OPENROUTER_API_KEY", "r"),
                ("SUBQUADRATIC_API_TOKEN", "q"),
                ("SUBQ_API_KEY", "fallback"),
            ]),
            None,
        );
        for (provider, value, var) in [
            ("anthropic", "a", "ANTHROPIC_API_KEY"),
            ("openai", "o", "OPENAI_API_KEY"),
            ("google", "g", "GEMINI_API_KEY"),
            ("openrouter", "r", "OPENROUTER_API_KEY"),
            ("subq", "q", "SUBQUADRATIC_API_TOKEN"),
        ] {
            assert_eq!(
                resolved(&resolver, provider),
                (
                    value.to_owned(),
                    KeySource::Env(EnvVarName::from_static(var))
                )
            );
        }
    }

    #[test]
    fn override_beats_env_file_and_helper() {
        let file = temp_file("from-file");
        let settings = ProviderCredentials {
            file: Some(file.path().to_path_buf()),
            helper: Some(sh("echo from-helper")),
            ..ProviderCredentials::default()
        };
        let resolver = CredentialResolver::with_env(
            config("anthropic", settings),
            env(&[("ANTHROPIC_API_KEY", "from-env")]),
            None,
        )
        .with_override("anthropic", Secret::new("from-override"));
        assert_eq!(
            resolved(&resolver, "anthropic"),
            ("from-override".to_owned(), KeySource::Override)
        );
    }

    #[test]
    fn env_beats_file_and_helper() {
        let file = temp_file("from-file");
        let settings = ProviderCredentials {
            file: Some(file.path().to_path_buf()),
            helper: Some(sh("echo from-helper")),
            ..ProviderCredentials::default()
        };
        let resolver = CredentialResolver::with_env(
            config("anthropic", settings),
            env(&[("ANTHROPIC_API_KEY", "from-env")]),
            None,
        );
        assert_eq!(
            resolved(&resolver, "anthropic"),
            (
                "from-env".to_owned(),
                KeySource::Env(EnvVarName::from_static("ANTHROPIC_API_KEY"))
            )
        );
    }

    #[test]
    fn file_beats_helper() {
        let file = temp_file("from-file\n");
        let settings = ProviderCredentials {
            file: Some(file.path().to_path_buf()),
            helper: Some(sh("echo from-helper")),
            ..ProviderCredentials::default()
        };
        let resolver = CredentialResolver::with_env(config("anthropic", settings), env(&[]), None);
        assert_eq!(
            resolved(&resolver, "anthropic"),
            (
                "from-file".to_owned(),
                KeySource::File(file.path().to_path_buf())
            )
        );
    }

    #[test]
    fn helper_is_last() {
        let settings = ProviderCredentials {
            helper: Some(sh("printf 'from-helper\\n'")),
            ..ProviderCredentials::default()
        };
        let resolver = CredentialResolver::with_env(config("anthropic", settings), env(&[]), None);
        assert_eq!(
            resolved(&resolver, "anthropic"),
            ("from-helper".to_owned(), KeySource::Helper("sh".into()))
        );
    }

    #[test]
    fn blank_sources_fall_through() {
        let file = temp_file("  \n");
        let settings = ProviderCredentials {
            file: Some(file.path().to_path_buf()),
            helper: Some(sh("echo from-helper")),
            ..ProviderCredentials::default()
        };
        let resolver = CredentialResolver::with_env(
            config("anthropic", settings),
            env(&[("ANTHROPIC_API_KEY", "")]),
            None,
        )
        .with_override("anthropic", Secret::new(" "));
        assert_eq!(
            resolved(&resolver, "anthropic"),
            ("from-helper".to_owned(), KeySource::Helper("sh".into()))
        );
    }

    #[test]
    fn configured_env_list_replaces_defaults_in_order() {
        let settings = ProviderCredentials {
            env: Some(vec![
                EnvVarName::from_static("FIRST_KEY"),
                EnvVarName::from_static(verona_types::LOG_PRIVATE_ENV_VAR),
                EnvVarName::from_static("SECOND_KEY"),
            ]),
            ..ProviderCredentials::default()
        };
        let resolver = CredentialResolver::with_env(
            config("anthropic", settings),
            env(&[
                ("ANTHROPIC_API_KEY", "default"),
                (verona_types::LOG_PRIVATE_ENV_VAR, "1"),
                ("SECOND_KEY", "second"),
            ]),
            None,
        );
        assert_eq!(
            resolver.env_var_names(&"anthropic".into()),
            ["FIRST_KEY", "SECOND_KEY"].map(EnvVarName::from_static)
        );
        assert_eq!(
            resolved(&resolver, "anthropic"),
            (
                "second".to_owned(),
                KeySource::Env(EnvVarName::from_static("SECOND_KEY"))
            )
        );
    }

    #[test]
    fn disclosure_aliases_follow_the_hosts_environment_rules() {
        let alias = "verona_log_private";
        let neighbor = "VERONA_LOG_PRIVATE_OTHER";
        let settings = ProviderCredentials {
            env: Some([alias, neighbor].map(EnvVarName::from_static).to_vec()),
            ..ProviderCredentials::default()
        };
        let resolver = CredentialResolver::with_env(
            config("anthropic", settings),
            env(&[(alias, "case-fixture"), (neighbor, "other-fixture")]),
            None,
        );
        let expected = if cfg!(windows) { neighbor } else { alias };
        assert_eq!(
            resolved(&resolver, "anthropic").1,
            KeySource::Env(EnvVarName::from_static(expected))
        );
    }

    #[test]
    fn empty_or_reserved_only_env_list_disables_env_lookup() {
        for names in [
            Vec::new(),
            vec![EnvVarName::from_static(verona_types::LOG_PRIVATE_ENV_VAR)],
        ] {
            let settings = ProviderCredentials {
                env: Some(names),
                ..ProviderCredentials::default()
            };
            let resolver = CredentialResolver::with_env(
                config("anthropic", settings),
                env(&[
                    ("ANTHROPIC_API_KEY", "default"),
                    (verona_types::LOG_PRIVATE_ENV_VAR, "1"),
                ]),
                None,
            );
            assert!(!resolver.has_credentials(&"anthropic".into()));
        }
    }

    #[test]
    fn values_are_trimmed() {
        let resolver = CredentialResolver::with_env(
            CredentialsConfig::default(),
            env(&[("OPENAI_API_KEY", "  sk-openai \n")]),
            None,
        )
        .with_override("anthropic", Secret::new(" sk-ant\n"));
        assert_eq!(resolved(&resolver, "openai").0, "sk-openai");
        assert_eq!(resolved(&resolver, "anthropic").0, "sk-ant");
    }

    #[test]
    fn has_credentials_present_absent_and_empty() {
        let resolver = CredentialResolver::with_env(
            CredentialsConfig::default(),
            env(&[
                ("ANTHROPIC_API_KEY", "sk-ant"),
                ("OPENAI_API_KEY", ""),
                ("OPENROUTER_API_KEY", " \t\n"),
            ]),
            None,
        );
        assert!(resolver.has_credentials(&"anthropic".into()));
        assert!(!resolver.has_credentials(&"openai".into()));
        assert!(!resolver.has_credentials(&"openrouter".into()));
        assert!(!resolver.has_credentials(&"no-such-provider".into()));

        let check: &dyn CredentialCheck = &resolver;
        assert!(check.has_credentials(&"anthropic".into()));
        assert!(!check.has_credentials(&"openai".into()));
    }

    #[test]
    fn has_credentials_with_override_and_clear() {
        let mut resolver =
            CredentialResolver::with_env(CredentialsConfig::default(), env(&[]), None);
        assert!(!resolver.has_credentials(&"anthropic".into()));
        resolver.set_override("anthropic", Secret::new("k"));
        assert!(resolver.has_credentials(&"anthropic".into()));
        resolver.set_override("anthropic", Secret::new(""));
        assert!(!resolver.has_credentials(&"anthropic".into()));
        resolver.set_override("anthropic", Secret::new("k"));
        resolver.clear_override(&"anthropic".into());
        assert!(!resolver.has_credentials(&"anthropic".into()));
    }

    #[test]
    fn not_found_lists_sources_without_values() {
        let file = temp_file("");
        let settings = ProviderCredentials {
            file: Some(file.path().to_path_buf()),
            ..ProviderCredentials::default()
        };
        let resolver = CredentialResolver::with_env(
            config("anthropic", settings),
            env(&[("ANTHROPIC_API_KEY", " ")]),
            None,
        );
        let err = resolver
            .resolve(&"anthropic".into())
            .expect_err("blank everywhere");
        let CredentialError::NotFound { provider, checked } = &err else {
            panic!("unexpected error: {err}");
        };
        assert_eq!(provider.as_str(), "anthropic");
        assert_eq!(
            checked,
            &[
                KeySource::Env(EnvVarName::from_static("ANTHROPIC_API_KEY")),
                KeySource::File(file.path().to_path_buf())
            ]
        );
        let message = err.to_string();
        assert!(message.contains("environment variable ANTHROPIC_API_KEY"));

        let none = CredentialResolver::with_env(CredentialsConfig::default(), env(&[]), None);
        assert_eq!(
            none.resolve(&"custom".into())
                .expect_err("nothing")
                .to_string(),
            "no credentials for provider `custom`; checked no sources (none configured)"
        );
    }

    #[test]
    fn missing_file_is_an_error() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let settings = ProviderCredentials {
            file: Some(dir.path().join("does-not-exist.key")),
            helper: Some(sh("echo from-helper")),
            ..ProviderCredentials::default()
        };
        let resolver = CredentialResolver::with_env(config("anthropic", settings), env(&[]), None);
        assert!(matches!(
            resolver.resolve(&"anthropic".into()),
            Err(CredentialError::ReadFile { .. })
        ));
        assert!(!resolver.has_credentials(&"anthropic".into()));
    }

    #[test]
    fn file_path_expands_home() {
        let file = temp_file("from-home");
        let dir = file.path().parent().expect("parent");
        let name = file
            .path()
            .file_name()
            .expect("name")
            .to_str()
            .expect("utf8");
        let settings = ProviderCredentials {
            file: Some(PathBuf::from(format!("~/{name}"))),
            ..ProviderCredentials::default()
        };
        // The explicit home wins; `HOME` in the environment source is not
        // consulted.
        let resolver = CredentialResolver::with_env(
            config("anthropic", settings.clone()),
            env(&[("HOME", "/nonexistent-home")]),
            Some(dir.to_path_buf()),
        );
        assert_eq!(
            resolved(&resolver, "anthropic"),
            (
                "from-home".to_owned(),
                KeySource::File(file.path().to_path_buf())
            )
        );
        // Without a home, `~` stays as written and is not taken from `HOME`.
        let resolver = CredentialResolver::with_env(
            config("anthropic", settings),
            env(&[("HOME", dir.to_str().expect("utf8"))]),
            None,
        );
        assert!(matches!(
            resolver.resolve(&"anthropic".into()),
            Err(CredentialError::ReadFile { path, .. }) if path == Path::new("~").join(name)
        ));
    }

    #[test]
    fn helper_failure_is_an_error_without_output() {
        let settings = ProviderCredentials {
            helper: Some(sh("echo leaked-secret; exit 3")),
            ..ProviderCredentials::default()
        };
        let resolver = CredentialResolver::with_env(config("anthropic", settings), env(&[]), None);
        let err = resolver
            .resolve(&"anthropic".into())
            .expect_err("helper fails");
        assert!(matches!(err, CredentialError::HelperFailed { .. }), "{err}");
        assert!(!err.to_string().contains("leaked-secret"));
        assert!(!format!("{err:?}").contains("leaked-secret"));
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test checks that the helper was killed long before it would exit"
    )]
    fn helper_timeout_kills_the_helper() {
        let settings = ProviderCredentials {
            helper: Some(sh("sleep 5")),
            helper_timeout_secs: Some(Secs::new(0).unwrap()),
            ..ProviderCredentials::default()
        };
        let resolver = CredentialResolver::with_env(config("anthropic", settings), env(&[]), None);
        let started = Instant::now();
        let err = resolver
            .resolve(&"anthropic".into())
            .expect_err("times out");
        assert!(
            matches!(err, CredentialError::HelperTimeout { .. }),
            "{err}"
        );
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn helper_timeout_kills_descendants() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let marker = dir.path().join("grandchild");
        // The helper times out after one second, well after it has started
        // the grandchild, so the kill reaches a settled process group.
        let script = format!("(sleep 2; touch '{}') & wait", marker.display());
        let settings = ProviderCredentials {
            helper: Some(sh(&script)),
            helper_timeout_secs: Some(Secs::new(1).unwrap()),
            ..ProviderCredentials::default()
        };
        let resolver = CredentialResolver::with_env(config("anthropic", settings), env(&[]), None);
        assert!(matches!(
            resolver.resolve(&"anthropic".into()),
            Err(CredentialError::HelperTimeout { .. })
        ));
        thread::sleep(Duration::from_millis(2000));
        assert!(!marker.exists(), "grandchild outlived the timeout");
    }

    /// Whether `pid` has exited. A zombie counts: it has exited, but whoever
    /// adopted it has not reaped it yet.
    #[expect(
        clippy::disallowed_methods,
        reason = "the test reads a process's state with ps, which exits on its own"
    )]
    fn exited(pid: &str) -> bool {
        let state = Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .expect("run ps");
        let state = String::from_utf8_lossy(&state.stdout);
        state.trim().is_empty() || state.trim_start().starts_with('Z')
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test checks that the helper timed out and its grandchild exited in real time"
    )]
    fn helper_timeout_leaves_no_grandchild_running() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let pid_file = dir.path().join("grandchild");
        // The grandchild records its process ID and outlives the timeout by
        // far, and the helper itself sleeps past the timeout too.
        let script = format!(
            r#"sh -c 'echo $$ > "{}.tmp"; mv "{}.tmp" "{}"; exec sleep 30' & sleep 30"#,
            pid_file.display(),
            pid_file.display(),
            pid_file.display(),
        );
        let settings = ProviderCredentials {
            helper: Some(sh(&script)),
            helper_timeout_secs: Some(Secs::new(1).unwrap()),
            ..ProviderCredentials::default()
        };
        let resolver = CredentialResolver::with_env(config("anthropic", settings), env(&[]), None);
        let started = Instant::now();
        let err = resolver
            .resolve(&"anthropic".into())
            .expect_err("times out");
        assert!(
            matches!(err, CredentialError::HelperTimeout { .. }),
            "{err}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));

        let pid = std::fs::read_to_string(&pid_file).expect("the grandchild started");
        let pid = pid.trim();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !exited(pid) {
            assert!(
                Instant::now() < deadline,
                "grandchild {pid} outlived the timeout"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn helper_errors() {
        let empty = ProviderCredentials {
            helper: Some(Vec::new()),
            ..ProviderCredentials::default()
        };
        let resolver = CredentialResolver::with_env(config("anthropic", empty), env(&[]), None);
        assert!(matches!(
            resolver.resolve(&"anthropic".into()),
            Err(CredentialError::EmptyHelper { .. })
        ));

        let missing = ProviderCredentials {
            helper: Some(vec!["verona-no-such-helper-program".into()]),
            ..ProviderCredentials::default()
        };
        let resolver = CredentialResolver::with_env(config("anthropic", missing), env(&[]), None);
        assert!(matches!(
            resolver.resolve(&"anthropic".into()),
            Err(CredentialError::HelperIo { .. })
        ));
    }

    #[test]
    fn a_helper_that_fails_after_its_start_is_not_reported_as_one_that_cannot_run() {
        // A real process gives this error only if a system call fails, so
        // the test builds the error itself.
        let error = RunError::Io(io::Error::other("cannot kill it"));
        let error = helper_error(&"acme".into(), "get-key", error);
        assert_eq!(
            verona_types::error::ErrorChain::new(&error).to_string(),
            "helper `get-key` for provider `acme` started, but running it failed: cannot kill it"
        );
    }

    #[test]
    fn resolved_key_debug_is_redacted() {
        let resolver = CredentialResolver::with_env(
            CredentialsConfig::default(),
            env(&[("ANTHROPIC_API_KEY", "sk-ant-visible")]),
            None,
        )
        .with_override("openai", Secret::new("sk-openai-visible"));
        let key = resolver.resolve(&"anthropic".into()).expect("resolves");
        let debug = format!("{key:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("sk-ant-visible"));
        let resolver_debug = format!("{resolver:?}");
        assert!(!resolver_debug.contains("sk-openai-visible"));
        assert!(!resolver_debug.contains("sk-ant-visible"));
        assert!(resolver_debug.contains("overrides: [\"openai\"]"));
        assert_eq!(
            resolver_debug,
            concat!(
                "CredentialResolver { config: CredentialsConfig { providers: {} }, ",
                "env: <omitted>, home: None, store: None, overrides: [\"openai\"] }"
            )
        );
    }

    #[test]
    fn config_from_toml() {
        let config: CredentialsConfig = toml::from_str(
            r#"
            [anthropic]
            env = ["WORK_KEY"]
            file = "~/.config/verona/anthropic.key"

            [openrouter]
            helper = ["op", "read", "op://vault/item"]
            helper_timeout_secs = 60
            "#,
        )
        .expect("parses");
        let anthropic = config.provider(&"anthropic".into()).expect("anthropic");
        assert_eq!(
            anthropic.env.as_deref(),
            Some(&[EnvVarName::from_static("WORK_KEY")][..])
        );
        assert_eq!(
            anthropic.file.as_deref(),
            Some(Path::new("~/.config/verona/anthropic.key"))
        );
        assert_eq!(anthropic.helper_timeout(), DEFAULT_HELPER_TIMEOUT);
        let openrouter = config.provider(&"openrouter".into()).expect("openrouter");
        assert_eq!(openrouter.helper_timeout(), Duration::from_secs(60));
        let text = toml::to_string(&config).unwrap();
        assert!(text.contains("helper_timeout_secs = 60\n"), "{text}");
        for invalid in ["-1", "1.5", "\"60\""] {
            let text = format!("[openrouter]\nhelper_timeout_secs = {invalid}\n");
            let error = toml::from_str::<CredentialsConfig>(&text).unwrap_err();
            assert!(
                error
                    .message()
                    .contains("expected a whole number of seconds"),
                "{error}"
            );
        }

        assert!(toml::from_str::<CredentialsConfig>("[anthropic]\nkey = \"x\"\n").is_err());
    }

    #[test]
    fn an_invalid_variable_name_rejects_the_settings() {
        for (name, rule) in [
            ("", InvalidEnvVarName::Empty),
            ("BAD=NAME", InvalidEnvVarName::EqualsSign),
            (r"BAD\u0000NAME", InvalidEnvVarName::Nul),
        ] {
            let text = format!("[lab]\nenv = [\"LAB_API_KEY\", \"{name}\"]\n");
            let error = toml::from_str::<CredentialsConfig>(&text).unwrap_err();
            assert_eq!(error.message(), rule.to_string());
        }
        let text = "[lab]\nenv = [\"LAB_API_KEY\", \"MY.VAR\"]\n";
        let config: CredentialsConfig = toml::from_str(text).expect("valid names");
        assert_eq!(toml::to_string(&config).unwrap(), text);
    }
}
