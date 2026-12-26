//! The patterns in one ignore file, how they are read (#1475) and when they
//! ignore case (#1339).
//!
//! `verona-tools-fs` hides paths from the model with these patterns, and
//! `verona-checkpoint` keeps paths out of file checkpoints with them. Both
//! read the files themselves, because they look in different directories and
//! treat a file that cannot be read differently. [`ignore_files`] says which
//! files they read.
//!
//! # Rules
//!
//! - A file has two readings ([`Reading`]): Git's, and that of the `ignore`
//!   crate, which was the only one before #1475. A path is excluded when either
//!   reading of the ignore files excludes it, so the second one only hides more.
//!   A line with `!` counts in each reading by itself. It never brings back what
//!   the other one excludes.
//! - A line that the crate cannot use, such as `key{`, counts in both readings
//!   as Git reads it. One that neither can use is invalid. One that only the
//!   crate can use, such as `[a`, matches nothing in Git's reading.
//! - Patterns ignore case where the file system does (#1296). That is on
//!   macOS and Windows ([`NormalizedPath::HOST_IGNORES_CASE`]), and elsewhere
//!   when the directory also finds its ignore file under a name in another
//!   case ([`ignores_case_in`]). The caller asks both and passes the answer to
//!   [`IgnorePatterns::parse`].
//! - Where they ignore case, they ignore Unicode composition too: macOS finds
//!   a name whether its `é` is one character or an `e` with an accent after it.
//! - Ignoring case only adds matches. In each reading, a line matches a path if
//!   both match as they are written or if both match folded. Folded alone is not
//!   enough: it takes letters out of a range or a class, such as `ß`, which
//!   becomes `ss`, and the file would no longer exclude them.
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

mod git_line;

use git_line::GitLine;

/// The lines of one ignore file. See the [module documentation](self).
///
/// ```
/// use std::path::Path;
/// use verona_config::ignore_patterns::{IgnorePatterns, Reading};
///
/// let text = b"Secrets/\n!Shown.txt\n*.{pem,key}\n";
/// let patterns = IgnorePatterns::parse(Path::new("/work"), text, true)?;
/// for reading in Reading::ALL {
///     let excludes = |name, is_dir| patterns.excludes(Path::new(name), is_dir, reading);
///     assert_eq!(excludes("secrets", true), Some(true));
///     assert_eq!(excludes("shown.txt", false), Some(false));
///     assert_eq!(excludes("notes.txt", false), None);
/// }
/// let excluded_in = |name| {
///     Reading::ALL.map(|reading| patterns.excludes(Path::new(name), false, reading))
/// };
/// assert_eq!(excluded_in("server.pem"), [Some(true), None]);
/// assert_eq!(excluded_in("server.{pem,key}"), [None, Some(true)]);
///
/// let patterns = IgnorePatterns::parse(Path::new("/work"), text, false)?;
/// assert_eq!(patterns.excludes(Path::new("secrets"), true, Reading::Git), None);
/// # Ok::<(), verona_config::ignore_patterns::IgnorePatternsError>(())
/// ```
#[derive(Debug)]
pub struct IgnorePatterns {
    by_crate: Lines<Gitignore>,
    by_git: Lines<Gitignore>,
}

/// A way to read the lines of an ignore file. They differ in few lines. A
/// caller that keeps paths away from someone asks for [`ALL`](Self::ALL)
/// readings, and a path is off limits when any one excludes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reading {
    /// The one of the `ignore` crate, and of every version of Verona before
    /// #1475. It takes `{a,b}` for `a` or `b`.
    Crate,
    /// Git's. It takes `{a,b}` for a name with braces in it, and differs in some
    /// classes and in some uses of `**`, too.
    Git,
}

impl Reading {
    /// Every reading.
    pub const ALL: [Self; 2] = [Self::Crate, Self::Git];
}

