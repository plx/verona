//! Loading and merging configuration layers, with provenance. Owned by #68
//! (Layered configuration loader).
//!
//! # Layers
//!
//! From lowest to highest precedence (see [`Layer`]):
//!
//! 1. built-in defaults,
//! 2. the user file,
//! 3. the project file, `.verona/config.toml`,
//! 4. the personal file, the person's own settings for this project, kept
//!    outside it and shared by all its worktrees (see [`crate::personal`]),
//! 5. the local file, `.verona/config.local.toml`, for one checkout,
//! 6. `VERONA_*` environment variables, without the reserved names and the
//!    provider keys (see [`crate::layer`]),
//! 7. command-line overrides.
//!
//! A missing file is an absent layer, not an error.
//!
//! # Merge rules
//!
//! Layers are merged in order onto an empty table:
//!
//! - When both sides hold a table, the tables merge key by key, recursively.
//! - Anything else replaces: a higher layer's scalar, array or table
//!   replaces the lower value whole. Arrays are not concatenated, and a table
//!   replaces a scalar (and the other way round) without error.
//!
//! # Provenance
//!
//! Every leaf of the merged configuration (a scalar, an array, or an empty
//! table) has a [`Provenance`]: the [`Source`] that set it, with its file and
//! line, and the sources it overrode. Tables have no provenance of their
//! own; [`Config::provenance_under`] lists their leaves.
//!
//! # Validation
//!
//! Loading fails with the file and line on invalid TOML, and when a known
//! section is not a table. Unknown top-level keys only warn
//! ([`Config::warnings`]) and stay in [`Config::values`]. So do unknown keys
//! in the tables that [`SectionSpec::known_keys`] lists, and so does a
//! [host-only](crate::schema::SectionScope::HostOnly) section set in the
//! project or checkout-local file, which its owner ignores there because it
//! reads [`Config::host_settings`]. A section's contents are checked when its
//! owner reads it with [`Config::section`] or [`Config::get_section`], whose
//! errors also name the file and line of the offending key.
//!
//! Per the spec, the session receives configuration as recorded events; this
//! module only loads and merges. [`Config::layers`] keeps each layer's own
//! values for recording.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use toml::de::ValueDeserializer;
use toml::{Table, Value};
use verona_types::{ConfigRoot, escape::Escaped};

use crate::layer::{
    ENV_PREFIX, KeyPath, Layer, LayerData, Location, Origin, Override, Source, env_pair,
    key_at_offset, key_starts_at,
};
use crate::schema::{CREDENTIALS, FREE_FORM, Schema, Section, SectionSpec, TopLevel};

/// Selects the named profile when neither the loader nor a flag selected one.
pub const PROFILE_ENV: &str = "VERONA_PROFILE";

/// The directory under a project root that holds Verona's project files.
pub const PROJECT_DIR: &str = ".verona";

/// The project configuration file's name, inside [`PROJECT_DIR`].
pub const PROJECT_FILE: &str = "config.toml";

/// The local configuration file's name, inside [`PROJECT_DIR`].
pub const LOCAL_FILE: &str = "config.local.toml";

/// The project file for a project root: `<root>/.verona/config.toml`.
#[must_use]
pub fn project_file(root: &Path) -> PathBuf {
    root.join(PROJECT_DIR).join(PROJECT_FILE)
}

/// The local file for a project root: `<root>/.verona/config.local.toml`.
#[must_use]
pub fn local_file(root: &Path) -> PathBuf {
    root.join(PROJECT_DIR).join(LOCAL_FILE)
}

/// Whether `layer` is one that [`Config::host_settings`] keeps: every layer
/// but the project file and the checkout-local file.
pub(crate) fn is_host_layer(layer: Layer) -> bool {
    !matches!(layer, Layer::Project | Layer::Local)
}

/// The variables that the host's layers name as provider keys, in the `env`
/// list of a `credentials.<provider>` table.
///
/// The project and checkout-local files do not count. `credentials` is
/// host-only, and a repository that could name any variable here could
/// switch off one of the user's settings. A list that a higher layer
/// replaces, or in a profile that is not selected, does count: its variable
/// holds a key all the same. So does a single string, which the section's
/// owner rejects.
fn provider_key_vars<'a>(layers: impl Iterator<Item = &'a LayerData>) -> BTreeSet<&'a str> {
    layers
        .filter(|layer| is_host_layer(layer.layer()))
        .map(LayerData::values)
        .flat_map(|values| {
            let profiles = values.get("profiles").and_then(Value::as_table);
            let profiles = profiles.into_iter().flat_map(Table::values);
            profiles.filter_map(Value::as_table).chain([values])
        })
        .filter_map(|values| values.get(CREDENTIALS.name).and_then(Value::as_table))
        .flat_map(Table::values)
        .filter_map(|provider| provider.get("env"))
        .flat_map(|names| match names {
            Value::Array(names) => names.as_slice(),
            name => std::slice::from_ref(name),
        })
        .filter_map(Value::as_str)
        .collect()
}

