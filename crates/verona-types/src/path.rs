//! [`AbsolutePath`], a path that does not depend on a working directory,
//! [`ConfigRoot`], the directory that a project's settings are read from, and
//! [`NormalizedPath`], a path with its `.` and `..` components removed.
//!
//! Owned by #757: Fold small duplicated helpers into one home, and #770: Path
//! types at configuration boundaries.
//!
//! A setting that must hold an absolute path is an [`AbsolutePath`], so a
//! relative one is refused where it is read and not where it is used.
//!
//! A function that needs the config root takes a [`ConfigRoot`], so it does
//! not compile with the working directory in its place (#487).
//!
//! Two crates compare paths as they are spelled, before anything touches the
//! file system: `verona-exec` confines a file operation to its roots, and the
//! matcher in `verona-permissions` holds a path against its rules. Both must
//! read `a/../b` the same way, so both build this type.
//!
//! # Rules
//!
//! - Never touch the file system here. No type here says anything about what
//!   exists or where a symbolic link leads. A policy that must know drives
//!   [`LinkWalk`](crate::links::LinkWalk).
//! - An [`AbsolutePath`] serializes as the path that it was read from.
//! - Drop a `..` at the root of an absolute path, and keep one at the start
//!   of a relative path. Dropping the second would move the path into the
//!   directory it is read from.

use std::borrow::Borrow;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A path that [`Path::is_absolute`] accepts.
///
/// It keeps the spelling that it was made from. It is not canonical: it may
/// have `.` and `..` components, lead through symbolic links or name nothing.
///
/// It serializes as a string. As for a [`PathBuf`], that fails if the path is
/// not UTF-8.
///
/// ```
/// use std::path::{Path, PathBuf};
/// use verona_types::AbsolutePath;
///
/// let path = AbsolutePath::try_from(PathBuf::from("/work/../notes.md"))?;
/// assert_eq!(path.as_path(), Path::new("/work/../notes.md"));
/// for refused in ["notes.md", "./notes.md", "~/notes.md", ""] {
///     assert!(AbsolutePath::try_from(PathBuf::from(refused)).is_err());
/// }
/// # Ok::<(), verona_types::NotAbsolute>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "PathBuf", into = "PathBuf")]
pub struct AbsolutePath(PathBuf);

/// A path that is not an [`AbsolutePath`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is not an absolute path")]
pub struct NotAbsolute(PathBuf);

impl AbsolutePath {
    /// The path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// This path and the directories above it, the closest first. Like
    /// [`Path::ancestors`], it reads only the spelling.
    pub fn ancestors(&self) -> impl Iterator<Item = Self> {
        // What is left of an absolute path without its last components is
        // still absolute.
        self.0.ancestors().map(|path| Self(path.to_path_buf()))
    }

    /// The path as a `PathBuf`, which no longer says that it is absolute.
    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl TryFrom<PathBuf> for AbsolutePath {
    type Error = NotAbsolute;

    fn try_from(path: PathBuf) -> Result<Self, Self::Error> {
        if path.is_absolute() {
            Ok(Self(path))
        } else {
            Err(NotAbsolute(path))
        }
    }
}

impl From<AbsolutePath> for PathBuf {
    fn from(path: AbsolutePath) -> Self {
        path.into_path_buf()
    }
}

impl AsRef<Path> for AbsolutePath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

/// Lets a map with these keys be searched with a [`Path`]. The derived `Eq`,
/// `Ord` and `Hash` are those of the path inside.
impl Borrow<Path> for AbsolutePath {
    fn borrow(&self) -> &Path {
        self.as_path()
    }
}

/// The directory that a project's configuration, commands, hooks, skills and
/// workspace trust are read from.
///
/// It is the root of the repository that contains the working directory, or
/// the working directory itself outside a repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigRoot(AbsolutePath);

impl ConfigRoot {
    /// Takes `root` for the config root without looking at it.
    ///
    /// Get one from `verona_instructions::config_root`, which finds the root
    /// for a working directory. Only that function and tests call this. The
    /// conventions test checks that (R13).
    #[must_use]
    pub fn new(root: AbsolutePath) -> Self {
        Self(root)
    }

    /// The path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        self.0.as_path()
    }
}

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
    fn an_absolute_path_is_checked_and_keeps_its_spelling() {
        for path in ["/notes/rules.md", "/notes/./../rules.md", "/"] {
            let json = serde_json::to_string(path).unwrap();
            let read: AbsolutePath = serde_json::from_str(&json).unwrap();
            assert_eq!(read.as_path().as_os_str(), path);
            assert_eq!(serde_json::to_string(&read).unwrap(), json);
            assert_eq!(AbsolutePath::try_from(PathBuf::from(path)), Ok(read));
        }
        for path in ["notes/rules.md", "~/notes/rules.md", "../rules.md", ""] {
            let refused = AbsolutePath::try_from(PathBuf::from(path)).unwrap_err();
            assert_eq!(
                refused.to_string(),
                format!("{path:?} is not an absolute path")
            );
            let json = serde_json::to_string(path).unwrap();
            let read = serde_json::from_str::<AbsolutePath>(&json);
            assert_eq!(read.unwrap_err().to_string(), refused.to_string());
        }
    }

    #[test]
    fn the_ancestors_of_an_absolute_path_are_absolute_and_start_with_it() {
        let path = AbsolutePath::try_from(PathBuf::from("/work/repo/src")).unwrap();
        let ancestors: Vec<_> = path.ancestors().collect();
        assert_eq!(
            ancestors
                .iter()
                .map(AbsolutePath::as_path)
                .collect::<Vec<_>>(),
            ["/work/repo/src", "/work/repo", "/work", "/"].map(Path::new)
        );
        for ancestor in ancestors {
            assert_eq!(
                AbsolutePath::try_from(ancestor.clone().into_path_buf()),
                Ok(ancestor)
            );
        }
    }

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
