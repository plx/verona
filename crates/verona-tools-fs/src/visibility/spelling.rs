//! The name that a file system has for a path (#1296).
//!
//! macOS and Windows find `secrets` when they are asked for `SECRETS`.
//! [`IgnorePatterns`](verona_config::ignore_patterns::IgnorePatterns) matches
//! the spellings that differ in case or in composition, for a file that does
//! not exist, too. [`stored`] asks the file system which name it has. It finds
//! the spellings that only that file system takes for one.

use std::fs;
use std::path::{Path, PathBuf};

/// The path that the file system has for `path`, when that is another
/// spelling. A symbolic link on the way is not followed and keeps its
/// spelling, as does everything from the first missing entry on.
pub(super) fn stored(path: &Path) -> Option<PathBuf> {
    // Nearly always there is no link and no other spelling.
    if fs::canonicalize(path).is_ok_and(|real| real == path) {
        return None;
    }
    let mut stored = PathBuf::new();
    for part in path.components() {
        stored.push(part);
        if fs::symlink_metadata(&stored).is_ok_and(|entry| !entry.is_symlink())
            && let Ok(real) = fs::canonicalize(&stored)
            && let Some(name) = real.file_name()
        {
            // Only the name: a link further up leads the rest elsewhere.
            stored.set_file_name(name);
        }
    }
    (stored != path).then_some(stored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::glob::tests::Workspace;

    #[test]
    fn a_path_without_another_spelling_has_no_stored_one() {
        let dir = Workspace::new();
        dir.write("sub/file", "x\n");
        let root = fs::canonicalize(dir.path()).expect("canonical");
        for path in ["", "sub/file", "sub/missing/file", "SUBWAY"] {
            assert_eq!(stored(&root.join(path)), None, "{path}");
        }
    }
}