/// Why configuration could not be loaded or read.
///
/// The messages escape control characters and direction overrides in text
/// that comes from a file, a variable or an argument. The fields keep it as
/// it was written, except that a deserializer's `message` is already escaped
/// when the key or value at fault holds a line break.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// A file exists but could not be read.
    #[error("could not read {}", Escaped::line(path.display()))]
    Io {
        /// The layer that the file holds.
        layer: Layer,
        /// The file.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// A file is not valid TOML.
    #[error("{}:{location}: {}", Escaped::line(path.display()), Escaped::block(message))]
    Parse {
        /// The layer that the file holds.
        layer: Layer,
        /// The file.
        path: PathBuf,
        /// Where the parser stopped.
        location: Location,
        /// The parser's message.
        message: String,
    },
    /// A command-line override is malformed.
    #[error(
        "invalid override `{}`: {}",
        Escaped::line(text),
        Escaped::block(message)
    )]
    InvalidOverride {
        /// The override as given.
        text: String,
        /// What is wrong with it.
        message: String,
    },
    /// Text that should be a dotted key is not one.
    #[error("invalid key `{}`: {}", Escaped::line(text), Escaped::block(message))]
    InvalidKey {
        /// The text.
        text: String,
        /// What is wrong with it.
        message: String,
    },
    /// A value has the wrong shape for its key.
    #[error(
        "{}key `{key}`: {}",
        at.as_ref().map_or_default(|at| format!("{at}: ")),
        Escaped::block(message)
    )]
    Invalid {
        /// The key whose value is wrong.
        key: KeyPath,
        /// Where the value was set, when it is known.
        at: Option<Source>,
        /// What is wrong with it. Boxed, so that the error does not grow past
        /// the size that Clippy allows in a `Result`.
        message: Box<str>,
        /// Whether `message` can quote the value, as a deserializer's own
        /// message does. [`ConfigError::without_paths`] then leaves the
        /// value out.
        quotes_value: bool,
    },
}

impl ConfigError {
    /// The message for a reader outside of the host, such as a client of a
    /// server. It says which kind of file is wrong, and where in it, without
    /// the file's path. It names the key and has no value and no `-c` argument.
    #[must_use]
    pub fn without_paths(&self) -> String {
        match self {
            Self::Io { layer, .. } => format!("could not read {}", file_of(*layer, None)),
            Self::Parse {
                layer,
                location,
                message,
                ..
            } => format!(
                "{}: {}",
                file_of(*layer, Some(*location)),
                Escaped::block(message)
            ),
            Self::InvalidOverride { .. } => "invalid command-line override".into(),
            Self::InvalidKey { .. } => "invalid configuration key".into(),
            Self::Invalid {
                key,
                at,
                message,
                quotes_value,
            } => {
                let at = at.as_ref().map(Source::without_path);
                let message = if *quotes_value {
                    without_value(message)
                } else {
                    message.to_string()
                };
                format!(
                    "{}key `{key}`: {}",
                    at.map_or_default(|at| format!("{at}: ")),
                    Escaped::block(message)
                )
            }
        }
    }

    /// For [`Self::Invalid`], say that the message can quote the value.
    #[must_use]
    pub fn quoting_value(mut self) -> Self {
        if let Self::Invalid { quotes_value, .. } = &mut self {
            *quotes_value = true;
        }
        self
    }

    /// For [`Self::Invalid`], replace a diagnostic that may quote private
    /// input with a fixed explanation. Keep the key and source, omitting
    /// the original `-c` argument. Other variants pass through unchanged.
    #[must_use]
    pub fn redact_value(mut self, explanation: &'static str) -> Self {
        if let Self::Invalid {
            message,
            quotes_value,
            ..
        } = &mut self
        {
            *message = explanation.into();
            *quotes_value = false;
        }
        self.without_override_value()
    }

    /// Keep a section error's key and source without printing a `-c` value
    /// that may contain credentials. Callers must also ensure their serde
    /// diagnostic is safe to display.
    #[must_use]
    pub fn without_override_value(mut self) -> Self {
        if let Self::Invalid { at, .. } = &mut self {
            *at = at.take().map(Source::without_override_value);
        }
        self
    }

    /// For [`Self::Invalid`], keep the key, its source and what was expected
    /// there, and leave out the rejected value and the `-c` argument. When a
    /// `-c` argument or a variable lacks a closing brace, that value is its
    /// whole text.
    fn without_rejected_value(mut self) -> Self {
        if let Self::Invalid {
            message,
            quotes_value,
            ..
        } = &mut self
        {
            *message = without_value(message).into();
            *quotes_value = false;
        }
        self.without_override_value()
    }
}

/// A deserializer's `message` without the value that it rejected: the name of
/// a missing or unknown field, or else what was expected, if the message says.
#[must_use]
pub fn without_value(message: &str) -> String {
    // These two messages name fields and quote no value.
    if message.starts_with("missing field `") || message.starts_with("unknown field `") {
        return message.to_owned();
    }
    match expected(message) {
        Some(expected) => format!("invalid value, expected {expected}"),
        None => "invalid value".into(),
    }
}

