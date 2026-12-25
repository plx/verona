//! Configuration layers, sources and key paths. Owned by #68 (Layered
//! configuration loader).
//!
//! A [`LayerData`] is what one layer contributes: a TOML table, plus where
//! each key in it came from. Layers are read independently and merged by
//! [`crate::load`], lowest [`Layer`] first.
//!
//! # Environment variables
//!
//! Every variable named `VERONA_*` sets one key, except the names in
//! [`RESERVED_ENV_VARS`], which other parts of Verona read directly or set
//! for a child process. [`crate::load::Loader`] also leaves out a variable
//! that a provider's `env` list names, because it holds a key. The rest
//! of the name is lowercased and split on double underscores, so
//! `VERONA_PERMISSIONS__DEFAULT_MODE=ask` sets `permissions.default_mode`.
//! A single underscore stays part of the key name.
//!
//! # Values from the environment and flags
//!
//! A value is parsed as a TOML value when it is one, so `true`, `42`,
//! `1.5`, `"quoted"` and `["a", "b"]` keep their types. Anything else, such
//! as `claude-opus`, is taken as a plain string.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use toml::de::{DeTable, DeValue};
use toml::{Table, Value};
use verona_types::escape::Escaped;
use verona_types::{LOG_ENV_VAR, LOG_PRIVATE_ENV_VAR};

use crate::escape::escape_toml;
use crate::load::{ConfigError, Warning, WarningKind, file_of};

/// The prefix of environment variables that set configuration keys.
pub const ENV_PREFIX: &str = "VERONA_";

/// Separates path segments in an environment variable name.
pub const ENV_SEPARATOR: &str = "__";

/// `VERONA_*` variables that are not configuration keys.
///
/// `VERONA_HOME` relocates storage and `VERONA_PROFILE` selects a profile.
/// Telemetry owns the log filter and development disclosure request.
/// The sandbox worker sets `VERONA_PROXY` to the egress socket of a
/// sandboxed command. It links no Verona crate, so it spells the name itself
/// (`crates/verona-sandbox/nono/src/platform.rs`).
///
/// The conventions test (`R7.reserved`) fails when production code names a
/// `VERONA_*` variable that is not listed here.
pub const RESERVED_ENV_VARS: &[&str] = &[
    crate::paths::HOME_ENV,
    LOG_ENV_VAR,
    LOG_PRIVATE_ENV_VAR,
    crate::load::PROFILE_ENV,
    "VERONA_PROXY",
];

// The loader retains its inputs for reloads. Skip disclosure requests
// before converting the value, whether supplied by the process or a caller.
pub(crate) fn env_pair(
    name: String,
    value: impl FnOnce() -> Option<String>,
) -> Option<(String, String)> {
    if verona_types::is_log_private_env_var(&name) {
        return None;
    }
    Some((name, value()?))
}

/// One configuration layer.
///
/// The variants are ordered from lowest to highest precedence, so a value
/// from a later variant overrides the same key from an earlier one.
///
/// The session journal records configuration with a coarser layer name
/// (spec section 3.1): [`Layer::Default`] is `default`, [`Layer::User`] is
/// `global`, [`Layer::Project`], [`Layer::Personal`] and [`Layer::Local`] are
/// `project`, and [`Layer::Env`] and [`Layer::Flags`] are `invocation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Layer {
    /// Built-in defaults compiled into Verona.
    Default,
    /// The user's own configuration file.
    User,
    /// The project file, `.verona/config.toml`, usually checked in.
    Project,
    /// The person's own settings for this project, kept under Verona's
    /// config directory and shared by every worktree of the project (#347).
    /// See [`crate::personal`].
    Personal,
    /// The local project file, `.verona/config.local.toml`, usually ignored
    /// by version control. It applies to one checkout only.
    Local,
    /// `VERONA_*` environment variables.
    Env,
    /// Overrides given on the command line.
    Flags,
}

impl Layer {
    /// Every layer, lowest precedence first.
    pub const ALL: [Self; 7] = [
        Self::Default,
        Self::User,
        Self::Project,
        Self::Personal,
        Self::Local,
        Self::Env,
        Self::Flags,
    ];

    /// A short lowercase name for the layer, for display and machine output.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::User => "user",
            Self::Project => "project",
            Self::Personal => "personal",
            Self::Local => "local",
            Self::Env => "env",
            Self::Flags => "flags",
        }
    }
}

impl fmt::Display for Layer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A position in a text file. Both numbers start at 1, and the column
/// counts characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Location {
    /// The line, starting at 1.
    pub line: usize,
    /// The column in characters, starting at 1.
    pub column: usize,
}

impl Location {
    /// The location of a byte offset in `text`. An offset past the end, or
    /// inside a character, is clamped to the nearest character boundary
    /// before it.
    #[must_use]
    pub fn from_offset(text: &str, offset: usize) -> Self {
        let mut offset = offset.min(text.len());
        while !text.is_char_boundary(offset) {
            offset -= 1;
        }
        let before = &text[..offset];
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        Self {
            line: before.matches('\n').count() + 1,
            column: before[line_start..].chars().count() + 1,
        }
    }
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.column)
    }
}

