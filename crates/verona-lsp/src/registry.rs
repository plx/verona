//! Host language-server definitions, file detection and executable discovery (#182).

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;
use verona_config::{
    load::{Config, ConfigError},
    schema::LSP,
};

/// A server command and the file extensions handled by each LSP language ID.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Definition {
    /// Absolute executable path or program name on the host search path.
    pub command: PathBuf,
    /// Literal command arguments, with no shell expansion.
    #[serde(default)]
    pub args: Vec<String>,
    /// Language IDs mapped to extensions without a leading dot.
    pub languages: BTreeMap<String, Vec<String>>,
    /// JSON value returned to the server's configuration requests.
    #[serde(default)]
    pub settings: Value,
    /// Optional host installer, as a program followed by literal arguments.
    #[serde(default)]
    pub install: Vec<String>,
}

/// Leaves out `settings` and the arguments, which can hold a token.
impl fmt::Debug for Definition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Definition")
            .field("command", &self.command)
            .field("languages", &self.languages)
            .finish_non_exhaustive()
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Section {
    servers: BTreeMap<String, Definition>,
    diagnostics: crate::diagnostics::Settings,
    tools: bool,
}

impl Section {
    /// Reads `[lsp]`, or its defaults when no layer sets it.
    ///
    /// An error keeps the key, its source and what was expected there, but
    /// not the rejected value, which can hold a token. When a `-c` argument
    /// or a variable lacks a closing brace, that value is its whole text.
    fn read(config: &Config) -> Result<Self, ConfigError> {
        let section = config.section(&LSP).map_err(|error| {
            let mut error = error.without_override_value();
            if let ConfigError::Invalid { message, .. } = &mut error
                // These two messages name fields and quote no value.
                && !message.starts_with("missing field `")
                && !message.starts_with("unknown field `")
            {
                // Serde puts what it expected last, after the value. The
                // `toml` crate's "wanted ..." messages quote no value. Any
                // other message might, so none of it is kept.
                let expected = message.strip_prefix("wanted ").or_else(|| {
                    let (_, expected) = message.rsplit_once(", expected ")?;
                    Some(expected)
                });
                *message = match expected {
                    Some(expected) => format!("invalid value, expected {expected}"),
                    None => "invalid value".into(),
                };
            }
            error
        })?;
        Ok(section.unwrap_or_default())
    }
}

/// Invalid configuration, an unavailable program or a failed installation.
#[derive(Debug, Error)]
pub enum RegistryError {
    /// Loading the host configuration failed.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// A definition is empty, ambiguous or invalid.
    #[error("invalid language server definition: {0}")]
    Invalid(String),
    /// Failed to find the configured executable.
    #[error("language server executable not found: {}", .0.display())]
    Missing(PathBuf),
}

/// Validated definitions indexed by file extension, and the directories
/// searched for a server program named without a path.
#[derive(Clone, Debug)]
pub struct Registry {
    pub(crate) secret_env: verona_credentials::environment::SecretEnvironment,
    pub(crate) definitions: BTreeMap<String, Definition>,
    /// Where a program named without a path is looked up. Empty unless the
    /// host supplies it with [`Registry::with_search_path`].
    pub(crate) search_path: Vec<PathBuf>,
    pub(crate) diagnostics: crate::diagnostics::Settings,
    pub(crate) tools: bool,
    extensions: BTreeMap<String, (String, String)>,
}

impl Registry {
    /// Load built-ins and host definitions. An explicitly trusted checkout may
    /// also supply server definitions and `[lsp.diagnostics]`. Installation
    /// requires manager opt-in.
    ///
    /// # Errors
    /// Reports invalid host configuration or overlapping file extensions.
    pub fn from_config(config: &Config) -> Result<Self, RegistryError> {
        let host = config.host_settings()?;
        let credentials = host
            .get_section::<verona_credentials::resolve::CredentialsConfig>()?
            .unwrap_or_default();
        let execution = config.execution_settings()?;
        let custom = Section::read(&execution)?;
        let mut definitions = BTreeMap::new();
        for (server, languages) in [
            ("rust-analyzer", vec![("rust", vec!["rs"])]),
            (
                "clangd",
                vec![
                    ("c", vec!["c"]),
                    ("cpp", vec!["cc", "cpp", "cxx", "h", "hh", "hpp", "hxx"]),
                ],
            ),
        ] {
            definitions.insert(
                server.to_owned(),
                Definition {
                    command: server.into(),
                    args: Vec::new(),
                    settings: Value::Null,
                    install: Vec::new(),
                    languages: languages
                        .into_iter()
                        .map(|(lang, ext)| {
                            (lang.into(), ext.into_iter().map(str::to_owned).collect())
                        })
                        .collect(),
                },
            );
        }
        definitions.extend(custom.servers);
        let mut registry = Self::new(definitions)?;
        registry.tools = Section::read(&host)?.tools;
        registry.diagnostics = custom.diagnostics;
        registry.secret_env =
            verona_credentials::environment::SecretEnvironment::from_config(&credentials);
        Ok(registry)
    }

