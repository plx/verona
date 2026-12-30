//! Project roots for the config and role integration tests (#1041).

use std::{fs, path::Path};

use tempfile::TempDir;
use verona_config::load::PROJECT_DIR;

/// Start with an empty project config directory under the caller's
/// `CARGO_TARGET_TMPDIR`. Dropping the guard removes the entire project.
pub(super) fn scratch(parent: &str) -> TempDir {
    let dir = tempfile::tempdir_in(parent).expect("create scratch directory");
    fs::create_dir(dir.path().join(PROJECT_DIR)).expect("create project config directory");
    dir
}

/// Identify the failing layer by its path without printing the file contents.
pub(super) fn write(path: &Path, text: &str) {
    fs::write(path, text)
        .unwrap_or_else(|error| panic!("write config file {}: {error}", path.display()));
}