/// Where a value was written.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum Origin {
    /// Compiled into Verona.
    Builtin,
    /// A configuration file, with the key's position when it is known.
    File {
        /// The file's path, as the loader was given it.
        path: PathBuf,
        /// Where the key is written in the file.
        location: Option<Location>,
    },
    /// An environment variable.
    Env {
        /// The variable's name, or `VERONA_*` for the layer as a whole.
        var: String,
    },
    /// A command-line override.
    Flag {
        /// The override as it was given, such as `model.effort=high`. Empty
        /// for the layer as a whole, and in a diagnostic that leaves out the
        /// value.
        text: String,
    },
}

/// Leaves out the text of an override, whose value can be a secret.
impl fmt::Debug for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Builtin => f.write_str("Builtin"),
            Self::File { path, location } => f
                .debug_struct("File")
                .field("path", path)
                .field("location", location)
                .finish(),
            Self::Env { var } => f.debug_struct("Env").field("var", var).finish(),
            Self::Flag { .. } => f.debug_struct("Flag").finish_non_exhaustive(),
        }
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Builtin => f.write_str("built-in default"),
            Self::File {
                path,
                location: Some(location),
            } => write!(f, "{}:{location}", Escaped::line(path.display())),
            Self::File {
                path,
                location: None,
            } => write!(f, "{}", Escaped::line(path.display())),
            Self::Env { var } => write!(f, "environment variable {}", Escaped::line(var)),
            Self::Flag { text } if text.is_empty() => f.write_str("command-line overrides"),
            Self::Flag { text } => {
                write!(f, "command-line override `{}`", Escaped::line(text))
            }
        }
    }
}

/// The layer and origin of a value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Source {
    /// The layer the value belongs to.
    pub layer: Layer,
    /// Where in that layer it was written.
    pub origin: Origin,
}

impl Source {
    /// Keep the layer without the text of a `-c` argument, which holds the
    /// value as well as the key. Other sources pass through unchanged.
    #[must_use]
    pub fn without_override_value(mut self) -> Self {
        if let Origin::Flag { text } = &mut self.origin {
            text.clear();
        }
        self
    }

    /// The source for a reader outside of the host, such as a client of a
    /// server: the kind of the file and the place in it, without the file's
    /// path. Another source has no path, and a `-c` argument loses its text.
    #[must_use]
    pub fn without_path(&self) -> String {
        match &self.origin {
            Origin::File { location, .. } => file_of(self.layer, *location),
            Origin::Builtin | Origin::Env { .. } | Origin::Flag { .. } => {
                self.clone().without_override_value().to_string()
            }
        }
    }

    /// The source to name in an error about the value at `key`. Keep a `-c`
    /// argument that sets only this value, directly or in a profile. Leave
    /// out the text of any other, such as an inline table, because it can
    /// hold an unknown key too.
    #[must_use]
    pub(crate) fn for_value_at(self, key: &KeyPath) -> Self {
        fn has_table(value: &Value) -> bool {
            match value {
                Value::Array(items) => items.iter().any(has_table),
                other => other.is_table(),
            }
        }
        let Origin::Flag { text } = &self.origin else {
            return self;
        };
        let sets_only_key = parse_override(text).is_ok_and(|(set, raw)| {
            let path = set.segments();
            let in_profile = path.first().is_some_and(|name| name == "profiles")
                && path.get(2..) == Some(key.segments());
            (set == *key || in_profile) && !has_table(&parse_override_value(raw))
        });
        if sets_only_key {
            self
        } else {
            self.without_override_value()
        }
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({} layer)", self.origin, self.layer)
    }
}

/// A path to a key, such as `roles.default.model`.
///
/// The empty path names the whole configuration. Displayed in TOML dotted
/// key syntax, with segments quoted when they need it. A control character
/// or direction override shows as a TOML escape, so the text is safe to print
/// and still parses to the same path.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyPath(Vec<String>);

impl KeyPath {
    /// The empty path, which names the whole configuration.
    #[must_use]
    pub fn root() -> Self {
        Self(Vec::new())
    }

    /// A path from its segments.
    pub fn new<I, S>(segments: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self(segments.into_iter().map(Into::into).collect())
    }

    /// Parses a TOML dotted key, such as `roles."my role".model`.
    ///
    /// # Errors
    ///
    /// [`ConfigError::InvalidKey`] when `text` is not a TOML dotted key.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        toml_edit::Key::parse(text.trim())
            .map(|keys| Self(keys.iter().map(|k| k.get().to_owned()).collect()))
            .map_err(|err| ConfigError::InvalidKey {
                text: text.to_owned(),
                message: err.message().to_owned(),
            })
    }

    /// The segments of the path.
    #[must_use]
    pub fn segments(&self) -> &[String] {
        &self.0
    }

    /// Whether this is the empty path.
    #[must_use]
    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// This path with one more segment.
    #[must_use]
    pub fn child(&self, segment: &str) -> Self {
        let mut segments = self.0.clone();
        segments.push(segment.to_owned());
        Self(segments)
    }

    /// This path followed by every segment of `rest`.
    #[must_use]
    pub fn join(&self, rest: &Self) -> Self {
        let mut segments = self.0.clone();
        segments.extend(rest.0.iter().cloned());
        Self(segments)
    }

    /// Whether `prefix` is this path or one of its ancestors.
    #[must_use]
    pub fn starts_with(&self, prefix: &Self) -> bool {
        self.0.starts_with(&prefix.0)
    }

    /// The value at this path in `table`, if there is one. The root path has
    /// no value; use the table itself.
    #[must_use]
    pub fn lookup<'t>(&self, table: &'t Table) -> Option<&'t Value> {
        let (last, parents) = self.0.split_last()?;
        let mut current = table;
        for segment in parents {
            current = current.get(segment)?.as_table()?;
        }
        current.get(last)
    }
}

