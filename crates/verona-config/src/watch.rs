//! Observe changes to effective layered configuration (#192).
//!
//! [`ConfigWatcher`] samples the configured file paths, including paths that
//! do not exist yet. Byte snapshots detect atomic replacement, same-length
//! edits and removal. A malformed edit leaves the last valid configuration
//! available. Environment variables, flags and the selected profile come from
//! the loader that started the watch.
//!
//! ```no_run
//! use verona_config::{load::Loader, watch::ConfigWatcher};
//!
//! let mut watch = ConfigWatcher::new(Loader::new().project_root("."))?;
//! let change = watch.wait_for_change()?;
//! for key in change.keys {
//!     println!("changed {key}");
//! }
//! # Ok::<(), verona_config::load::ConfigError>(())
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use toml::Value;

use crate::layer::{KeyPath, Layer, LayerData, read_text};
use crate::load::{Config, ConfigError, Loader};

/// A single observed update to values in the selected configuration layers.
/// The sorted paths identify added, removed and changed leaves. The new
/// configuration is available from [`ConfigWatcher::current`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigChange {
    /// Paths changed in any selected layer, including lower layers that
    /// a consumer may read independently for their authority. Arrays count
    /// as a single leaf.
    pub keys: Vec<KeyPath>,
    /// The subset whose merged values or winning layers changed.
    pub effective_keys: Vec<KeyPath>,
}

/// Watches the loader's files. Consumers may poll from their own event
/// loop or block until one effective change arrives.
pub struct ConfigWatcher {
    loader: Loader,
    files: Vec<(Layer, PathBuf)>,
    observed: Vec<Option<String>>,
    read_error: Option<String>,
    current: Config,
}

impl fmt::Debug for ConfigWatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigWatcher")
            .field("files", &self.files)
            .finish_non_exhaustive()
    }
}

impl ConfigWatcher {
    /// Read the initial snapshot and begin watching its paths.
    ///
    /// # Errors
    ///
    /// Returns the loader's I/O, parsing or configuration error when the
    /// initial configuration cannot be read.
    pub fn new(loader: Loader) -> Result<Self, ConfigError> {
        let files = loader.files();
        let observed = read(&files)?;
        let current = load(&loader, &files, &observed)?;
        Ok(Self {
            loader,
            files,
            observed,
            read_error: None,
            current,
        })
    }

    /// The most recent valid configuration, including current provenance.
    #[must_use]
    pub const fn current(&self) -> &Config {
        &self.current
    }

    /// Sample all paths once. Formatting-only edits produce no event, while
    /// source positions still update when lines move.
    ///
    /// # Errors
    ///
    /// Reports a new read or configuration failure once. Polling can resume
    /// after the problem is corrected.
    pub fn poll(&mut self) -> Result<Option<ConfigChange>, ConfigError> {
        let files = match read(&self.files) {
            Ok(files) => files,
            Err(error) => {
                let detail = error.to_string();
                if self.read_error.as_deref() == Some(detail.as_str()) {
                    return Ok(None);
                }
                self.read_error = Some(detail);
                return Err(error);
            }
        };
        self.read_error = None;
        if files == self.observed {
            return Ok(None);
        }
        self.observed = files;
        let next = load(&self.loader, &self.files, &self.observed)?;
        let effective_keys = changed_keys(&self.current, &next);
        let mut keys = changed_layer_keys(&self.current, &next);
        keys.extend(effective_keys.iter().cloned());
        let keys: Vec<_> = keys.into_iter().collect();
        self.current = next;
        Ok((!keys.is_empty()).then_some(ConfigChange {
            keys,
            effective_keys,
        }))
    }

    /// Wait for the next effective update, sampling files every 250 ms.
    ///
    /// # Errors
    ///
    /// Reports a new failure as [`Self::poll`] does. A subsequent call
    /// continues watching the same paths.
    pub fn wait_for_change(&mut self) -> Result<ConfigChange, ConfigError> {
        loop {
            if let Some(event) = self.poll()? {
                return Ok(event);
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

fn read(files: &[(Layer, PathBuf)]) -> Result<Vec<Option<String>>, ConfigError> {
    files.iter().map(|(_, path)| read_text(path)).collect()
}

fn load(
    loader: &Loader,
    files: &[(Layer, PathBuf)],
    texts: &[Option<String>],
) -> Result<Config, ConfigError> {
    let layers = files
        .iter()
        .zip(texts)
        .filter_map(|((layer, path), text)| {
            text.as_ref()
                .map(|text| LayerData::from_toml(*layer, path, text))
        })
        .collect::<Result<Vec<_>, _>>()?;
    loader.load_files(layers)
}

fn changed_keys(before: &Config, after: &Config) -> Vec<KeyPath> {
    let root = KeyPath::root();
    let keys: BTreeSet<_> = before
        .provenance_under(&root)
        .chain(after.provenance_under(&root))
        .map(|(key, _)| key)
        .collect();
    keys.into_iter()
        .filter(|key| {
            let (Some(old), Some(new)) = (before.provenance(key), after.provenance(key)) else {
                return true;
            };
            old.effective.layer != new.effective.layer
                || !before
                    .get(key)
                    .zip(after.get(key))
                    .is_some_and(|(a, b)| same_value(a, b))
        })
        .cloned()
        .collect()
}

fn changed_layer_keys(before: &Config, after: &Config) -> BTreeSet<KeyPath> {
    fn leaves<'a>(
        piece: (Layer, usize),
        prefix: &KeyPath,
        table: &'a toml::Table,
        out: &mut BTreeMap<((Layer, usize), KeyPath), &'a Value>,
    ) {
        for (key, value) in table {
            let path = prefix.child(key);
            match value {
                Value::Table(children) if !children.is_empty() => {
                    leaves(piece, &path, children, out);
                }
                _ => {
                    out.insert((piece, path), value);
                }
            }
        }
    }
    fn values(config: &Config) -> BTreeMap<((Layer, usize), KeyPath), &Value> {
        let mut result = BTreeMap::new();
        for layer in config.layers() {
            for (index, piece) in layer.contributions().iter().enumerate() {
                leaves(
                    (layer.layer(), index),
                    &KeyPath::root(),
                    piece.values(),
                    &mut result,
                );
            }
        }
        result
    }
    let old = values(before);
    let new = values(after);
    old.keys()
        .chain(new.keys())
        .filter(|key| {
            !old.get(*key)
                .zip(new.get(*key))
                .is_some_and(|(a, b)| same_value(a, b))
        })
        .map(|(_, key)| key.clone())
        .collect()
}

// TOML permits NaN anywhere, including inside arrays of inline tables. A
// parsed NaN ordinarily compares unequal to itself, even in unedited files.
fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Float(a), Value::Float(b)) if a.is_nan() && b.is_nan() => true,
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_value(a, b))
        }
        (Value::Table(a), Value::Table(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| same_value(a, b)))
        }
        _ => a == b,
    }
}
