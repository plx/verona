//! The check that a discovered file stays inside the directory the host
//! chose. Owned by #829.
//!
//! Commands and skills are read from directories that a repository can fill,
//! so what is found there may be a symbolic link to any place on the disk.
//! [`PathBoundary::locate`] says where a path leads, and each caller reports
//! a path that leads outside as its own error.
//!
//! The boundary judges only where the path ends. Before opening a definition
//! the host's [`DiscoveryGate`] also checks each link on the way with the
//! permission policy ([`LinkWalk`](verona_types::links::LinkWalk)).

use std::{io, path::Path};

use crate::canonical::CanonicalPath;

/// The host's read check for a discovered definition (#1392).
///
/// Give it the path as found, with its links, and the target that
/// [`PathBoundary::locate`] found inside the boundary. On success open only
/// that target. On failure report the problem and leave out the definition.
pub type DiscoveryGate<'a> = dyn Fn(&Path, &CanonicalPath) -> io::Result<()> + 'a;

/// A directory that a path must stay inside.
///
/// The directory is resolved once, so replacing a link on the way to it does
/// not move the boundary.
#[derive(Debug)]
pub struct PathBoundary(CanonicalPath);

/// Where a path leads, as [`PathBoundary::locate`] found it.
#[derive(Debug)]
pub enum Located {
    /// To this file or directory, which is the boundary or is inside it.
    Inside(CanonicalPath),
    /// To this file or directory outside the boundary.
    Outside(CanonicalPath),
    /// Nowhere: nothing has this name. This is the error the system gave, for
    /// a caller that needs the path to exist.
    Missing(io::Error),
}

impl PathBoundary {
    /// Resolves `directory`, following links.
    ///
    /// # Errors
    ///
    /// Returns the I/O error when `directory` cannot be resolved, including
    /// when it does not exist.
    pub fn resolve(directory: &Path) -> io::Result<Self> {
        CanonicalPath::resolve(directory).map(Self)
    }

    /// The path of the directory.
    #[must_use]
    pub fn path(&self) -> &CanonicalPath {
        &self.0
    }

    /// Resolves `path` and says whether it leads inside this boundary.
    ///
    /// Links are followed, and their target must stay inside. Open a file by
    /// the path this returns, not by `path`, which may lead elsewhere by then.
    ///
    /// # Errors
    ///
    /// Returns the I/O error when `path` cannot be resolved. A link whose
    /// target does not exist is such an error, not [`Located::Missing`]: the
    /// link is there and it is broken.
    pub fn locate(&self, path: &Path) -> io::Result<Located> {
        match CanonicalPath::resolve(path) {
            Ok(target) if target.is_within(&self.0) => Ok(Located::Inside(target)),
            Ok(target) => Ok(Located::Outside(target)),
            Err(err) if err.kind() == io::ErrorKind::NotFound && !path.is_symlink() => {
                Ok(Located::Missing(err))
            }
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use tempfile::{TempDir, tempdir};

    use super::*;

    /// A temporary directory that holds `inside/file`, `inside-too/file` and
    /// `outside/file`, and its canonical path.
    fn tree() -> (TempDir, PathBuf) {
        let temp = tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for directory in ["inside", "inside-too", "outside"] {
            fs::create_dir(root.join(directory)).unwrap();
            fs::write(root.join(directory).join("file"), directory).unwrap();
        }
        (temp, root)
    }

    fn assert_inside(boundary: &PathBoundary, path: &Path, target: &Path) {
        let located = boundary.locate(path);
        assert!(
            matches!(&located, Ok(Located::Inside(found)) if found.as_path() == target),
            "{path:?}: {located:?}"
        );
    }

    fn assert_outside(boundary: &PathBoundary, path: &Path, target: &Path) {
        let located = boundary.locate(path);
        assert!(
            matches!(&located, Ok(Located::Outside(found)) if found.as_path() == target),
            "{path:?}: {located:?}"
        );
    }

    #[test]
    fn a_path_is_judged_by_the_place_it_leads_to() {
        let (_temp, root) = tree();
        let inside = root.join("inside");
        let boundary = PathBoundary::resolve(&inside).unwrap();
        assert_eq!(boundary.path().as_path(), inside);
        assert_inside(&boundary, &inside, &inside);
        assert_inside(&boundary, &inside.join("file"), &inside.join("file"));
        // The names of these two start with the boundary's, as text.
        let sibling = root.join("inside-too/file");
        assert_outside(&boundary, &sibling, &sibling);
        assert_outside(&boundary, &inside.join("../inside-too/file"), &sibling);
    }

    #[test]
    fn a_name_that_nothing_has_is_missing() {
        let (_temp, root) = tree();
        let boundary = PathBoundary::resolve(&root.join("inside")).unwrap();
        // Absence says nothing about a side, so a path outside is missing too.
        for name in ["inside/absent", "inside/absent/file", "absent"] {
            let located = boundary.locate(&root.join(name));
            assert!(
                matches!(&located, Ok(Located::Missing(err)) if err.kind() == io::ErrorKind::NotFound),
                "{name}: {located:?}"
            );
        }
        let err = PathBoundary::resolve(&root.join("absent")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_followed_and_its_target_must_stay_inside() {
        use std::os::unix::fs::symlink;
        let (_temp, root) = tree();
        let inside = root.join("inside");
        let outside = root.join("outside");
        let boundary = PathBoundary::resolve(&inside).unwrap();

        symlink("file", inside.join("to-inside")).unwrap();
        assert_inside(&boundary, &inside.join("to-inside"), &inside.join("file"));
        symlink("../outside/file", inside.join("to-outside")).unwrap();
        assert_outside(&boundary, &inside.join("to-outside"), &outside.join("file"));
        symlink(&outside, inside.join("directory")).unwrap();
        let below = inside.join("directory/file");
        assert_outside(&boundary, &below, &outside.join("file"));
        // Only the end counts: this link starts outside and leads back in.
        symlink(inside.join("file"), outside.join("back")).unwrap();
        assert_inside(
            &boundary,
            &below.with_file_name("back"),
            &inside.join("file"),
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_broken_link_is_an_error_not_a_missing_path() {
        use std::os::unix::fs::symlink;
        let (_temp, root) = tree();
        let inside = root.join("inside");
        let boundary = PathBoundary::resolve(&inside).unwrap();
        symlink("nowhere", inside.join("dangling")).unwrap();
        let err = boundary.locate(&inside.join("dangling")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        symlink("loop", inside.join("loop")).unwrap();
        assert!(boundary.locate(&inside.join("loop")).is_err());
        // Nothing has this name, although a link above it is broken.
        let below = boundary.locate(&inside.join("dangling/file"));
        assert!(matches!(below, Ok(Located::Missing(_))), "{below:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_boundary_that_is_a_link_is_the_directory_it_led_to() {
        use std::os::unix::fs::symlink;
        let (_temp, root) = tree();
        let inside = root.join("inside");
        let link = root.join("link");
        symlink(&inside, &link).unwrap();
        let boundary = PathBoundary::resolve(&link).unwrap();
        assert_eq!(boundary.path().as_path(), inside);
        assert_inside(&boundary, &link.join("file"), &inside.join("file"));
        assert_inside(&boundary, &inside.join("file"), &inside.join("file"));

        // Pointing the link elsewhere does not move the boundary.
        fs::remove_file(&link).unwrap();
        symlink(root.join("outside"), &link).unwrap();
        assert_outside(&boundary, &link.join("file"), &root.join("outside/file"));
        assert_inside(&boundary, &inside.join("file"), &inside.join("file"));
    }
}
