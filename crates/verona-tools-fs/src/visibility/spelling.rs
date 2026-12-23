//! The spellings that a file system takes for one name (#1296).
//!
//! macOS and Windows find `secrets` when they are asked for `SECRETS`, and
//! macOS finds a name whether its `é` is one character or an `e` with an
//! accent after it. A pattern has to match every spelling that leads to the
//! file, so [`visibility`](super) uses the three functions here:
//!
//! - [`fold`] makes the spellings that differ in case or in composition equal.
//!   It works for a file that does not exist, too.
//! - [`stored`] asks the file system which name it has for a path. It finds
//!   the spellings that only that file system takes for one.
//! - [`ignores_case_in`] finds a directory that ignores case where the host
//!   does not by default, such as a mounted Windows drive on Linux.

use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};

use unicode_normalization::UnicodeNormalization as _;

/// `text` with one spelling for each letter outside ASCII: composed, and in
/// lower case.
///
/// ASCII letters keep their case, because a pattern needs it: `[[:upper:]]`
/// would match nothing in a lowered name. The matcher ignores their case
/// itself, which it cannot do for others.
pub(super) fn fold(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        return Cow::Borrowed(text);
    }
    let mut folded = String::with_capacity(text.len());
    for letter in text.nfc() {
        if letter.is_ascii() {
            folded.push(letter);
        } else {
            // By way of upper case, which is all that `ς` and `σ` share, or
            // `ß` and `ss`. `ẞ` gets there only from lower case.
            let upper = letter.to_lowercase().flat_map(char::to_uppercase);
            folded.extend(upper.flat_map(char::to_lowercase));
        }
    }
    Cow::Owned(folded.nfc().collect())
}

/// `path` with each name [folded](fold). One that is not UTF-8 stays as it is.
pub(super) fn fold_path(path: &Path) -> PathBuf {
    path.components()
        .map(|part| {
            let part = part.as_os_str();
            part.to_str()
                .map_or_else(|| part.into(), |name| PathBuf::from(&*fold(name)))
        })
        .collect()
}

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

/// Whether the directory `dir`, which has an entry `name`, also finds it
/// under a name in another case.
#[cfg(unix)]
pub(super) fn ignores_case_in(dir: &Path, name: &str) -> bool {
    use std::os::unix::fs::MetadataExt as _;

    let mut other = name.to_ascii_uppercase();
    if other == name {
        other = name.to_ascii_lowercase();
    }
    let entry = |name: &str| {
        let entry = fs::symlink_metadata(dir.join(name)).ok()?;
        Some((entry.dev(), entry.ino()))
    };
    other != name && entry(&other).is_some_and(|other| entry(name) == Some(other))
}

/// Elsewhere, only the host's default counts.
#[cfg(not(unix))]
pub(super) const fn ignores_case_in(_dir: &Path, _name: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::glob::tests::Workspace;

    #[test]
    fn folding_joins_the_spellings_of_letters_outside_ascii() {
        for spellings in [
            ["\u{e9}tude", "e\u{301}tude", "\u{c9}tude", "E\u{301}tude"],
            ["λόγος", "ΛΌΓΟΣ", "λόγοσ", "Λόγος"],
            ["straße", "strasse", "straẞe", "straſſe"],
        ] {
            for spelling in spellings {
                assert_eq!(fold(spelling), fold(spellings[0]), "{spelling}");
            }
        }
        assert_ne!(fold("etude"), fold("\u{e9}tude"));
        // The matcher takes care of these.
        assert_eq!(fold("[[:upper:]]\\É*.KEY"), "[[:upper:]]\\é*.KEY");
    }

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