/// What a deserializer's `message` says it expected, without the value it
/// rejected. `None` when the message has neither known form, because it can
/// quote the value anywhere, as a regex error does.
fn expected(message: &str) -> Option<&str> {
    /// How the messages of `serde::de::Error` about a value start. What was
    /// expected comes last in them, after the value.
    const REJECTED: [&str; 4] = [
        "invalid type: ",
        "invalid value: ",
        "invalid length ",
        "unknown variant `",
    ];
    // The `toml` crate's "wanted ..." messages quote no value.
    let expected = message.strip_prefix("wanted ").or_else(|| {
        let known = REJECTED.iter().any(|start| message.starts_with(start));
        let (_, expected) = message.rsplit_once(", expected ")?;
        known.then_some(expected)
    })?;
    // A derived type names itself, which tells a person nothing.
    if expected == "a map" || expected.starts_with("struct ") {
        Some("a table")
    } else {
        Some(expected)
    }
}

/// A problem that does not stop configuration loading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    /// What the problem is.
    pub kind: WarningKind,
    /// Where it was found.
    pub source: Source,
}

/// The kinds of [`Warning`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WarningKind {
    /// A key that nothing reads: a top-level key that no known section
    /// claims, or a key missing from the section's
    /// [`SectionSpec::known_keys`]. Its value is kept in
    /// [`Config::values`]. The warning's source names the layer without the
    /// text of a `-c` argument, which can hold a misplaced credential.
    UnknownKey {
        /// The key.
        key: KeyPath,
    },
    /// A `VERONA_*` variable that could not be mapped to a key.
    IgnoredEnvVar {
        /// The variable's name.
        var: String,
        /// Why it was ignored.
        reason: String,
    },
    /// The project file or the checkout-local file sets a
    /// [host-only](crate::schema::SectionScope::HostOnly) section, which has
    /// no effect there. Each file warns once per section, where it sets the
    /// section. The value is kept in [`Config::values`].
    HostOnlySection {
        /// The section.
        section: SectionSpec,
    },
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            WarningKind::UnknownKey { key } => {
                write!(f, "{}: unknown configuration key `{key}`", self.source)
            }
            WarningKind::IgnoredEnvVar { var, reason } => {
                let var = Escaped::line(var);
                write!(f, "ignored environment variable {var}: {reason}")
            }
            WarningKind::HostOnlySection { section } => write!(
                f,
                "{}: host-only section [{}] is ignored in the {} file; \
                 set it in the user or personal configuration file",
                self.source,
                section.name,
                file_kind(self.source.layer),
            ),
        }
    }
}

/// The configuration file of `layer`, and a place in it, without its path.
pub(crate) fn file_of(layer: Layer, location: Option<Location>) -> String {
    let kind = file_kind(layer);
    match location {
        Some(Location { line, column }) => {
            format!("the {kind} configuration file, line {line}, column {column}")
        }
        None => format!("the {kind} configuration file"),
    }
}

/// How the configuration reference names the file of `layer`.
fn file_kind(layer: Layer) -> &'static str {
    match layer {
        Layer::Local => "checkout-local",
        layer => layer.name(),
    }
}

/// Where a merged value came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provenance {
    /// The source of the value in effect.
    pub effective: Source,
    /// Sources that set the same key in lower layers, lowest first, whose
    /// values were overridden.
    pub overridden: Vec<Source>,
}

/// Merges `overlay` onto `base` by the module's merge rules: tables merge
/// recursively and everything else, arrays included, replaces.
pub fn merge(base: &mut Table, overlay: &Table) {
    for (key, value) in overlay {
        match (base.get_mut(key), value) {
            (Some(Value::Table(base)), Value::Table(overlay)) => merge(base, overlay),
            _ => {
                base.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Builds a [`Config`]: reads the files, the environment and the overrides,
/// merges them, and checks the result.
///
/// ```
/// use verona_config::load::Loader;
///
/// let config = Loader::new()
///     .defaults(toml::toml! { [permissions] default_mode = "ask" })
///     .flag("permissions.default_mode=auto")
///     .load()?;
/// assert_eq!(
///     config.get(&"permissions.default_mode".parse()?),
///     Some(&toml::Value::from("auto")),
/// );
/// # Ok::<(), verona_config::load::ConfigError>(())
/// ```
#[derive(Clone, Default)]
pub struct Loader {
    schema: Schema,
    defaults: Table,
    profile: Option<String>,
    user_file: Option<PathBuf>,
    project_root: Option<ConfigRoot>,
    personal_file: Option<PathBuf>,
    env: Vec<(String, String)>,
    flags: Vec<Flag>,
}

/// Leaves out the values of variables and overrides, which can be API keys.
/// Of the variables, names only the `VERONA_*` ones, which are all the loader
/// reads.
impl fmt::Debug for Loader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = self.env.iter().map(|(name, _)| name);
        let env: Vec<_> = names.filter(|name| name.starts_with(ENV_PREFIX)).collect();
        f.debug_struct("Loader")
            .field("profile", &self.profile)
            .field("user_file", &self.user_file)
            .field("project_root", &self.project_root)
            .field("personal_file", &self.personal_file)
            .field("env", &env)
            .field("flags", &self.flags)
            .finish_non_exhaustive()
    }
}

/// A command-line override given to a [`Loader`], kept in the order given.
#[derive(Clone)]
enum Flag {
    /// Text that the loader parses when it loads.
    Text(String),
    /// An override that was parsed already.
    Parsed(Override),
}

impl fmt::Debug for Flag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(text) => match Override::parse(text) {
                Ok(parsed) => fmt::Debug::fmt(&parsed, f),
                // Nothing marks where the value starts, so show none of the
                // text. `Loader::load` reports the error.
                Err(_) => f.debug_struct("Override").finish_non_exhaustive(),
            },
            Self::Parsed(parsed) => fmt::Debug::fmt(parsed, f),
        }
    }
}