impl FromStr for KeyPath {
    type Err = ConfigError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl fmt::Display for KeyPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, segment) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(".")?;
            }
            let key = toml_edit::Key::new(segment.as_str()).to_string();
            f.write_str(&escape_toml(&key))?;
        }
        Ok(())
    }
}

/// The values one layer contributes, and where each key came from.
#[derive(Clone)]
pub struct LayerData {
    layer: Layer,
    origin: Origin,
    values: Table,
    key_origins: BTreeMap<KeyPath, Origin>,
    warnings: Vec<Warning>,
    // Merging tables is order-sensitive when an intervening scalar removed
    // an earlier table. Keep both contributions for filtered remerges, while
    // values() continues to expose the one effective array per authority.
    profile_parts: Option<Box<[Self; 2]>>,
}

/// Shows the origin of each key, without the values, which can be secrets.
/// The built-in defaults record no origin for each key, so their keys are
/// left out.
impl fmt::Debug for LayerData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LayerData")
            .field("layer", &self.layer)
            .field("origin", &self.origin)
            .field("key_origins", &self.key_origins)
            .field("warnings", &self.warnings)
            .finish_non_exhaustive()
    }
}

impl LayerData {
    /// A layer with no keys.
    #[must_use]
    pub fn empty(layer: Layer, origin: Origin) -> Self {
        Self {
            layer,
            origin,
            values: Table::new(),
            key_origins: BTreeMap::new(),
            warnings: Vec::new(),
            profile_parts: None,
        }
    }

    /// Built-in defaults.
    #[must_use]
    pub fn defaults(values: Table) -> Self {
        Self {
            values,
            ..Self::empty(Layer::Default, Origin::Builtin)
        }
    }

    /// Parses TOML text that was read from `path`, recording the position of
    /// every key.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Parse`] with the file, line and column when the text is
    /// not valid TOML.
    pub fn from_toml(
        layer: Layer,
        path: impl Into<PathBuf>,
        text: &str,
    ) -> Result<Self, ConfigError> {
        let path = path.into();
        let parse_error = |err: toml::de::Error| ConfigError::Parse {
            layer,
            location: Location::from_offset(text, err.span().map_or(0, |span| span.start)),
            message: err.message().trim().to_owned(),
            path: path.clone(),
        };
        let values: Table = toml::from_str(text).map_err(parse_error)?;
        let spanned = DeTable::parse(text).map_err(parse_error)?;

        let mut key_origins = BTreeMap::new();
        record_key_locations(spanned.get_ref(), &KeyPath::root(), &mut |key, offset| {
            key_origins.insert(
                key,
                Origin::File {
                    path: path.clone(),
                    location: Some(Location::from_offset(text, offset)),
                },
            );
        });

        Ok(Self {
            layer,
            origin: Origin::File {
                path: path.clone(),
                location: None,
            },
            values,
            key_origins,
            warnings: Vec::new(),
            profile_parts: None,
        })
    }

    /// Reads and parses a configuration file. A file that does not exist is
    /// not an error: the layer is simply absent and this returns `None`.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Io`] when the file exists but cannot be read, and
    /// [`ConfigError::Parse`] when it is not valid TOML.
    pub fn read_file(layer: Layer, path: impl AsRef<Path>) -> Result<Option<Self>, ConfigError> {
        let path = path.as_ref();
        read_text(layer, path)?
            .map(|text| Self::from_toml(layer, path, &text))
            .transpose()
    }

    /// The environment layer, from `(name, value)` pairs such as
    /// [`std::env::vars`]. Pairs without the `VERONA_` prefix are ignored.
    /// Variables are applied in name order, so when two set the same key the
    /// later name wins.
    ///
    /// A variable whose name has an empty segment, such as `VERONA_A____B`,
    /// is skipped with a warning.
    pub fn from_env<I, K, V>(vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut data = Self::empty(
            Layer::Env,
            Origin::Env {
                var: format!("{ENV_PREFIX}*"),
            },
        );
        let mut vars: Vec<(String, String)> = vars
            .into_iter()
            .filter_map(|(k, v)| env_pair(k.into(), || Some(v.into())))
            .filter(|(k, _)| k.starts_with(ENV_PREFIX) && !RESERVED_ENV_VARS.contains(&k.as_str()))
            .collect();
        vars.sort();

        for (var, raw) in vars {
            let origin = Origin::Env { var: var.clone() };
            let segments: Vec<String> = var[ENV_PREFIX.len()..]
                .split(ENV_SEPARATOR)
                .map(str::to_lowercase)
                .collect();
            if segments.iter().any(String::is_empty) {
                data.warnings.push(Warning {
                    kind: WarningKind::IgnoredEnvVar {
                        var: var.clone(),
                        reason: "the name has an empty key segment".to_owned(),
                    },
                    source: Source {
                        layer: Layer::Env,
                        origin,
                    },
                });
                continue;
            }
            data.set(KeyPath(segments), parse_override_value(&raw), origin);
        }
        data
    }

