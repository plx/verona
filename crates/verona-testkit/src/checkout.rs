//! The config root of a test's own directory. Owned by #770.

use std::path::Path;

use verona_types::ConfigRoot;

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