impl Loader {
    /// A loader with the built-in schema and no layers.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Select a named profile. Each file applies its selected profile after
    /// its ordinary keys, within the same layer. An explicit flag selector
    /// takes precedence over this choice, which in turn overrides the environment.
    #[must_use]
    pub fn profile(mut self, name: impl Into<String>) -> Self {
        self.profile = Some(name.into());
        self
    }

    /// Uses `schema` to decide which top-level keys are known.
    #[must_use]
    pub fn schema(mut self, schema: Schema) -> Self {
        self.schema = schema;
        self
    }

    /// Adds built-in defaults, merged onto any given before.
    #[must_use]
    pub fn defaults(mut self, defaults: Table) -> Self {
        if self.defaults.is_empty() {
            self.defaults = defaults;
        } else {
            merge(&mut self.defaults, &defaults);
        }
        self
    }

    /// Reads the user layer from `path`, if the file exists.
    #[must_use]
    pub fn user_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.user_file = Some(path.into());
        self
    }

    /// Reads the project and local layers from `<root>/.verona/`, if the
    /// files exist.
    #[must_use]
    pub fn project_root(mut self, root: &ConfigRoot) -> Self {
        self.project_root = Some(root.clone());
        self
    }

    /// Reads the personal layer from `path`, if the file exists. The path
    /// is usually [`StorageLayout::personal_file`] for the project's
    /// [`ProjectIdentity`].
    ///
    /// [`StorageLayout::personal_file`]: crate::paths::StorageLayout::personal_file
    /// [`ProjectIdentity`]: crate::personal::ProjectIdentity
    #[must_use]
    pub fn personal_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.personal_file = Some(path.into());
        self
    }

    /// Adds environment variables, as `(name, value)` pairs. Only
    /// `VERONA_*` names are used, except [the reserved ones] and those that
    /// a host layer names as a provider key.
    ///
    /// [the reserved ones]: crate::layer::RESERVED_ENV_VARS
    #[must_use]
    pub fn env<I, K, V>(mut self, vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.env.extend(
            vars.into_iter()
                .filter_map(|(k, v)| env_pair(k.into(), || Some(v.into()))),
        );
        self
    }

    /// Adds this process's environment. Variables whose name or value is not
    /// Unicode are skipped.
    #[must_use]
    #[expect(
        clippy::disallowed_methods,
        reason = "verona-config owns the VERONA_* configuration layer"
    )]
    pub fn process_env(mut self) -> Self {
        self.env.extend(
            std::env::vars_os()
                .filter_map(|(k, v)| env_pair(k.into_string().ok()?, || v.into_string().ok())),
        );
        self
    }

    /// Adds one command-line override, `key.path=value`. The loader parses
    /// it with [`parse_override`] when it loads.
    ///
    /// [`parse_override`]: crate::layer::parse_override
    #[must_use]
    pub fn flag(mut self, text: impl Into<String>) -> Self {
        self.flags.push(Flag::Text(text.into()));
        self
    }

    /// Adds command-line overrides, applied in order. The loader parses them
    /// as [`Self::flag`] does.
    #[must_use]
    pub fn flags<I, S>(mut self, texts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.flags
            .extend(texts.into_iter().map(|text| Flag::Text(text.into())));
        self
    }

    /// Adds command-line overrides that were parsed already, such as the
    /// CLI's `-c` arguments, applied in order. The loader does not parse
    /// them again. It records each one's display (the key as written, `=`,
    /// then the value) as the origin of the values it sets.
    #[must_use]
    pub fn overrides<I>(mut self, overrides: I) -> Self
    where
        I: IntoIterator<Item = Override>,
    {
        self.flags.extend(overrides.into_iter().map(Flag::Parsed));
        self
    }

    /// Reads every layer, merges them and checks the result.
    ///
    /// # Errors
    ///
    /// Any error from reading a layer (see [`LayerData`]), or
    /// [`ConfigError::Invalid`] when a known section is not a table.
    pub fn load(&self) -> Result<Config, ConfigError> {
        let files = self
            .files()
            .into_iter()
            .map(|(layer, path)| LayerData::read_file(layer, path))
            .collect::<Result<Vec<_>, _>>()?;
        self.load_files(files.into_iter().flatten())
    }

    pub(crate) fn files(&self) -> Vec<(Layer, PathBuf)> {
        [
            self.user_file.clone().map(|p| (Layer::User, p)),
            self.project_root
                .as_ref()
                .map(|root| (Layer::Project, project_file(root.as_path()))),
            self.personal_file.clone().map(|p| (Layer::Personal, p)),
            self.project_root
                .as_ref()
                .map(|root| (Layer::Local, local_file(root.as_path()))),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    pub(crate) fn load_files(
        &self,
        files: impl IntoIterator<Item = LayerData>,
    ) -> Result<Config, ConfigError> {
        let mut layers = vec![LayerData::defaults(self.defaults.clone())];
        layers.extend(files);
        let mut flags = LayerData::empty_flags();
        for flag in &self.flags {
            match flag {
                Flag::Text(text) => flags.push_flag(text)?,
                Flag::Parsed(parsed) => flags.push_override(parsed),
            }
        }
        let flag_profile = flags.take_profile_selector()?;
        let source = |layer, origin| Some(Source { layer, origin });
        let selected = flag_profile
            .as_deref()
            .map(|name| {
                let text = String::new();
                (name, source(Layer::Flags, Origin::Flag { text }))
            })
            .or_else(|| self.profile.as_deref().map(|name| (name, None)))
            .or_else(|| {
                let (var, name) = self.env.iter().rev().find(|(key, _)| key == PROFILE_ENV)?;
                let var = var.clone();
                Some((name, source(Layer::Env, Origin::Env { var })))
            });
        // The environment can itself name a provider's key variable, so
        // read it once for the names and again without those variables.
        let all = LayerData::from_env(self.env.iter().cloned());
        let keys = provider_key_vars(layers.iter().chain([&all, &flags]));
        let settings = self
            .env
            .iter()
            .filter(|(var, _)| !keys.contains(var.as_str()));
        let env = LayerData::from_env(settings.cloned());
        layers.extend([env, flags]);
        Config::from_profile_layers(self.schema.clone(), layers, selected)
    }
}

/// Merged configuration, with the provenance of every value.
#[derive(Clone)]
pub struct Config {
    workspace_trusted: bool,
    selected_profile: Option<String>,
    schema: Schema,
    layers: Vec<LayerData>,
    values: Table,
    provenance: BTreeMap<KeyPath, Provenance>,
    warnings: Vec<Warning>,
}

/// Shows each key and where it was set. Leaves out the values, which can be
/// secrets, such as the `env` table of an MCP server.
impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("workspace_trusted", &self.workspace_trusted)
            .field("selected_profile", &self.selected_profile)
            .field("provenance", &self.provenance)
            .field("warnings", &self.warnings)
            .finish_non_exhaustive()
    }
}

