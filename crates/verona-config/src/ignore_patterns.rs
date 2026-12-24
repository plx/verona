//! The patterns in one ignore file, and when they ignore case (#1339).
//!
//! `verona-tools-fs` hides paths from the model with these patterns, and
//! `verona-checkpoint` keeps paths out of file checkpoints with them. Both
//! read the files themselves, because they look in different directories and
//! treat a file that cannot be read differently. [`ignore_files`] says which
//! files they read.
//!
//! # Rules
//!
//! - Patterns ignore case where the file system does (#1296). That is on
//!   macOS and Windows ([`NormalizedPath::HOST_IGNORES_CASE`]), and elsewhere
//!   when the directory also finds its ignore file under a name in another
//!   case ([`ignores_case_in`]). The caller asks both and passes the answer to
//!   [`IgnorePatterns::parse`].
//! - Where they ignore case, they ignore Unicode composition too: macOS finds
//!   a name whether its `é` is one character or an `e` with an accent after it.
//! - Ignoring case only adds matches. A line matches a path if both match as
//!   they are written or if both match folded. Folded alone is not enough: it
//!   takes letters out of a range or a class, such as `ß`, which becomes `ss`,
//!   and the file would no longer exclude them.
//! - A line that is invalid as written stays invalid, and one that only
//!   folding breaks stays valid.
//! - An excluded directory excludes everything below it, whatever a `!` line
//!   says about something in it (#1373). [`IgnorePatterns::excludes`] matches one
//!   name, so the caller asks about each directory on the way to a path as well.
//!   It does not ask about the root, which no line is meant for.
//!
//! [`ignore_files`]: crate::ignore_files
//! [`NormalizedPath::HOST_IGNORES_CASE`]: verona_types::NormalizedPath::HOST_IGNORES_CASE

use std::borrow::Cow;
use std::ffi::OsStr;
use std::iter;
use std::path::{Path, PathBuf};

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use unicode_normalization::UnicodeNormalization as _;
use verona_types::LineNumber;

/// The lines of one ignore file. See the [module documentation](self).
///
/// ```
/// use std::path::Path;
/// use verona_config::ignore_patterns::IgnorePatterns;
///
/// let text = b"Secrets/\n!Shown.txt\n";
/// let patterns = IgnorePatterns::parse(Path::new("/work"), text, true)?;
/// assert_eq!(patterns.excludes(Path::new("secrets"), true), Some(true));
/// assert_eq!(patterns.excludes(Path::new("shown.txt"), false), Some(false));
/// assert_eq!(patterns.excludes(Path::new("notes.txt"), false), None);
///
/// let patterns = IgnorePatterns::parse(Path::new("/work"), text, false)?;
/// assert_eq!(patterns.excludes(Path::new("secrets"), true), None);
/// # Ok::<(), verona_config::ignore_patterns::IgnorePatternsError>(())
/// ```
#[derive(Debug)]
pub struct IgnorePatterns {
    written: Gitignore,
    /// The folded lines, where they ignore case.
    folded: Option<Gitignore>,
}

/// Why the text of an ignore file does not hold patterns.
///
/// The message quotes nothing in the file, since a pattern can spell out a
/// hidden name. The source can quote the pattern, so do not show it to the
/// model.
#[derive(Debug, thiserror::Error)]
pub enum IgnorePatternsError {
    /// A line is not text.
    #[error("line {line} is not UTF-8")]
    NotUtf8 {
        /// The line.
        line: LineNumber,
        /// Where in the line it stops being text.
        source: std::str::Utf8Error,
    },
    /// A line is not a gitignore pattern.
    #[error("line {line} is not a valid pattern")]
    InvalidPattern {
        /// The line.
        line: LineNumber,
        /// What is wrong with the pattern.
        source: ignore::Error,
    },
    /// Every line is valid, but no matcher can be built from all of them.
    #[error("its patterns cannot be used together")]
    Incompatible(#[source] ignore::Error),
}

impl IgnorePatterns {
    /// The patterns in `text`, for the paths in the directory `dir`, taken
    /// line by line as [`GitignoreBuilder::add`] does, which cannot fold them.
    ///
    /// # Errors
    ///
    /// Returns an [`IgnorePatternsError`] for the first line that is not a
    /// pattern.
    pub fn parse(dir: &Path, text: &[u8], ignores_case: bool) -> Result<Self, IgnorePatternsError> {
        let builder = |dir: &Path| {
            let mut builder = GitignoreBuilder::new(dir);
            // This covers the ASCII letters, which folding leaves alone.
            builder
                .case_insensitive(ignores_case)
                .map_err(IgnorePatternsError::Incompatible)?;
            Ok::<_, IgnorePatternsError>(builder)
        };
        let mut written = builder(dir)?;
        let mut folded = ignores_case.then(|| builder(&fold_path(dir))).transpose()?;
        let numbers = iter::successors(Some(LineNumber::FIRST), |number| {
            Some(number.saturating_add(1))
        });
        for (number, line) in numbers.zip(text.split(|byte| *byte == b'\n')) {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let line = str::from_utf8(line).map_err(|source| IgnorePatternsError::NotUtf8 {
                line: number,
                source,
            })?;
            let line = if number == LineNumber::FIRST {
                line.trim_start_matches('\u{feff}')
            } else {
                line
            };
            // The crate keeps a file name with each pattern. The number of the
            // line goes there, for `last_match`.
            let add = |lines: &mut GitignoreBuilder, line: &str| {
                lines
                    .add_line(Some(number.to_string().into()), line)
                    .map(|_| ())
            };
            let invalid = |source| IgnorePatternsError::InvalidPattern {
                line: number,
                source,
            };
            // One that is wrong as written stays wrong.
            add(&mut written, line).map_err(invalid)?;
            if let Some(folded) = &mut folded {
                // Folding can turn a range in a class around: `[À-ſ]` ends in
                // `s` then. Such a line counts as written, and its error says
                // nothing about the file.
                add(folded, &fold(line))
                    .or_else(|_| add(folded, line))
                    .map_err(invalid)?;
            }
        }
        let build =
            |lines: GitignoreBuilder| lines.build().map_err(IgnorePatternsError::Incompatible);
        Ok(Self {
            written: build(written)?,
            folded: folded.map(build).transpose()?,
        })
    }