    /// The flags layer, from overrides of the form `key.path=value` (see
    /// [`parse_override`]), applied in order so a later override of the same
    /// key wins. Each override's text, as given, is the [`Origin::Flag`] of
    /// the values it sets.
    ///
    /// # Errors
    ///
    /// [`ConfigError::InvalidOverride`] when an override has no `=` that
    /// follows a TOML dotted key.
    pub fn from_flags<I, S>(flags: I) -> Result<Self, ConfigError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut data = Self::empty_flags();
        for flag in flags {
            data.push_flag(flag.as_ref())?;
        }
        Ok(data)
    }

    /// The flags layer before any override is applied.
    pub(crate) fn empty_flags() -> Self {
        Self::empty(
            Layer::Flags,
            Origin::Flag {
                text: String::new(),
            },
        )
    }

    /// Parses an override and applies it after those applied before. Its
    /// text, as given, is the origin of the values it sets.
    pub(crate) fn push_flag(&mut self, text: &str) -> Result<(), ConfigError> {
        let (key, raw) = parse_override(text)?;
        self.set(
            key,
            parse_override_value(raw),
            Origin::Flag {
                text: text.to_owned(),
            },
        );
        Ok(())
    }

    /// Applies an override that was parsed already, after those applied
    /// before. Its display is the origin of the values it sets.
    pub(crate) fn push_override(&mut self, parsed: &Override) {
        self.set(
            parsed.key.clone(),
            parse_override_value(&parsed.value),
            Origin::Flag {
                text: parsed.to_string(),
            },
        );
    }

    /// Sets `key` to `value` in this layer, creating parent tables and
    /// replacing any value in the way. Used for environment variables and
    /// flags, where every key is set on its own.
    fn set(&mut self, key: KeyPath, value: Value, origin: Origin) {
        let Some((last, parents)) = key.0.split_last() else {
            return;
        };
        let mut table = &mut self.values;
        for segment in parents {
            let entry = table
                .entry(segment.clone())
                .or_insert_with(|| Value::Table(Table::new()));
            if !entry.is_table() {
                *entry = Value::Table(Table::new());
            }
            #[expect(
                clippy::unreachable,
                reason = "the lines above replace an entry that is not a table"
            )]
            let Value::Table(next) = entry else {
                unreachable!("the entry was made a table above")
            };
            table = next;
        }
        // The new value replaces everything at and under `key`, and any
        // scalar it was written over on the way. Every key inside it, such
        // as the leaves of an inline table, comes from this one override.
        self.key_origins
            .retain(|path, _| !path.starts_with(&key) && !key.starts_with(path));
        let mut paths = Vec::new();
        collect_paths(&value, &key, &mut paths);
        for path in paths {
            self.key_origins.insert(path, origin.clone());
        }
        table.insert(last.clone(), value);
        self.key_origins.insert(key, origin);
    }

    pub(crate) fn take_profile_selector(&mut self) -> Result<Option<String>, ConfigError> {
        let key = KeyPath::new(["profile"]);
        let source = self.source_of(&key).for_value_at(&key);
        match self.values.remove("profile") {
            None => Ok(None),
            Some(Value::String(name)) if !name.is_empty() => Ok(Some(name)),
            Some(_) => Err(ConfigError::Invalid {
                key,
                at: Some(source),
                message: "expected a nonempty profile name".into(),
                quotes_value: false,
            }),
        }
    }

    // Each overlay keeps its file authority and maps relative keys back to
    // the original nested TOML positions for explanations and journaling.
    pub(crate) fn split_profile(
        mut self,
        selected: Option<&str>,
    ) -> Result<(Self, Option<Self>), ConfigError> {
        let profiles = KeyPath::new(["profiles"]);
        let Some(definitions) = self.values.remove("profiles") else {
            return Ok((self, None));
        };
        // A profile holds whole sections, so leave out the `-c` argument.
        let invalid = |key: KeyPath, message: &str| ConfigError::Invalid {
            at: Some(self.source_of(&key).without_override_value()),
            key,
            message: message.into(),
            quotes_value: false,
        };
        let Value::Table(definitions) = definitions else {
            return Err(invalid(profiles, "expected a table of named profiles"));
        };
        let mut chosen = None;
        for (name, value) in definitions {
            let prefix = profiles.child(&name);
            let Value::Table(values) = value else {
                return Err(invalid(prefix, "expected a profile table"));
            };
            if values.contains_key("profiles") {
                return Err(invalid(
                    prefix.child("profiles"),
                    "a profile cannot define nested profiles",
                ));
            }
            if selected == Some(&name) {
                let mut overlay = Self::empty(self.layer, self.origin.clone());
                overlay.values = values;
                for (path, origin) in self
                    .key_origins
                    .iter()
                    .filter(|(path, _)| path.starts_with(&prefix))
                {
                    let relative = KeyPath::new(
                        path.segments()
                            .iter()
                            .skip(prefix.segments().len())
                            .cloned(),
                    );
                    overlay.key_origins.insert(relative, origin.clone());
                }
                chosen = Some(overlay);
            }
        }
        self.key_origins
            .retain(|path, _| !path.starts_with(&profiles));
        Ok((self, chosen))
    }

    // Per-authority consumers (notably permission rules) read each source
    // independently. A profile's array replaces that file's base array.
    pub(crate) fn apply_profile(&mut self, overlay: Self) {
        let parts = Box::new([self.clone(), overlay]);
        let overlay = &parts[1];
        crate::load::merge(&mut self.values, &overlay.values);
        self.key_origins.extend(overlay.key_origins.clone());
        self.key_origins
            .retain(|key, _| key.lookup(&self.values).is_some());
        self.profile_parts = Some(parts);
    }

    pub(crate) fn contributions(&self) -> &[Self] {
        self.profile_parts
            .as_deref()
            .map_or_else(|| std::slice::from_ref(self), |parts| parts.as_slice())
    }

    /// The layer this data belongs to.
    #[must_use]
    pub fn layer(&self) -> Layer {
        self.layer
    }

    /// Where the layer as a whole came from, such as its file.
    #[must_use]
    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    /// This layer's values after its selected profile and before combining
    /// it with other layers.
    #[must_use]
    pub fn values(&self) -> &Table {
        &self.values
    }

    /// Problems found while reading the layer that did not stop it loading.
    #[must_use]
    pub fn warnings(&self) -> &[Warning] {
        &self.warnings
    }

    /// Where this layer wrote `key`: the key's own origin when it has one,
    /// else that of the first key under it (for a table built from separate
    /// environment variables or flags), else the layer's origin.
    #[must_use]
    pub fn source_of(&self, key: &KeyPath) -> Source {
        let origin = self
            .key_origins
            .get(key)
            .or_else(|| {
                self.key_origins
                    .range(key.clone()..)
                    .next()
                    .filter(|(path, _)| path.starts_with(key))
                    .map(|(_, origin)| origin)
            })
            .unwrap_or(&self.origin);
        Source {
            layer: self.layer,
            origin: origin.clone(),
        }
    }
}