    /// Use the supplied definitions as the complete registry.
    ///
    /// # Errors
    /// Returns the invalid definition or conflicting extension.
    pub fn new(definitions: BTreeMap<String, Definition>) -> Result<Self, RegistryError> {
        let mut extensions = BTreeMap::new();
        for (name, def) in &definitions {
            if name.is_empty()
                || !program_path(&def.command)
                || def.languages.is_empty()
                || def
                    .install
                    .first()
                    .is_some_and(|s| !program_path(Path::new(s)))
            {
                return Err(RegistryError::Invalid(name.clone()));
            }
            for (language, suffixes) in &def.languages {
                if language.is_empty() || suffixes.is_empty() {
                    return Err(RegistryError::Invalid(format!(
                        "{name}: missing language or extensions"
                    )));
                }
                for ext in suffixes {
                    if ext.is_empty() || ext.contains(['.', '/', '\\']) {
                        return Err(RegistryError::Invalid(format!(
                            "{name}: invalid extension {ext}"
                        )));
                    }
                    if extensions
                        .insert(ext.to_ascii_lowercase(), (name.clone(), language.clone()))
                        .is_some()
                    {
                        return Err(RegistryError::Invalid(format!(
                            "{name}: ambiguous extension {ext}"
                        )));
                    }
                }
            }
        }
        Ok(Self {
            secret_env: verona_credentials::environment::SecretEnvironment::default(),
            definitions,
            search_path: Vec::new(),
            diagnostics: crate::diagnostics::Settings::default(),
            tools: false,
            extensions,
        })
    }

    /// Look up server programs and installers named without a path in
    /// `dirs`, in order: normally the host's `PATH`, which this crate does
    /// not read itself. Relative directories are skipped, so the project
    /// directory never supplies a binary. With no search path, only commands
    /// given as absolute paths are found.
    #[must_use]
    pub fn with_search_path(mut self, dirs: impl IntoIterator<Item = PathBuf>) -> Self {
        self.search_path = dirs.into_iter().collect();
        self
    }

    /// Diagnostic feedback after an edit, from `[lsp.diagnostics]` in the
    /// execution settings, so a trusted checkout can set it.
    #[must_use]
    pub fn diagnostics(&self) -> crate::diagnostics::Settings {
        self.diagnostics
    }

    /// Replace the settings for diagnostic feedback after an edit.
    #[must_use]
    pub fn with_diagnostics(mut self, diagnostics: crate::diagnostics::Settings) -> Self {
        self.diagnostics = diagnostics;
        self
    }

    /// Explicit host opt-in for the symbol query tool. Project server
    /// definitions cannot turn this on, even in a trusted checkout.
    #[must_use]
    pub fn tools(&self) -> bool {
        self.tools
    }

    /// Detect the server name and LSP language ID for a file.
    #[must_use]
    pub fn detect(&self, path: &Path) -> Option<(&str, &str)> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        self.extensions
            .get(&ext)
            .map(|(s, l)| (s.as_str(), l.as_str()))
    }
}

fn program_path(path: &Path) -> bool {
    path.is_absolute()
        || matches!(path.components().next(), Some(Component::Normal(_)))
            && path.components().count() == 1
}

/// Resolve a program against the absolute entries of the host's search path.
/// Explicit paths must also be absolute, keeping the project directory out of
/// binary discovery.
pub(crate) fn locate(program: &Path, search: &[PathBuf]) -> Option<PathBuf> {
    let candidates = if program.is_absolute() {
        vec![program.to_owned()]
    } else {
        search
            .iter()
            .filter(|p| p.is_absolute())
            .map(|p| p.join(program))
            .collect()
    };
    candidates.into_iter().find_map(|p| {
        if executable(&p) {
            return Some(p);
        }
        #[cfg(windows)]
        if p.extension().is_none() {
            let exe = p.with_extension("exe");
            if executable(&exe) {
                return Some(exe);
            }
        }
        None
    })
}

#[cfg(unix)]
fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}
#[cfg(not(unix))]
fn executable(path: &Path) -> bool {
    path.is_file()
}
