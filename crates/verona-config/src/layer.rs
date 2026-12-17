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
//! [`RESERVED_ENV_VARS`], which other parts of Verona read directly. The rest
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

use crate::load::{ConfigError, Warning, WarningKind};

/// The prefix of environment variables that set configuration keys.
pub const ENV_PREFIX: &str = "VERONA_";

/// Separates path segments in an environment variable name.
pub const ENV_SEPARATOR: &str = "__";

/// `VERONA_*` variables that are not configuration keys.
///
/// `VERONA_HOME` relocates Verona's storage (#69) and `VERONA_LOG` sets the
/// log filter. `VERONA_PROFILE` selects a configuration profile. These names
/// are omitted from ordinary configuration values.
pub const RESERVED_ENV_VARS: &[&str] = &["VERONA_HOME", "VERONA_LOG", crate::load::PROFILE_ENV];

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
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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
        /// The override as it was given, such as `model.effort=high`, or
        /// empty for the layer as a whole.
        text: String,
    },
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Builtin => f.write_str("built-in default"),
            Self::File {
                path,
                location: Some(location),
            } => write!(f, "{}:{location}", path.display()),
            Self::File {
                path,
                location: None,
            } => write!(f, "{}", path.display()),
            Self::Env { var } => write!(f, "environment variable {var}"),
            Self::Flag { text } if text.is_empty() => f.write_str("command-line overrides"),
            Self::Flag { text } => write!(f, "command-line override `{text}`"),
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

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({} layer)", self.origin, self.layer)
    }
}

/// A path to a key, such as `roles.default.model`.
///
/// The empty path names the whole configuration. Displayed in TOML dotted
/// key syntax, with segments quoted when they need it.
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
            write!(f, "{}", toml_edit::Key::new(segment.as_str()))?;
        }
        Ok(())
    }
}

/// The values one layer contributes, and where each key came from.
#[derive(Debug, Clone)]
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
        read_text(path)?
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
            .map(|(k, v)| (k.into(), v.into()))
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
    /// key wins.
    ///
    /// # Errors
    ///
    /// [`ConfigError::InvalidOverride`] when an override has no `=` or its
    /// key is not a TOML dotted key.
    pub fn from_flags<I, S>(flags: I) -> Result<Self, ConfigError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut data = Self::empty(
            Layer::Flags,
            Origin::Flag {
                text: String::new(),
            },
        );
        for flag in flags {
            let text = flag.as_ref();
            let (key, raw) = parse_override(text)?;
            data.set(
                key,
                parse_override_value(raw),
                Origin::Flag {
                    text: text.to_owned(),
                },
            );
        }
        Ok(data)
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
        let source = self.source_of(&key);
        match self.values.remove("profile") {
            None => Ok(None),
            Some(Value::String(name)) if !name.is_empty() => Ok(Some(name)),
            Some(_) => Err(ConfigError::Invalid {
                key,
                at: Some(source),
                message: "expected a nonempty profile name".into(),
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
        let invalid = |key: KeyPath, message: &str| ConfigError::Invalid {
            at: Some(self.source_of(&key)),
            key,
            message: message.into(),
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
/// The key is everything before the first `=`, parsed with
/// [`KeyPath::parse`]. A quoted segment can hold spaces or dots, as in
/// `roles."my role".model=fast`, but not `=`. The value is everything after
/// the first `=`, as written and untrimmed. [`LayerData::from_flags`] reads
/// each override with this function, and then interprets the value as the
/// module documentation describes.
///
/// ```
/// use verona_config::layer::{KeyPath, parse_override};
///
/// let (key, value) = parse_override(r#"roles."my role".model= fast"#)?;
/// assert_eq!(key, KeyPath::new(["roles", "my role", "model"]));
/// assert_eq!(value, " fast");
/// assert!(parse_override("roles.main.model").is_err());
/// # Ok::<(), verona_config::load::ConfigError>(())
/// ```
///
/// # Errors
///
/// [`ConfigError::InvalidOverride`] when `text` has no `=` or its key is not
/// a TOML dotted key.
pub fn parse_override(text: &str) -> Result<(KeyPath, &str), ConfigError> {
    let invalid = |message: String| ConfigError::InvalidOverride {
        text: text.to_owned(),
        message,
    };
    let (key, raw) = text
        .split_once('=')
        .ok_or_else(|| invalid("expected `key=value`".to_owned()))?;
    let key = KeyPath::parse(key).map_err(|err| invalid(err.to_string()))?;
    Ok((key, raw))
}

pub(crate) fn read_text(path: &Path) -> Result<Option<String>, ConfigError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(ConfigError::Io {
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

/// The path of the innermost key in `text` whose key or value contains the
/// byte `offset`, relative to the document root. Used to turn a
/// deserialization error's span back into a key.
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
    let parsed = DeTable::parse(text).ok()?;
    search(parsed.get_ref(), offset).map(KeyPath)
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
    fn overrides_split_at_the_first_equals_and_parse_the_key() {
        let (key, value) = parse_override(r#" roles."my role".model = a=b "#).expect("valid");
        assert_eq!(key.segments(), ["roles", "my role", "model"]);
        assert_eq!(value, " a=b ");
        let (key, value) = parse_override("a.'b.c'=").expect("an empty value is allowed");
        assert_eq!(key.segments(), ["a", "b.c"]);
        assert_eq!(value, "");

        let message = |text: &str| match parse_override(text) {
            Err(ConfigError::InvalidOverride { text: t, message }) if t == text => message,
            other => panic!("{text}: unexpected result {other:?}"),
        };
        assert_eq!(message("no-equals"), "expected `key=value`");
        for text in ["a b=x", " =x", "=x", "a..b=1", r#"a."b=c".d=1"#] {
            assert!(message(text).starts_with("invalid key `"), "{text}");
        }
        assert_eq!(
            LayerData::from_flags(["a b=x"])
                .expect_err("invalid flag")
                .to_string(),
            parse_override("a b=x").expect_err("invalid").to_string()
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
        let text = "x = 1\n[a]\nb = { c = 2 }\n";
        let offset = text.find('2').expect("present");
        assert_eq!(
            key_at_offset(text, offset),
            Some(KeyPath::new(["a", "b", "c"]))
        );
        assert_eq!(key_at_offset(text, 4), Some(KeyPath::new(["x"])));
    }
}