impl Config {
    /// Merges layers that were read already. Layers are applied in [`Layer`]
    /// order; layers of the same kind keep the order given.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Invalid`] when a section the schema knows is not a
    /// table.
    pub fn from_layers(schema: Schema, layers: Vec<LayerData>) -> Result<Self, ConfigError> {
        Self::from_profile_layers(schema, layers, None)
    }

    fn from_profile_layers(
        schema: Schema,
        raw: Vec<LayerData>,
        selected: Option<(&str, Option<Source>)>,
    ) -> Result<Self, ConfigError> {
        let (selected, selected_at) = selected.unzip();
        let mut raw = raw;
        raw.sort_by_key(LayerData::layer);
        let mut found = false;
        let mut layers = Vec::with_capacity(raw.len());
        let mut values = Table::new();
        let mut provenance = BTreeMap::new();
        let mut warnings = Vec::new();
        for layer in raw {
            let (mut base, overlay) = layer.split_profile(selected)?;
            if let Some(overlay) = overlay {
                found = true;
                base.apply_profile(overlay);
            }
            // A file's base keys and its selected profile can both set a
            // host-only section; the file warns once.
            let mut host_only = BTreeSet::new();
            for piece in base.contributions() {
                warnings.extend(piece.warnings().iter().cloned());
                for key in piece.values().keys() {
                    match schema.section(key) {
                        None => {
                            warnings.push(unknown_key(piece, KeyPath::new([key.as_str()])));
                        }
                        Some(spec) if spec.scope.admits(piece.layer()) => {
                            warnings.extend(
                                unknown_section_keys(spec, piece.values())
                                    .map(|key| unknown_key(piece, key)),
                            );
                        }
                        Some(spec) => {
                            if host_only.insert(spec.name) {
                                warnings.push(Warning {
                                    source: piece.source_of(&spec.path()),
                                    kind: WarningKind::HostOnlySection { section: *spec },
                                });
                            }
                        }
                    }
                }
                merge_layer(
                    &mut values,
                    piece.values(),
                    &KeyPath::root(),
                    piece,
                    &mut provenance,
                );
            }
            layers.push(base);
        }
        if let Some(name) = selected
            && !found
        {
            return Err(unknown_profile(name, selected_at.flatten()));
        }
        let config = Self {
            workspace_trusted: false,
            selected_profile: selected.map(str::to_owned),
            schema,
            layers,
            values,
            provenance,
            warnings,
        };
        for spec in config.schema.sections() {
            config.section_table(spec)?;
        }
        Ok(config)
    }

    /// Mark this configuration with the host's decision for its checkout.
    /// Configuration file contents cannot set this flag.
    pub fn set_workspace_trusted(&mut self, trusted: bool) {
        self.workspace_trusted = trusted;
    }

    /// Whether the host permits project-controlled executable settings and grants.
    #[must_use]
    pub fn workspace_trusted(&self) -> bool {
        self.workspace_trusted
    }

    /// Rebuild the host-controlled configuration. Private per-project settings
    /// are host-owned and retain their normal precedence.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if the remaining layers cannot be merged.
    pub fn host_settings(&self) -> Result<Self, ConfigError> {
        let mut host = Self::from_layers(
            self.schema.clone(),
            self.layers
                .iter()
                .filter(|layer| is_host_layer(layer.layer()))
                .cloned()
                .collect(),
        )?;
        host.selected_profile.clone_from(&self.selected_profile);
        Ok(host)
    }

