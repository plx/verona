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
//! # fn watch(root: &verona_types::ConfigRoot) -> Result<(), verona_config::load::ConfigError> {
//! let mut watch = ConfigWatcher::new(Loader::new().project_root(root))?;
//! let change = watch.wait_for_change()?;
//! for key in change.keys {
//!     println!("changed {key}");
//! }
//! # Ok(())
//! # }
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use toml::Value;

use crate::layer::{KeyPath, Layer, LayerData, read_text};
use crate::load::{Config, ConfigError, Loader};
use verona_types::error::ErrorChain;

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
    observed: Option<Vec<Option<String>>>,
    last_error: Option<String>,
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
            observed: Some(observed),
            last_error: None,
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
        self.observe(read(&self.files))
    }

    fn observe(&mut self, sample: Snapshot) -> Result<Option<ConfigChange>, ConfigError> {
        let files = match sample {
            Ok(files) => files,
            Err(error) => {
                self.observed = None;
                return self.failure(error);
            }
        };
        if self.observed.as_ref() == Some(&files) {
            return Ok(None);
        }
        let next = load(&self.loader, &self.files, &files);
        self.observed = Some(files);
        let next = match next {
            Ok(config) => config,
            Err(error) => return self.failure(error),
        };
        self.last_error = None;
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

    fn failure(&mut self, error: ConfigError) -> Result<Option<ConfigChange>, ConfigError> {
        let detail = ErrorChain::new(&error).to_string();
        if self.last_error.as_ref() == Some(&detail) {
            return Ok(None);
        }
        self.last_error = Some(detail);
        Err(error)
    }

    /// Wait for the next update. Two matching samples 250 ms apart confirm
    /// an edit, so a brief truncation during an in-place rewrite is coalesced.
    ///
    /// # Errors
    ///
    /// Reports a new failure as [`Self::poll`] does. A subsequent call
    /// continues watching the same paths.
    pub fn wait_for_change(&mut self) -> Result<ConfigChange, ConfigError> {
        self.wait_with(|| std::thread::sleep(Duration::from_millis(250)))
    }

    fn wait_with(&mut self, mut tick: impl FnMut()) -> Result<ConfigChange, ConfigError> {
        let mut previous = read(&self.files);
        loop {
            tick();
            let next = read(&self.files);
            let stable = match (&previous, &next) {
                (Ok(a), Ok(b)) => a == b,
                (Err(a), Err(b)) => {
                    ErrorChain::new(a).to_string() == ErrorChain::new(b).to_string()
                }
                _ => false,
            };
            if stable && let Some(event) = self.observe(previous)? {
                return Ok(event);
            }
            previous = next;
        }
    }
}

type Snapshot = Result<Vec<Option<String>>, ConfigError>;

fn read(files: &[(Layer, PathBuf)]) -> Snapshot {
    files
        .iter()
        .map(|(layer, path)| read_text(*layer, path))
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn blocking_watch_waits_for_the_completed_in_place_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[profiles.fast.sample]\nlimit=10").unwrap();
        let mut watcher =
            ConfigWatcher::new(Loader::new().user_file(&path).profile("fast")).unwrap();

        // Observe truncation, then model the writer finishing before the next sample.
        let rewrite = |watcher: &mut ConfigWatcher, contents: &str| {
            fs::write(&path, "").unwrap();
            let mut ticks = 0;
            watcher.wait_with(|| {
                ticks += 1;
                assert!(ticks <= 2, "a stable edit should be delivered");
                if ticks == 1 {
                    fs::write(&path, contents).unwrap();
                }
            })
        };
        let error = rewrite(&mut watcher, "[broken").unwrap_err();
        assert!(error.to_string().contains("unclosed table"));
        let limit = KeyPath::parse("sample.limit").unwrap();
        assert_eq!(
            watcher.current().get(&limit).unwrap().as_integer(),
            Some(10)
        );
        let change = rewrite(&mut watcher, "[profiles.fast.sample]\nlimit=20").unwrap();
        assert_eq!(change.effective_keys, [limit]);
        fs::remove_file(path).unwrap();
    }
}