/// The lines of a file in one reading.
#[derive(Debug)]
struct Lines<T> {
    written: T,
    /// The folded lines, where they ignore case.
    folded: Option<T>,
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
        let mut by_crate = Lines::new(dir, ignores_case)?;
        let mut by_git = Lines::new(dir, ignores_case)?;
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
            let read = |line: &str| GitLine::read(line, ignores_case);
            // The crate keeps a file name with each pattern. The number of the
            // line goes there, for `last_match`.
            let add = |lines: &mut GitignoreBuilder, line: &str| {
                lines
                    .add_line(Some(number.to_string().into()), line)
                    .map(|_| ())
            };
            let add_git = |lines: &mut GitignoreBuilder, line: &GitLine| {
                line.patterns.iter().try_for_each(|line| add(lines, line))
            };
            let invalid = |source| IgnorePatternsError::InvalidPattern {
                line: number,
                source,
            };
            let git = read(line);
            // The line as written decides whether the crate can use it. If not,
            // it counts as Git reads it.
            let is_for_crate = match add(&mut by_crate.written, line) {
                Ok(()) => true,
                Err(error) if git.is_malformed => return Err(invalid(error)),
                Err(_) => {
                    add_git(&mut by_crate.written, &git).map_err(invalid)?;
                    false
                }
            };
            add_git(&mut by_git.written, &git).map_err(invalid)?;
            if let (Some(by_crate), Some(by_git)) = (&mut by_crate.folded, &mut by_git.folded) {
                let folded = fold(line);
                // Folding can turn a range in a class around: `[À-ſ]` ends in
                // `s` then. Such a line counts as written, and its error says
                // nothing about the file. The range can be there for the crate
                // alone, as in `[[:punct:]-ſ]`, so each reading decides this by
                // itself.
                let git_folded = read(&folded);
                let git = if git_folded.is_malformed {
                    &git
                } else {
                    &git_folded
                };
                if is_for_crate {
                    add(by_crate, &folded).or_else(|_| add(by_crate, line))
                } else {
                    add_git(by_crate, git)
                }
                .map_err(invalid)?;
                add_git(by_git, git).map_err(invalid)?;
            }
        }
        Ok(Self {
            by_crate: by_crate.build()?,
            by_git: by_git.build()?,
        })
    }

    /// Whether the file holds no pattern.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_crate.is_empty() && self.by_git.is_empty()
    }

    /// Whether the patterns ignore case.
    #[must_use]
    pub const fn ignore_case(&self) -> bool {
        self.by_crate.folded.is_some()
    }

    /// Whether the file excludes `path` in one `reading`, or `None` if no line
    /// matches it. The last line that does decides. `path` is absolute or
    /// relative to the directory of the file, and only `path` itself is matched,
    /// not the directories above it. When one of those is excluded, `path` is
    /// too, whatever this returns.
    #[must_use]
    pub fn excludes(&self, path: &Path, is_dir: bool, reading: Reading) -> Option<bool> {
        let lines = match reading {
            Reading::Crate => &self.by_crate,
            Reading::Git => &self.by_git,
        };
        let written = last_match(&lines.written, path, is_dir);
        let folded = lines
            .folded
            .as_ref()
            .and_then(|lines| last_match(lines, &fold_path(path), is_dir));
        // One line gives both the same answer, so the number alone decides.
        written.max(folded).map(|(_, excludes)| excludes)
    }
}

impl Lines<GitignoreBuilder> {
    fn new(dir: &Path, ignores_case: bool) -> Result<Self, IgnorePatternsError> {
        let builder = |dir: &Path| {
            let mut builder = GitignoreBuilder::new(dir);
            // This covers the ASCII letters, which folding leaves alone.
            builder
                .case_insensitive(ignores_case)
                .map_err(IgnorePatternsError::Incompatible)?;
            Ok::<_, IgnorePatternsError>(builder)
        };
        Ok(Self {
            written: builder(dir)?,
            folded: ignores_case.then(|| builder(&fold_path(dir))).transpose()?,
        })
    }

    fn build(self) -> Result<Lines<Gitignore>, IgnorePatternsError> {
        let build =
            |lines: GitignoreBuilder| lines.build().map_err(IgnorePatternsError::Incompatible);
        Ok(Lines {
            written: build(self.written)?,
            folded: self.folded.map(build).transpose()?,
        })
    }
}