    /// Whether the file holds no pattern.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.written.is_empty() && self.folded.as_ref().is_none_or(Gitignore::is_empty)
    }

    /// Whether the patterns ignore case.
    #[must_use]
    pub const fn ignore_case(&self) -> bool {
        self.folded.is_some()
    }

    /// Whether the file excludes `path`, or `None` if no line matches it. The
    /// last line that does decides. `path` is absolute or relative to the
    /// directory of the file, and only `path` itself is matched, not the
    /// directories above it. When one of those is excluded, `path` is too,
    /// whatever this returns.
    #[must_use]
    pub fn excludes(&self, path: &Path, is_dir: bool) -> Option<bool> {
        let written = last_match(&self.written, path, is_dir);
        let folded = self
            .folded
            .as_ref()
            .and_then(|lines| last_match(lines, &fold_path(path), is_dir));
        // One line gives both the same answer, so the number alone decides.
        written.max(folded).map(|(_, excludes)| excludes)
    }
}

/// The number of the last line that matches `path`, and whether it excludes
/// it.
fn last_match(lines: &Gitignore, path: &Path, is_dir: bool) -> Option<(u64, bool)> {
    let (line, excludes) = match lines.matched(path, is_dir) {
        Match::Ignore(line) => (line, true),
        Match::Whitelist(line) => (line, false),
        Match::None => return None,
    };
    // `IgnorePatterns::parse` gives the number in place of a file name.
    // Without one, the match would still count.
    let number = line.from().and_then(Path::to_str);
    let number = number.and_then(|number| number.parse().ok());
    Some((number.unwrap_or_default(), excludes))
}

/// `text` with one spelling for each letter outside ASCII: composed, and in
/// lower case. It makes the spellings that differ in case or in composition
/// equal, for a file that does not exist, too.
///
/// ASCII letters keep their case, because a pattern needs it: `[[:upper:]]`
/// would match nothing in a lowered name. The matcher ignores their case
/// itself, which it cannot do for others.
fn fold(text: &str) -> Cow<'_, str> {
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
fn fold_path(path: &Path) -> PathBuf {
    path.components()
        .map(|part| {
            let part = part.as_os_str();
            part.to_str()
                .map_or_else(|| part.into(), |name| PathBuf::from(&*fold(name)))
        })
        .collect()
}

/// Whether two names differ at most in case and in composition, by the rule that
/// the patterns follow. A disk can still tell the two apart.
#[must_use]
pub fn same_name(one: &OsStr, other: &OsStr) -> bool {
    let [one, other] = [one, other].map(|name| fold_path(Path::new(name)));
    one.as_os_str().eq_ignore_ascii_case(&other)
}

/// Whether the directory `dir`, which has an entry `name`, also finds it
/// under a name in another case. This finds a directory that ignores case
/// where the host does not by default, such as a mounted Windows drive on
/// Linux.
#[cfg(unix)]
#[must_use]
pub fn ignores_case_in(dir: &Path, name: &str) -> bool {
    use std::fs;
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
#[must_use]
pub const fn ignores_case_in(_dir: &Path, _name: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn names_that_differ_in_case_or_composition_are_the_same() {
        for (one, other, same) in [
            ("readme.md", "README.md", true),
            ("\u{e9}t\u{e9}.md", "E\u{301}T\u{c9}.MD", true),
            ("readme.md", "readme.txt", false),
            ("ete.md", "\u{e9}t\u{e9}.md", false),
        ] {
            assert_eq!(
                same_name(one.as_ref(), other.as_ref()),
                same,
                "{one} {other}"
            );
        }
    }

    /// The path can be absolute, as the file tools have it, or relative to the
    /// file, as a checkpoint has it, also below a directory that folding
    /// spells differently.
    #[test]
    fn a_path_matches_with_and_without_its_directory() {
        let dir = Path::new("/Übung");
        for ignores_case in [false, true] {
            let patterns = IgnorePatterns::parse(dir, b"/Sub/key\n", ignores_case).expect("valid");
            assert_eq!(patterns.ignore_case(), ignores_case);
            for (path, expected) in [
                ("Sub/key", Some(true)),
                ("sub/KEY", ignores_case.then_some(true)),
                ("sub", None),
                ("other/Sub/key", None),
            ] {
                let path = Path::new(path);
                assert_eq!(patterns.excludes(path, false), expected, "{path:?}");
                assert_eq!(
                    patterns.excludes(&dir.join(path), false),
                    expected,
                    "{path:?}"
                );
            }
        }
    }

    /// The message can reach the model, so what quotes the pattern is only in
    /// the source.
    #[test]
    fn an_error_gives_the_line_and_keeps_the_pattern_in_its_source() {
        use std::error::Error as _;

        for (text, expected) in [
            (&b"fine\n[z-a]hidden\n"[..], "line 2 is not a valid pattern"),
            (b"hidden\xff\n", "line 1 is not UTF-8"),
        ] {
            for ignores_case in [false, true] {
                let error = IgnorePatterns::parse(Path::new("/work"), text, ignores_case)
                    .expect_err("invalid");
                assert_eq!(error.to_string(), expected);
                assert!(error.source().is_some(), "{error:?}");
            }
        }
    }
}