/// Splits a command-line override, `key.path=value`, into its key and its
/// value text.
///
/// The key ends at the first `=` whose left side is a complete TOML dotted
/// key, as [`KeyPath::parse`] reads it, so a quoted segment can hold spaces,
/// dots or `=`, as in `roles."a=b".model=fast`. The value is everything after
/// that `=`, as written and untrimmed, so `a.b=c=d` sets `a.b` to `c=d`.
/// [`LayerData::from_flags`] and [`Override::parse`] read each override with
/// this function's grammar, and the flags layer then interprets the value as
/// the module documentation describes.
///
/// ```
/// use verona_config::layer::{KeyPath, parse_override};
///
/// let (key, value) = parse_override(r#"roles."my role".model= fast"#)?;
/// assert_eq!(key, KeyPath::new(["roles", "my role", "model"]));
/// assert_eq!(value, " fast");
/// let (key, value) = parse_override(r#"roles."a=b".model=c=d"#)?;
/// assert_eq!(key, KeyPath::new(["roles", "a=b", "model"]));
/// assert_eq!(value, "c=d");
/// assert!(parse_override("roles.main.model").is_err());
/// # Ok::<(), verona_config::load::ConfigError>(())
/// ```
///
/// # Errors
///
/// [`ConfigError::InvalidOverride`] when no `=` in `text` follows a TOML
/// dotted key. The message is the key error for the text before the first
/// `=`, or says that there is no `=`.
pub fn parse_override(text: &str) -> Result<(KeyPath, &str), ConfigError> {
    let (key, at) = split_override(text)?;
    Ok((key, &text[at + 1..]))
}

/// The key of an override and the byte offset of the `=` that ends it: the
/// first `=` whose left side parses as a key. A later `=` can end the key
/// only when the earlier ones are inside a quoted segment.
fn split_override(text: &str) -> Result<(KeyPath, usize), ConfigError> {
    let mut first_error = None;
    for (at, _) in text.match_indices('=') {
        match KeyPath::parse(&text[..at]) {
            Ok(key) => return Ok((key, at)),
            Err(err) => {
                first_error.get_or_insert(err);
            }
        }
    }
    Err(ConfigError::InvalidOverride {
        text: text.to_owned(),
        message: first_error
            .map_or_else(|| "expected `key=value`".to_owned(), |err| err.to_string()),
    })
}