impl Lines<Gitignore> {
    fn is_empty(&self) -> bool {
        self.written.is_empty() && self.folded.as_ref().is_none_or(Gitignore::is_empty)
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
        // absent-ok: a name that cannot be looked up is not known to be the
        // same file.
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
    use proptest::prelude::*;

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
                for path in [PathBuf::from(path), dir.join(path)] {
                    let answers =
                        Reading::ALL.map(|reading| patterns.excludes(&path, false, reading));
                    assert_eq!(answers, [expected; 2], "{path:?}");
                }
            }
        }
    }

    /// What each reading of `text` says about the file `name`.
    fn answers(text: &str, ignores_case: bool, name: &str) -> [Option<bool>; 2] {
        let patterns = IgnorePatterns::parse(Path::new("/work"), text.as_bytes(), ignores_case);
        let patterns = patterns.expect(text);
        Reading::ALL.map(|reading| patterns.excludes(Path::new(name), false, reading))
    }

    #[test]
    fn braces_have_two_readings() {
        const YES: Option<bool> = Some(true);
        const NO: Option<bool> = Some(false);
        for (text, name, expected) in [
            ("secret{1}.txt", "secret1.txt", [YES, None]),
            ("secret{1}.txt", "secret{1}.txt", [None, YES]),
            (r"secret\{1\}.txt", "secret{1}.txt", [YES, YES]),
            (r"secret\{1\}.txt", "secret1.txt", [None, None]),
            // A line with `!` counts in each reading by itself.
            ("*.txt\n!{a,b}.txt", "a.txt", [NO, YES]),
            ("*.txt\n!{a,b}.txt", "{a,b}.txt", [YES, NO]),
            ("*.{txt,md}\n!{a,b}.txt", "a.txt", [NO, None]),
            ("*.txt\n!{a,b}.txt\n{a,b}.*", "a.txt", [YES, YES]),
            ("*\n!*{*,b}", "x{y,b}", [NO, NO]),
        ] {
            for ignores_case in [false, true] {
                let found = answers(text, ignores_case, name);
                assert_eq!(found, expected, "{text} and {name}, {ignores_case}");
            }
        }
        // With the case ignored, also for letters outside ASCII.
        for (text, name, expected) in [
            ("{\u{c9},b}.TXT", "e\u{301}.txt", [YES, None]),
            ("{\u{c9},b}.TXT", "{E\u{301},B}.txt", [None, YES]),
            ("*.TXT\n!{\u{c9},b}.TXT", "{\u{e9},b}.txt", [YES, NO]),
            ("{\u{c9}.TXT", "{e\u{301}.txt", [YES, YES]),
            // Folding turns this range around, and the line counts as written.
            ("{[\u{c0}-\u{17f}]*,B}", "\u{17f}", [YES, None]),
            ("{[\u{c0}-\u{17f}]*,B}", "{\u{17f},b}", [None, YES]),
            // This one is a range only for the crate, and `s` is before `{`.
            ("x[[:punct:]-\u{17f}]*", "XE\u{301}", [YES, None]),
        ] {
            assert_eq!(answers(text, true, name), expected, "{text} and {name}");
        }
    }

    /// Before #1475 such a line made its file unreadable.
    #[test]
    fn a_line_that_only_git_can_use_counts_in_both_readings() {
        for ignores_case in [false, true] {
            for (line, name) in [
                ("key{", "key{"),
                ("key}", "key}"),
                ("{key", "{key"),
                ("a}{b", "a}{b"),
                (r"key\\{", r"key\{"),
                ("[[:digit:]-!]key", "-key"),
            ] {
                let found = answers(&format!("{line}\n"), ignores_case, name);
                assert_eq!(found, [Some(true); 2], "{line}");
                let found = answers(&format!("*\n!{line}\n"), ignores_case, name);
                assert_eq!(found, [Some(false); 2], "{line}");
            }
        }
        let nested = format!("{}a{}", "{".repeat(200), "}".repeat(200));
        assert_eq!(answers(&nested, false, &nested), [Some(true); 2]);
    }

    /// Lines made of the characters that mean something in a pattern.
    fn lines() -> impl Strategy<Value = Vec<String>> {
        let parts = vec![
            "a", "b", "A", "\u{e9}", "{", "}", ",", "{a,b}", "{a", "b}", "*", "**", "?", "[", "]",
            "[!", "[a", "-", "\\", "/", "!", " ",
        ];
        let line = prop::collection::vec(prop::sample::select(parts), 1..6);
        let line = (prop::sample::select(vec!["", "", "!"]), line)
            .prop_map(|(not, parts)| format!("{not}{}", parts.concat()));
        prop::collection::vec(line, 1..4)
    }

    proptest! {
        /// So a path that was excluded before #1475 still is, whatever Git's
        /// reading says.
        #[test]
        fn the_reading_of_the_crate_is_the_one_from_before(
            lines in lines(),
            names in prop::collection::vec(r"[abA{},*/ \\\[\]-]{1,5}", 1..20),
        ) {
            let dir = Path::new("/work");
            let mut builder = GitignoreBuilder::new(dir);
            let valid: Vec<_> = lines
                .into_iter()
                .filter(|line| builder.add_line(None, line).is_ok())
                .collect();
            let before = builder.build().expect("compatible");
            let patterns = IgnorePatterns::parse(dir, valid.join("\n").as_bytes(), false);
            let patterns = patterns.expect("valid");
            for name in names.iter().filter(|name| !name.starts_with('/')) {
                for is_dir in [false, true] {
                    let expected = match before.matched(name, is_dir) {
                        Match::Ignore(_) => Some(true),
                        Match::Whitelist(_) => Some(false),
                        Match::None => None,
                    };
                    let found = patterns.excludes(Path::new(name), is_dir, Reading::Crate);
                    prop_assert_eq!(found, expected, "{:?} and {}", valid, name);
                }
            }
        }

        /// The crate can use every line that Git's reading gives it, and only a
        /// line that neither reading can use is an error.
        #[test]
        fn a_line_is_invalid_when_neither_reading_can_use_it(
            lines in lines(),
            ignores_case: bool,
        ) {
            for line in lines {
                let is_valid =
                    |line: &str| GitignoreBuilder::new("/").add_line(None, line).is_ok();
                let git = GitLine::read(&line, ignores_case);
                prop_assert!(git.patterns.iter().all(|line| is_valid(line)), "{line} {git:?}");
                let parsed = IgnorePatterns::parse(Path::new("/"), line.as_bytes(), ignores_case);
                let expected = is_valid(&line) || !git.is_malformed;
                prop_assert_eq!(parsed.is_ok(), expected, "{}", line);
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
            // Braces make up for nothing else.
            (b"fine{\n{hidden[z-a]\n", "line 2 is not a valid pattern"),
            (b"hidden}[{\n", "line 1 is not a valid pattern"),
            (b"{hidden}\\\n", "line 1 is not a valid pattern"),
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
