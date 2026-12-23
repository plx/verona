//! [`NormalizedPath`], a path with its `.` and `..` components removed.
//!
//! Owned by #757: Fold small duplicated helpers into one home.
//!
//! Two crates compare paths as they are spelled, before anything touches the
//! file system: `verona-exec` confines a file operation to its roots, and the
//! matcher in `verona-permissions` holds a path against its rules. Both must
//! read `a/../b` the same way, so both build this type.
//!
//! # Rules
//!
//! - Never touch the file system here. A normalized path says nothing about
//!   what exists or where a symbolic link leads. A policy that must know
//!   drives [`LinkWalk`](crate::links::LinkWalk).
//! - Drop a `..` at the root of an absolute path, and keep one at the start
//!   of a relative path. Dropping the second would move the path into the
//!   directory it is read from.

use std::path::{Component, Path, PathBuf};

/// A path without `.` components, and without a `..` that a component before
/// it could absorb.
///
/// Its text has no extra separators either, so a pattern can match it as it is
/// written.
///
/// It may be relative. A relative path keeps the `..` components it starts
/// with, and one that folds away completely, such as `a/..`, is empty.
///
/// It is only a spelling. `link/..` becomes the directory that holds `link`,
/// which is not where the operating system goes when `link` is a symbolic
/// link.
///
/// ```
/// use std::path::Path;
/// use verona_types::NormalizedPath;
///
/// let path = NormalizedPath::new("/work/./repo/../notes.md");
/// assert_eq!(path.as_path(), Path::new("/work/notes.md"));
/// ```
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NormalizedPath(PathBuf);

impl NormalizedPath {
    /// Whether the file systems that this host uses by default take `SECRETS`
    /// and `secrets` for the same name, as those of macOS and Windows do.
    ///
    /// This is the default for every policy that holds a path against
    /// patterns, so that they agree (#1296). It says nothing about one volume.
    pub const HOST_IGNORES_CASE: bool = cfg!(any(target_os = "macos", target_os = "windows"));

    /// Removes `.` and `..` components from a path without touching any file
    /// system.
    ///
    /// A `..` that would climb above the start of an absolute path is dropped,
    /// as the operating system does. A `..` at the start of a relative path is
    /// kept.
    #[must_use]
    pub fn new(path: impl AsRef<Path>) -> Self {
        let mut out = PathBuf::new();
        for component in path.as_ref().components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => match out.components().next_back() {
                    Some(Component::Normal(_)) => {
                        out.pop();
                    }
                    Some(Component::RootDir | Component::Prefix(_)) => {}
                    Some(Component::ParentDir | Component::CurDir) | None => {
                        out.push(component.as_os_str());
                    }
                },
                Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                    out.push(component.as_os_str());
                }
            }
        }
        Self(out)
    }

    /// The path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// The path as a `PathBuf`, which no longer says that it is normalized.
    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl AsRef<Path> for NormalizedPath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn lexical_normalization() {
        let table = [
            ("/a/b/../c", "/a/c"),
            ("/a/./b/", "/a/b"),
            ("/../a", "/a"),
            ("/a/../../b", "/b"),
            ("a/../../b", "../b"),
            ("../../a", "../../a"),
            ("../a/./b/..", "../a"),
            ("./a", "a"),
            ("a/..", ""),
            ("", ""),
        ];
        for (input, expected) in table {
            let normalized = NormalizedPath::new(input);
            assert_eq!(normalized.as_path(), Path::new(expected), "{input}");
            assert_spelled_in_full(&normalized);
        }
    }

    /// Checks the text of the path, which the matcher holds against its
    /// patterns. `Path`'s own equality and `components` skip a `.` and a
    /// repeated separator inside a path, and a separator at its end.
    fn assert_spelled_in_full(path: &NormalizedPath) {
        let respelled: PathBuf = path.as_path().components().collect();
        assert_eq!(path.as_path().as_os_str(), respelled.as_os_str());
    }

    /// Relative and absolute paths that are mostly `.`, `..` and repeated
    /// names, with empty components between some slashes.
    fn paths() -> impl Strategy<Value = PathBuf> {
        let component = prop_oneof![
            Just("."),
            Just(".."),
            Just(""),
            Just("a"),
            Just("b"),
            Just("..."),
            Just(".hidden"),
        ];
        (any::<bool>(), prop::collection::vec(component, 0..12)).prop_map(
            |(absolute, components)| {
                let root = if absolute { "/" } else { "" };
                PathBuf::from(format!("{root}{}", components.join("/")))
            },
        )
    }

    proptest! {
        #[test]
        fn no_component_is_left_to_fold(path in paths()) {
            let normalized = NormalizedPath::new(&path);
            let mut may_climb = true;
            for component in normalized.as_path().components() {
                match component {
                    Component::CurDir => prop_assert!(false, "{normalized:?} has a `.`"),
                    Component::ParentDir => {
                        prop_assert!(may_climb, "{normalized:?} has a `..` to fold");
                    }
                    Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                        may_climb = false;
                    }
                }
            }
            assert_spelled_in_full(&normalized);
            prop_assert_eq!(normalized.as_path().has_root(), path.has_root());
            prop_assert_eq!(NormalizedPath::new(&normalized), normalized);
        }
    }
}