/// A command-line override, parsed once: its key, the key as written, and
/// its value text.
///
/// [`Loader::overrides`] takes these, so a caller that has parsed its
/// overrides already, such as the CLI reading `-c` arguments, does not
/// format them back into text for the loader to parse again. The flags
/// layer records an override's display (the key as written, `=`, then the
/// value) as the [`Origin::Flag`] of the values it sets.
///
/// [`Loader::overrides`]: crate::load::Loader::overrides
///
/// ```
/// use verona_config::layer::{KeyPath, Override};
///
/// let parsed: Override = " roles.'a=b'.model = fast".parse()?;
/// assert_eq!(parsed.key(), &KeyPath::new(["roles", "a=b", "model"]));
/// assert_eq!(parsed.written_key(), "roles.'a=b'.model");
/// assert_eq!(parsed.value(), " fast");
/// assert_eq!(parsed.to_string(), "roles.'a=b'.model= fast");
/// # Ok::<(), verona_config::load::ConfigError>(())
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct Override {
    key: KeyPath,
    written_key: String,
    value: String,
}

/// Leaves out the value, which can be a secret.
impl fmt::Debug for Override {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Override")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

impl Override {
    /// Parses `key.path=value` with [`parse_override`]'s grammar. The key as
    /// written is the text before the `=` that ends the key, without the
    /// whitespace around it.
    ///
    /// # Errors
    ///
    /// [`ConfigError::InvalidOverride`], as from [`parse_override`].
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let (key, at) = split_override(text)?;
        Ok(Self {
            key,
            written_key: text[..at].trim().to_owned(),
            value: text[at + 1..].to_owned(),
        })
    }

    /// The key the override sets.
    #[must_use]
    pub fn key(&self) -> &KeyPath {
        &self.key
    }

    /// The key as written, without the whitespace around it. It can quote a
    /// segment differently from [`KeyPath`]'s display, which writes
    /// `'my role'` as `"my role"`.
    #[must_use]
    pub fn written_key(&self) -> &str {
        &self.written_key
    }

    /// The value text, as written after the `=` that ends the key.
    #[must_use]
    pub fn value(&self) -> &str {
        &self.value
    }
}

impl FromStr for Override {
    type Err = ConfigError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl fmt::Display for Override {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}", self.written_key, self.value)
    }
}

/// Reads the file of `layer`. `None` if it does not exist.
pub(crate) fn read_text(layer: Layer, path: &Path) -> Result<Option<String>, ConfigError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ConfigError::Io {
            layer,
            path: path.to_owned(),
            source,
        }),
    }
}

/// Pushes the path of every key inside `value`, which sits at `prefix`.
fn collect_paths(value: &Value, prefix: &KeyPath, paths: &mut Vec<KeyPath>) {
    if let Value::Table(table) = value {
        for (name, inner) in table {
            let path = prefix.child(name);
            paths.push(path.clone());
            collect_paths(inner, &path, paths);
        }
    }
}

/// Parses an environment or flag value: a TOML value when it is one, else
/// the raw text as a string.
fn parse_override_value(raw: &str) -> Value {
    raw.trim()
        .parse::<Value>()
        .unwrap_or_else(|_| Value::String(raw.to_owned()))
}

/// Calls `record` with the path and byte offset of every key in a parsed
/// table, descending into tables but not into arrays.
fn record_key_locations(
    table: &DeTable<'_>,
    prefix: &KeyPath,
    record: &mut impl FnMut(KeyPath, usize),
) {
    for (key, value) in table {
        let path = prefix.child(key.get_ref());
        record(path.clone(), key.span().start);
        if let DeValue::Table(inner) = value.get_ref() {
            record_key_locations(inner, &path, record);
        }
    }
}

/// The path of the innermost key in `text`, an inline table, whose key or value
/// contains the byte `offset`. `None` when only the table itself does. Used to
/// turn a deserialization error's span back into a key.
pub(crate) fn key_at_offset(text: &str, offset: usize) -> Option<KeyPath> {
    fn search(table: &DeTable<'_>, offset: usize) -> Option<Vec<String>> {
        let contains =
            |span: std::ops::Range<usize>| span.contains(&offset) || span.start == offset;
        for (key, value) in table {
            if let DeValue::Table(inner) = value.get_ref()
                && let Some(mut rest) = search(inner, offset)
            {
                rest.insert(0, key.get_ref().to_string());
                return Some(rest);
            }
            if contains(key.span()) || contains(value.span()) {
                return Some(vec![key.get_ref().to_string()]);
            }
        }
        None
    }
    let parsed = DeValue::parse(text).ok()?;
    search(parsed.get_ref().as_table()?, offset).map(KeyPath)
}

