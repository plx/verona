//! Directories for tests of the config root. Owned by #770.

use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

use verona_types::ConfigRoot;
#[cfg(unix)]
use verona_types::layout::GIT_MARKER;

/// Takes `dir` for the config root, whether or not a repository encloses it.
/// `verona_instructions::config_root` finds the one that a session uses.
///
/// # Panics
///
/// If `dir` is relative.
#[expect(
    clippy::expect_used,
    reason = "a test names its directory by an absolute path"
)]
#[must_use]
pub fn config_root(dir: &Path) -> ConfigRoot {
    ConfigRoot::new(
        dir.to_owned()
            .try_into()
            .expect("the directory has an absolute path"),
    )
}

/// Creates a directory below `parent` where looking for a `.git` entry fails,
/// and returns its canonical path. The path is as long as the system allows,
/// so the one of an entry in it is too long. Missing permission would not do,
/// because root needs none (#1482).
///
/// # Panics
///
/// If the directory cannot be created.
#[cfg(unix)]
#[expect(
    clippy::expect_used,
    reason = "a test cannot go on without its directory"
)]
#[must_use]
pub fn dir_without_git_lookup(parent: &Path) -> PathBuf {
    // `PATH_MAX`, which counts the NUL at the end.
    let limit = if cfg!(target_vendor = "apple") {
        1024
    } else {
        4096
    };
    let mut dir = parent.canonicalize().expect("the parent exists");
    // A `/` and the entry's name then make one byte more than the limit.
    let left = |dir: &Path| limit - GIT_MARKER.len() - dir.as_os_str().len();
    // One name has at most 255 bytes.
    while left(&dir) > 202 {
        dir.push("d".repeat(200));
    }
    dir.push("d".repeat(left(&dir) - 1));
    std::fs::create_dir_all(&dir).expect("create the directory");
    dir
}
