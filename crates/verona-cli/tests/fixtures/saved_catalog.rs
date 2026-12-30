//! A model catalog that an earlier `verona models refresh` saved (#1265).

use serde_json::Value;
use std::{path::Path, time::UNIX_EPOCH};
use verona_catalog::{
    refresh::CatalogCache,
    snapshot::{SNAPSHOT_CHANGED, SNAPSHOT_JSON},
};
use verona_config::paths::StorageLayout;
use verona_types::time::Timestamp;

/// The latest time of a saved catalog that is older than the bundled one.
pub(super) const OLDER: Timestamp = Timestamp::from_millis(SNAPSHOT_CHANGED.as_millis() - 1);

/// The bundled feed without one of its models.
pub(super) fn feed_without(provider: &str, model: &str) -> Value {
    let mut feed: Value = serde_json::from_str(SNAPSHOT_JSON).expect("bundled feed");
    feed[provider]["models"]
        .as_object_mut()
        .expect("models by id")
        .remove(model)
        .expect("the bundled feed has the model");
    feed
}

/// Saves `text` where a refresh does, below the `VERONA_HOME` directory
/// `home`, as if that refresh had run at `at`.
pub(super) fn save(home: &Path, text: &str, at: Timestamp) {
    let file = CatalogCache::new(StorageLayout::under_home(home).cache_dir()).file();
    std::fs::create_dir_all(file.parent().expect("cache directory")).expect("create cache");
    std::fs::write(&file, text).expect("save catalog");
    std::fs::File::options()
        .write(true)
        .open(file)
        .and_then(|file| {
            file.set_modified(UNIX_EPOCH + at.saturating_duration_since(Timestamp::UNIX_EPOCH))
        })
        .expect("date the saved catalog");
}