    /// View for executable settings such as hooks, MCP servers and language
    /// servers. Project and checkout-local settings require explicit trust.
    ///
    /// # Errors
    ///
    /// Returns a configuration error if the restricted host view is invalid.
    pub fn execution_settings(&self) -> Result<std::borrow::Cow<'_, Self>, ConfigError> {
        if self.workspace_trusted {
            Ok(std::borrow::Cow::Borrowed(self))
        } else {
            Ok(std::borrow::Cow::Owned(self.host_settings()?))
        }
    }

    /// Named profile selected after applying flag and environment precedence.
    #[must_use]
    pub fn selected_profile(&self) -> Option<&str> {
        self.selected_profile.as_deref()
    }

    /// The merged values.
    #[must_use]
    pub fn values(&self) -> &Table {
        &self.values
    }

    /// The merged value at `key`.
    #[must_use]
    pub fn get(&self, key: &KeyPath) -> Option<&Value> {
        key.lookup(&self.values)
    }

    /// The schema the configuration was checked against.
    #[must_use]
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// The layers that were present, lowest first. Each exposes its own
    /// profiled values and retains the operations needed to recompute a
    /// filtered configuration with [`Self::from_layers`].
    #[must_use]
    pub fn layers(&self) -> &[LayerData] {
        &self.layers
    }

    /// Problems that did not stop loading, such as unknown keys.
    #[must_use]
    pub fn warnings(&self) -> &[Warning] {
        &self.warnings
    }

    /// Where the leaf value at `key` came from. `None` for tables and for
    /// keys that are not set.
    #[must_use]
    pub fn provenance(&self, key: &KeyPath) -> Option<&Provenance> {
        self.provenance.get(key)
    }

    /// The provenance of every leaf at or under `prefix`, in key order. With
    /// the root path, this is every leaf in the configuration.
    pub fn provenance_under<'a>(
        &'a self,
        prefix: &'a KeyPath,
    ) -> impl Iterator<Item = (&'a KeyPath, &'a Provenance)> + 'a {
        self.provenance
            .range(prefix.clone()..)
            .take_while(move |(key, _)| key.starts_with(prefix))
    }

    /// The source of the value at `key`: for a leaf, the layer in effect; for
    /// a table, the highest layer that wrote it.
    #[must_use]
    pub fn locate(&self, key: &KeyPath) -> Option<Source> {
        if let Some(provenance) = self.provenance.get(key) {
            return Some(provenance.effective.clone());
        }
        self.layers
            .iter()
            .rev()
            .find(|layer| key.lookup(layer.values()).is_some())
            .map(|layer| layer.source_of(key))
    }

    /// The error for a value at `key` that a reader cannot use. It says where
    /// the value is set, as [`Self::locate`] does, without the text of a `-c`
    /// argument. The caller keeps the value out of `message`, or adds
    /// [`ConfigError::quoting_value`] if it need not be private from the person
    /// who runs Verona.
    #[must_use]
    pub fn invalid(&self, key: KeyPath, message: impl Into<String>) -> ConfigError {
        ConfigError::Invalid {
            at: self.locate(&key).map(Source::without_override_value),
            key,
            message: message.into().into(),
            quotes_value: false,
        }
    }

    fn section_table(&self, spec: &SectionSpec) -> Result<Option<&Table>, ConfigError> {
        match self.values.get(spec.name) {
            None => Ok(None),
            Some(Value::Table(table)) => Ok(Some(table)),
            Some(other) => Err(self.invalid(
                spec.path(),
                format!("expected a table, found {}", other.type_str()),
            )),
        }
    }

    /// Reads the section `spec` as `T`. Returns `None` when no layer sets the
    /// section.
    ///
    /// The section is named by its [`SectionSpec`], such as
    /// [`crate::schema::SANDBOX`], rather than by a string, so that every
    /// section read is one the schema can know.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Invalid`] when the section does not deserialize as
    /// `T`, naming the innermost key at fault and the file and line that set
    /// it. The source quotes a `-c` argument only when the argument sets
    /// nothing but the value at fault, and never when the key is unknown.
    /// The deserializer's message can quote configured values. For every
    /// reader, this method redacts [`CREDENTIALS`] errors, and in an error
    /// about a section that can hold free-form values, such as
    /// [`crate::schema::ROLES`], it keeps only what was expected. A type read
    /// from such a section reports a refused value with
    /// [`serde::de::Error::invalid_value`], or the error says only "invalid
    /// value". Callers of other sensitive sections should use
    /// [`ConfigError::redact_value`].
    pub fn section<T: DeserializeOwned>(
        &self,
        spec: &'static SectionSpec,
    ) -> Result<Option<T>, ConfigError> {
        let Some(table) = self.section_table(spec)? else {
            return Ok(None);
        };
        let result = self.deserialize_at(&spec.path(), table).map(Some);
        if spec.name == CREDENTIALS.name {
            result.map_err(|error| error.redact_value("invalid credential source settings"))
        } else if FREE_FORM.iter().any(|known| known.name == spec.name) {
            result.map_err(ConfigError::without_rejected_value)
        } else {
            result
        }
    }

    /// Reads the section that `S` names. See [`Config::section`].
    ///
    /// # Errors
    ///
    /// As for [`Config::section`].
    pub fn get_section<S: Section>(&self) -> Result<Option<S>, ConfigError> {
        self.section(S::SPEC)
    }

    /// The typed top level. Keys outside the built-in sections are left out.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Invalid`] when a built-in section is not a table.
    pub fn top_level(&self) -> Result<TopLevel, ConfigError> {
        self.deserialize_at(&KeyPath::root(), &self.values)
    }

    /// Deserializes `table`, found at `prefix`, as `T`. On failure, renders
    /// the table as an inline table and deserializes that instead, to recover
    /// the span of the fault and so the key and its source. In a document, a
    /// header such as `[a.b]` would be the span of `a` too, and an error about
    /// `a` would name `a.b`.
    fn deserialize_at<T: DeserializeOwned>(
        &self,
        prefix: &KeyPath,
        table: &Table,
    ) -> Result<T, ConfigError> {
        let err = match T::deserialize(Value::Table(table.clone())) {
            Ok(value) => return Ok(value),
            Err(err) => err,
        };
        let mut key = prefix.clone();
        let mut message = err.message().to_owned();
        let mut unknown_key = false;
        let text = Value::Table(table.clone()).to_string();
        if let Ok(value) = ValueDeserializer::parse(&text)
            && let Err(spanned) = T::deserialize(value)
        {
            spanned.message().clone_into(&mut message);
            if let Some(offset) = spanned.span().map(|span| span.start)
                && let Some(relative) = key_at_offset(&text, offset)
            {
                key = prefix.join(&relative);
                unknown_key = key_starts_at(&text, offset);
            }
        }
        // The message can quote the key or the value at fault. Keep the line
        // breaks that a deserializer writes, as a regex error has, but not
        // one from the file, which could pass for a line of Verona's own.
        if key.segments().iter().any(|name| name.contains('\n'))
            || self.get(&key).is_none_or(has_line_break)
        {
            message = Escaped::line(message).to_string();
        }
        // Only a wrong value is part of the problem. The value of an unknown
        // key can be anything, such as a credential under a mistyped name.
        let at = self.locate(&key).map(|source| {
            if unknown_key {
                source.without_override_value()
            } else {
                source.for_value_at(&key)
            }
        });
        Err(ConfigError::Invalid {
            at,
            key,
            message: message.into(),
            quotes_value: true,
        })
    }
}