/// Whether a key starts at the byte `offset` of `text`, an inline table. The
/// span of a deserialization error starts there when the key itself is wrong,
/// as an unknown field is, and not at the value.
pub(crate) fn key_starts_at(text: &str, offset: usize) -> bool {
    let mut found = false;
    if let Ok(value) = DeValue::parse(text)
        && let Some(table) = value.get_ref().as_table()
    {
        record_key_locations(table, &KeyPath::root(), &mut |_, start| {
            found |= start == offset;
        });
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> Table {
        toml::from_str(text).expect("test TOML parses")
    }

    #[test]
    fn layers_are_ordered_lowest_first() {
        let mut sorted = Layer::ALL;
        sorted.sort();
        assert_eq!(sorted, Layer::ALL);
        assert!(Layer::Default < Layer::Flags);
        assert!(Layer::Project < Layer::Personal && Layer::Personal < Layer::Local);
        assert_eq!(Layer::Local.to_string(), "local");
        assert_eq!(Layer::Personal.to_string(), "personal");
    }

    #[test]
    fn location_counts_lines_and_characters() {
        let text = "a = 1\nbé = 2\n";
        assert_eq!(
            Location::from_offset(text, 0),
            Location { line: 1, column: 1 }
        );
        assert_eq!(
            Location::from_offset(text, 6),
            Location { line: 2, column: 1 }
        );
        // "é" is two bytes but one column.
        assert_eq!(
            Location::from_offset(text, 9),
            Location { line: 2, column: 3 }
        );
        assert_eq!(
            Location::from_offset(text, 999),
            Location { line: 3, column: 1 }
        );
    }

    #[test]
    fn key_paths_parse_and_display() {
        let key = KeyPath::parse(r#"roles."my role".model"#).expect("parses");
        assert_eq!(key.segments(), ["roles", "my role", "model"]);
        assert_eq!(key.to_string(), r#"roles."my role".model"#);
        assert!(key.starts_with(&KeyPath::new(["roles"])));
        assert!(!KeyPath::new(["roles"]).starts_with(&key));
        let letters = KeyPath::new(["é", "ש", "a'b\\"]);
        assert_eq!(letters.to_string(), r#""é"."ש"."a'b\\""#);
        let controls = KeyPath::new(["\u{1b}", "é\u{9b}\"", "\u{202e}\\"]);
        assert_eq!(controls.to_string(), r#""\u001B"."é\u009B\""."\u202E\\""#);
        assert!(KeyPath::parse("a..b").is_err());
        assert_eq!(
            key.lookup(&table("[roles.\"my role\"]\nmodel = \"m\"")),
            Some(&Value::String("m".into()))
        );
    }

    #[test]
    fn files_record_the_location_of_every_key() {
        let text = "top = 1\n\n[roles.default]\nmodel = \"m\"\n";
        let data = LayerData::from_toml(Layer::Project, "p.toml", text).expect("parses");
        let at = |key: &str| match data.source_of(&KeyPath::parse(key).expect("key")).origin {
            Origin::File { location, .. } => location,
            other => panic!("unexpected origin {other:?}"),
        };
        assert_eq!(at("top"), Some(Location { line: 1, column: 1 }));
        assert_eq!(at("roles.default"), Some(Location { line: 3, column: 8 }));
        assert_eq!(
            at("roles.default.model"),
            Some(Location { line: 4, column: 1 })
        );
    }

    #[test]
    fn parse_errors_name_the_file_and_line() {
        let err =
            LayerData::from_toml(Layer::User, "u.toml", "a = 1\nb = \n").expect_err("invalid");
        let ConfigError::Parse { path, location, .. } = &err else {
            panic!("unexpected error {err:?}");
        };
        assert_eq!(path, Path::new("u.toml"));
        assert_eq!(location.line, 2);
        assert!(err.to_string().starts_with("u.toml:2:"), "{err}");
    }

    #[test]
    fn env_vars_map_to_keys() {
        let data = LayerData::from_env([
            ("VERONA_PERMISSIONS__DEFAULT_MODE", "ask"),
            ("VERONA_ROLES__MAIN__MAX_TOKENS", "4096"),
            ("VERONA_HOME", "/somewhere"),
            ("VERONA_LOG", "trace"),
            (LOG_PRIVATE_ENV_VAR, "1"),
            ("VERONA_PROXY", "/run/egress.sock"),
            ("PATH", "/bin"),
            ("VERONA_BAD____KEY", "x"),
        ]);
        assert_eq!(
            data.values(),
            &table("permissions.default_mode = \"ask\"\nroles.main.max_tokens = 4096")
        );
        assert_eq!(
            data.source_of(&KeyPath::parse("roles.main.max_tokens").expect("key"))
                .origin,
            Origin::Env {
                var: "VERONA_ROLES__MAIN__MAX_TOKENS".into()
            }
        );
        assert_eq!(data.warnings().len(), 1);
    }

    #[test]
    fn flags_parse_values_and_later_flags_win() {
        let data = LayerData::from_flags(["a.b=true", "a.c=[1, 2]", "a.d=plain text", "a.b=false"])
            .expect("valid flags");
        assert_eq!(
            data.values(),
            &table("a.b = false\na.c = [1, 2]\na.d = \"plain text\"")
        );
        assert_eq!(
            data.source_of(&KeyPath::parse("a.b").expect("key")).origin,
            Origin::Flag {
                text: "a.b=false".into()
            }
        );
        assert!(LayerData::from_flags(["no-equals"]).is_err());
        assert!(LayerData::from_flags(["a..b=1"]).is_err());
    }

    #[test]
    fn overrides_split_at_the_first_equals_that_ends_a_key() {
        let (key, value) = parse_override(r#" roles."my role".model = a=b "#).expect("valid");
        assert_eq!(key.segments(), ["roles", "my role", "model"]);
        assert_eq!(value, " a=b ");
        let (key, value) = parse_override("a.'b.c'=").expect("an empty value is allowed");
        assert_eq!(key.segments(), ["a", "b.c"]);
        assert_eq!(value, "");

        // A quoted segment can hold `=`. The value is everything after the
        // first `=` whose left side is a complete key.
        for (text, segments, expected) in [
            ("a.b=c=d", &["a", "b"][..], "c=d"),
            (r#"roles."a=b".model=x"#, &["roles", "a=b", "model"], "x"),
            (r#"a."b=c".d = 1=2 "#, &["a", "b=c", "d"], " 1=2 "),
            (r#""a=b=c"=d"#, &["a=b=c"], "d"),
            (r#""a\"=b"=c"#, &["a\"=b"], "c"),
            ("'=' = =", &["="], " ="),
        ] {
            let (key, value) = parse_override(text).unwrap_or_else(|err| panic!("{text}: {err}"));
            assert_eq!(key.segments(), segments, "{text}");
            assert_eq!(value, expected, "{text}");
        }

        let message = |text: &str| match parse_override(text) {
            Err(ConfigError::InvalidOverride { text: t, message }) if t == text => message,
            other => panic!("{text}: unexpected result {other:?}"),
        };
        assert_eq!(message("no-equals"), "expected `key=value`");
        // Without a key, the message is the key error for the text before
        // the first `=`.
        for (text, before) in [
            ("a b=x", "a b"),
            ("a b=c=d", "a b"),
            (" =x", " "),
            ("=x", ""),
            ("a..b=1", "a..b"),
            (r#""a=b""#, r#""a"#),
            (r#"a."b=c=d"#, r#"a."b"#),
        ] {
            assert_eq!(
                message(text),
                KeyPath::parse(before).expect_err("not a key").to_string(),
                "{text}"
            );
        }
        assert_eq!(
            LayerData::from_flags(["a b=x"])
                .expect_err("invalid flag")
                .to_string(),
            parse_override("a b=x").expect_err("invalid").to_string()
        );
    }

    #[test]
    fn parsed_overrides_keep_the_key_as_written() {
        let parsed = Override::parse(" roles.'a=b'.model = c=d").expect("valid");
        assert_eq!(parsed.key().segments(), ["roles", "a=b", "model"]);
        assert_eq!(parsed.written_key(), "roles.'a=b'.model");
        assert_eq!(parsed.value(), " c=d");
        assert_eq!(parsed.to_string(), "roles.'a=b'.model= c=d");
        assert_eq!(
            " roles.'a=b'.model = c=d"
                .parse::<Override>()
                .expect("valid"),
            parsed
        );
        for text in ["no-equals", "a b=x", r#""a=b""#] {
            assert_eq!(
                Override::parse(text).expect_err("invalid").to_string(),
                parse_override(text).expect_err("invalid").to_string(),
            );
        }

        // An override without whitespace around its key sets the same values
        // with the same origin, parsed or given as text.
        let texts = [
            "a.b=c=d",
            "roles.'a=b'.model=x",
            "p={a=1, b={c=2}}",
            "p.a= 3",
        ];
        let mut parsed = LayerData::empty_flags();
        for text in texts {
            parsed.push_override(&Override::parse(text).expect("valid"));
        }
        let given = LayerData::from_flags(texts).expect("valid flags");
        assert_eq!(parsed.values(), given.values());
        assert_eq!(parsed.key_origins, given.key_origins);
        assert_eq!(
            parsed.values(),
            &table("a.b = \"c=d\"\nroles.'a=b'.model = \"x\"\np = { a = 3, b = { c = 2 } }")
        );
        assert_eq!(
            parsed.source_of(&KeyPath::new(["roles", "a=b", "model"])),
            Source {
                layer: Layer::Flags,
                origin: Origin::Flag {
                    text: "roles.'a=b'.model=x".into()
                },
            }
        );
    }

    #[test]
    fn inline_table_overrides_attribute_every_leaf() {
        let data = LayerData::from_flags(["p={a=1, b={c=2}}", "p.a=3"]).expect("valid flags");
        let origin = |key: &str| data.source_of(&KeyPath::parse(key).expect("key")).origin;
        let first = Origin::Flag {
            text: "p={a=1, b={c=2}}".into(),
        };
        assert_eq!(origin("p.b.c"), first);
        assert_eq!(origin("p.b"), first);
        assert_eq!(
            origin("p.a"),
            Origin::Flag {
                text: "p.a=3".into()
            }
        );
    }

    #[test]
    fn a_later_override_replaces_a_scalar_with_a_table() {
        let data = LayerData::from_flags(["a=1", "a.b=2"]).expect("valid flags");
        assert_eq!(data.values(), &table("a.b = 2"));
    }

    #[test]
    fn key_at_offset_finds_the_innermost_key() {
        let text = "{ x = 1, a = { b = { c = 2 } } }";
        let at = |part: &str| key_at_offset(text, text.find(part).expect("present"));
        assert_eq!(at("2"), Some(KeyPath::new(["a", "b", "c"])));
        assert_eq!(at("{ c"), Some(KeyPath::new(["a", "b"])));
        assert_eq!(at("1"), Some(KeyPath::new(["x"])));
        assert_eq!(at("{ x"), None);
    }
}
