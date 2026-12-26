//! The path that a file or directory has once every link is followed. Owned
//! by #917.

use std::{
    io,
    path::{Path, PathBuf},
};

/// The path of a file or directory that was there when it was resolved:
/// absolute, without `.` or `..`, and with every symbolic link followed.
///
/// It describes that moment. Somebody can move the file or put a link in its
/// place afterwards.
///
/// Only this crate makes one, and only by asking the file system. So a function
/// that takes one cannot be given a path that nobody resolved. The one error
/// in this example is the type of the argument:
///
/// ```compile_fail,E0308
/// use std::path::PathBuf;
/// use verona_config::{boundary::PathBoundary, canonical::CanonicalPath};
/// fn scan(directory: &CanonicalPath) {}
///
/// let given: PathBuf = std::env::temp_dir();
/// let boundary = PathBoundary::resolve(&given)?;
/// scan(&given); // error: expected `&CanonicalPath`
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// The same code with the resolved path compiles:
///
/// ```
/// use std::path::PathBuf;
/// use verona_config::{boundary::PathBoundary, canonical::CanonicalPath};
/// fn scan(directory: &CanonicalPath) {}
///
/// let given: PathBuf = std::env::temp_dir();
/// let boundary = PathBoundary::resolve(&given)?;
/// scan(boundary.path());
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CanonicalPath(PathBuf);

impl CanonicalPath {
    /// Resolves `path`, following links. A relative path is resolved against
    /// the working directory of the process.
    ///
    /// # Errors
    ///
    /// Returns the I/O error when `path` cannot be resolved, including when it
    /// does not exist.
    pub(crate) fn resolve(path: &Path) -> io::Result<Self> {
        path.canonicalize().map(Self)
    }

    /// Whether this is `directory` or is somewhere below it. Both paths have
    /// their links followed, so comparing the names is enough.
    #[must_use]
    pub fn is_within(&self, directory: &Self) -> bool {
        self.0.starts_with(&directory.0)
    }

    /// The path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// The path as a `PathBuf`, which no longer says that it is canonical.
    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl AsRef<Path> for CanonicalPath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn two_spellings_of_a_directory_are_one_path() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("directory");
        fs::create_dir_all(directory.join("sub")).unwrap();
        let direct = CanonicalPath::resolve(&directory).unwrap();
        let roundabout = CanonicalPath::resolve(&directory.join("sub/..")).unwrap();
        assert_eq!(direct, roundabout);
        #[cfg(unix)]
        {
            let link = temp.path().join("link");
            std::os::unix::fs::symlink(&directory, &link).unwrap();
            assert_eq!(CanonicalPath::resolve(&link).unwrap(), direct);
        }

        let missing = CanonicalPath::resolve(&directory.join("missing")).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_path_is_within_itself_and_the_directories_above_it() {
        let temp = tempfile::tempdir().unwrap();
        for name in ["one/sub", "one-more"] {
            fs::create_dir_all(temp.path().join(name)).unwrap();
        }
        let resolve = |name| CanonicalPath::resolve(&temp.path().join(name)).unwrap();
        let one = resolve("one");
        assert!(one.is_within(&one));
        assert!(resolve("one/sub").is_within(&one));
        assert!(!one.is_within(&resolve("one/sub")));
        // This name starts with the other one, as text.
        assert!(!resolve("one-more").is_within(&one));
    }
}