/// The error for a selected profile that no layer defines. It quotes `name`
/// only if it looks like one. Other text can be a table that lacks a brace,
/// with a secret in it, so the error then says where it was set, `at`. A
/// profile that is defined can have any name.
fn unknown_profile(name: &str, at: Option<Source>) -> ConfigError {
    let looks_like_a_name = name
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '));
    let (key, at, message) = if looks_like_a_name {
        let key = KeyPath::new(["profiles", name]);
        (key, None, "unknown configuration profile")
    } else {
        let message = "unknown configuration profile. The value is left out, \
                       because it can hold more than a name";
        (KeyPath::new(["profile"]), at, message)
    };
    ConfigError::Invalid {
        key,
        at,
        message: message.into(),
        quotes_value: false,
    }
}

/// Whether a string or a key in `value` holds a line break.
fn has_line_break(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains('\n'),
        Value::Array(items) => items.iter().any(has_line_break),
        Value::Table(table) => table
            .iter()
            .any(|(name, value)| name.contains('\n') || has_line_break(value)),
        _ => false,
    }
}

/// The warning for a key of `piece` that nothing reads. It leaves out the text
/// of a `-c` argument, which holds the value.
fn unknown_key(piece: &LayerData, key: KeyPath) -> Warning {
    Warning {
        source: piece.source_of(&key).without_override_value(),
        kind: WarningKind::UnknownKey { key },
    }
}

/// The keys that `values` sets in the tables that [`SectionSpec::known_keys`]
/// lists and that those lists leave out.
fn unknown_section_keys<'a>(
    spec: &'a SectionSpec,
    values: &'a Table,
) -> impl Iterator<Item = KeyPath> + 'a {
    spec.known_keys.iter().flat_map(move |known| {
        let path = spec.key(known.table.iter().copied());
        path.lookup(values)
            .and_then(Value::as_table)
            .into_iter()
            .flat_map(Table::keys)
            .filter(|name| !known.keys.contains(&name.as_str()))
            .map(move |name| path.child(name))
    })
}

/// Merges one layer's table into `dst`, updating provenance. See the
/// module docs for the rules.
fn merge_layer(
    dst: &mut Table,
    src: &Table,
    prefix: &KeyPath,
    layer: &LayerData,
    provenance: &mut BTreeMap<KeyPath, Provenance>,
) {
    for (name, value) in src {
        let key = prefix.child(name);
        if let (Some(Value::Table(dst)), Value::Table(src)) = (dst.get_mut(name), value)
            && !(dst.is_empty() && src.is_empty())
        {
            // An empty table was a leaf; once it gains children it is not.
            provenance.remove(&key);
            merge_layer(dst, src, &key, layer, provenance);
            continue;
        }
        // Replacement: drop the provenance of the old value and everything
        // under it, keeping the history of an overridden leaf.
        let mut overridden = Vec::new();
        if let Some(old) = provenance.remove(&key) {
            overridden = old.overridden;
            overridden.push(old.effective);
        }
        provenance.retain(|path, _| !path.starts_with(&key));
        dst.insert(name.clone(), value.clone());
        record_leaves(value, key, layer, overridden, provenance);
    }
}

