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

/// The absolute path of a file in the calling package, such as a fixture that
/// a child process opens from another working directory.
///
/// Cargo compiles tests with an absolute `CARGO_MANIFEST_DIR`. Bazel compiles
/// them in a sandbox that is gone when they run, so its value is relative to
/// the directory that the test starts in.
///
/// ```
/// let manifest = verona_testkit::package_path!("Cargo.toml");
/// assert!(std::path::Path::new(&manifest).is_absolute());
/// ```
///
/// # Panics
///
/// If the test's working directory cannot be read or is not UTF-8.
#[macro_export]
macro_rules! package_path {
    ($path:expr) => {
        $crate::checkout::absolute(concat!(env!("CARGO_MANIFEST_DIR"), "/", $path))
    };
}

/// The absolute path of a binary that Cargo or Bazel built for the calling
/// integration test. See [`package_path!`].
///
/// # Panics
///
/// If the test's working directory cannot be read or is not UTF-8.
#[macro_export]
macro_rules! binary_path {
    ($name:literal) => {
        $crate::checkout::absolute(env!(concat!("CARGO_BIN_EXE_", $name)))
    };
}

/// Resolves a path that the compiler embedded against the test's directory.
#[doc(hidden)]
#[expect(
    clippy::expect_used,
    reason = "a test cannot find its files without its working directory"
)]
#[must_use]
pub fn absolute(path: &str) -> String {
    std::path::absolute(path)
        .expect("the test's working directory is readable")
        .into_os_string()
        .into_string()
        .expect("the test's working directory is UTF-8")
}

/// The Python that a test starts, as a program name or an absolute path.
///
/// Under Bazel this is the pinned interpreter, and the test's target lists
/// `//bazel/python` in its data. Under Cargo it is the `python3` on `PATH`.
/// Pass it on as it is, since a test can clear the environment of the program
/// that it starts.
///
/// # Panics
///
/// If the Bazel target does not list `//bazel/python`.
#[must_use]
pub fn python() -> String {
    // Only Bazel compiles a relative directory in. See `package_path!`.
    if Path::new(env!("CARGO_MANIFEST_DIR")).is_absolute() {
        return "python3".into();
    }
    let python = absolute("bazel/python/python3");
    assert!(
        Path::new(&python).exists(),
        "add //bazel/python to the data of this test's target"
    );
    python
}