/// Records `layer` as the source of every leaf in `value`, which was set at
/// `key`.
fn record_leaves(
    value: &Value,
    key: KeyPath,
    layer: &LayerData,
    overridden: Vec<Source>,
    provenance: &mut BTreeMap<KeyPath, Provenance>,
) {
    match value {
        Value::Table(table) if !table.is_empty() => {
            for (name, inner) in table {
                record_leaves(inner, key.child(name), layer, Vec::new(), provenance);
            }
        }
        _ => {
            let effective = layer.source_of(&key);
            provenance.insert(
                key,
                Provenance {
                    effective,
                    overridden,
                },
            );
        }
    }
}

impl Provenance {
    /// The origin of the value in effect.
    #[must_use]
    pub fn origin(&self) -> &Origin {
        &self.effective.origin
    }

    /// The layer of the value in effect.
    #[must_use]
    pub fn layer(&self) -> Layer {
        self.effective.layer
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> Table {
        toml::from_str(text).expect("test TOML parses")
    }

    fn key(text: &str) -> KeyPath {
        KeyPath::parse(text).expect("valid key")
    }

    #[test]
    fn logging_disclosure_never_enters_the_loader_or_configuration() {
        let vars = [
            (verona_types::LOG_PRIVATE_ENV_VAR, "disclosure-fixture"),
            ("VERONA_log_private", "case-fixture"),
            ("VERONA_LOG_PRIVATE_OTHER", "ordinary"),
        ];
        let loader = Loader::new().env(vars);
        let retained = |value: &str| loader.env.iter().any(|(_, v)| v == value);
        assert!(!retained("disclosure-fixture"));
        assert_eq!(retained("case-fixture"), !cfg!(windows));
        let mut expected = table("log_private_other = 'ordinary'");
        if !cfg!(windows) {
            expected.insert("log_private".into(), "case-fixture".into());
        }
        assert_eq!(LayerData::from_env(vars).values(), &expected);
        assert_eq!(loader.load().expect("loads").values(), &expected);
    }

    #[test]
    fn disclosure_values_are_skipped_before_conversion() {
        let name = verona_types::LOG_PRIVATE_ENV_VAR.to_owned();
        let read = || panic!("converted the disclosure value");
        assert!(env_pair(name, read).is_none());
    }

    #[test]
    fn tables_merge_and_arrays_replace() {
        let mut base = table("a.x = 1\na.y = [1, 2]\nb = 1");
        merge(&mut base, &table("a.y = [3]\na.z = true\nb.c = 2"));
        assert_eq!(base, table("a.x = 1\na.y = [3]\na.z = true\nb.c = 2"));
    }

    #[test]
    fn replaced_values_keep_their_history() {
        let user = LayerData::from_toml(
            Layer::User,
            "u.toml",
            "[roles]\nmain = \"a\"\nold = { x = 1 }",
        )
        .expect("ok");
        let project =
            LayerData::from_toml(Layer::Project, "p.toml", "[roles]\nmain = \"b\"\nold = 2")
                .expect("ok");
        let config = Config::from_layers(Schema::builtin(), vec![project, user]).expect("loads");

        let main = config.provenance(&key("roles.main")).expect("set");
        assert_eq!(main.layer(), Layer::Project);
        assert_eq!(main.overridden.len(), 1);
        assert_eq!(main.overridden[0].layer, Layer::User);

        // `roles.old.x` was replaced along with its table.
        assert!(config.provenance(&key("roles.old.x")).is_none());
        assert_eq!(
            config.provenance(&key("roles.old")).map(Provenance::layer),
            Some(Layer::Project)
        );
        assert_eq!(config.provenance_under(&key("roles")).count(), 2);
    }

    #[test]
    fn an_empty_table_stops_being_a_leaf_when_filled() {
        let user = LayerData::from_toml(Layer::User, "u.toml", "[permissions]\n").expect("ok");
        let project = LayerData::from_toml(Layer::Project, "p.toml", "permissions.max_turns = 3\n")
            .expect("ok");
        let config = Config::from_layers(Schema::builtin(), vec![user, project]).expect("loads");
        let leaves: Vec<String> = config
            .provenance_under(&KeyPath::root())
            .map(|(key, _)| key.to_string())
            .collect();
        assert_eq!(leaves, ["permissions.max_turns"]);
        assert_eq!(
            config.locate(&key("permissions")).map(|s| s.layer),
            Some(Layer::Project)
        );
    }

    #[test]
    fn a_known_section_must_be_a_table() {
        let layer =
            LayerData::from_toml(Layer::Project, "p.toml", "x = 1\nroles = 5\n").expect("ok");
        let err = Config::from_layers(Schema::builtin(), vec![layer]).expect_err("invalid");
        assert!(err.to_string().starts_with("p.toml:2:1"), "{err}");
    }
}
