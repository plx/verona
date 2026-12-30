//! How Git reads a line of an ignore file (#1475).
//!
//! The `ignore` crate reads most lines as Git does. [`GitLine`] writes a line in
//! the crate's syntax in such a way that the crate matches what Git matches.
//! These are the differences that it makes up for:
//!
//! | Line | Git matches | The crate matches |
//! | --- | --- | --- |
//! | `{a,b}` | `{a,b}` | `a` and `b` |
//! | `{a` | `{a` | nothing: an error |
//! | `[\]]` | `]` | `\]` |
//! | `[[:digit:]-a]` | a digit, `-` or `a` | `0` to `a`, without `-` |
//! | `***/a` | `a` in any directory | `a` in a directory at the top |
//! | `**\/a` | `a` in any directory but the top one | `a` in a directory at the top |
//! | `a**/b` | `ab`, and `b` anywhere below `a` and `ax` | `b` in `a` and `ax` |
//! | `[a` | nothing | `[a` |
//! | `[B]` and `\B`, where case is ignored | nothing | `B` and `b` |
//!
//! Git compares the text before the first wildcard on its own and matches what
//! comes after it as a pattern of its own. So a `**` that is the first wildcard
//! counts as one at the start of a pattern, whatever is before it.

use std::mem;
use std::str::Chars;

/// The names that a class can hold, as in `[[:digit:]]`.
const CLASS_NAMES: [&str; 12] = [
    "alnum", "alpha", "blank", "cntrl", "digit", "graph", "lower", "print", "punct", "space",
    "upper", "xdigit",
];

/// One line of an ignore file as Git reads it. See the [module
/// documentation](self).
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct GitLine {
    /// The lines that match in the crate what this one matches in Git, or none
    /// for one that matches nothing.
    pub(super) patterns: Vec<String>,
    /// Whether something in the line is wrong for Git, too: a class without its
    /// end, an unknown name in one or a range that is the wrong way round, or a
    /// `\` at the end. Git does not report it.
    pub(super) is_malformed: bool,
}

impl GitLine {
    /// Reads `line`, which has no line break, for a file whose patterns ignore
    /// the case of ASCII letters, or do not.
    pub(super) fn read(line: &str, ignores_case: bool) -> Self {
        if line.starts_with('#') {
            return Self::default();
        }
        let line = trim_end(line);
        let (not, line) = split_prefix(line, "!");
        let (line, end) = line
            .strip_suffix('/')
            .map_or((line, ""), |line| (line, "/"));
        // One with a slash is for a path from the directory of the file, and
        // any other is for a name.
        let is_path = line.contains('/');
        let start = if is_path { "/" } else { "**/" };
        let (_, line) = split_prefix(line, "/");
        if line.is_empty() {
            return Self::default();
        }
        let Some(glob) = Glob::read(line, is_path, ignores_case) else {
            return Self {
                is_malformed: true,
                ..Self::default()
            };
        };
        let line = |glob| format!("{not}{start}{glob}{end}");
        Self {
            is_malformed: glob.is_malformed,
            patterns: glob.into_patterns().map(line).collect(),
        }
    }
}

/// `line` without the spaces at its end, except one after a `\`.
fn trim_end(line: &str) -> &str {
    let text = line.trim_end_matches(' ');
    let escapes = text.len() - text.trim_end_matches('\\').len();
    let end = if escapes % 2 == 1 {
        text.len() + 1
    } else {
        text.len()
    };
    line.get(..end).unwrap_or(line)
}

/// `line` in two parts, the first of which is `prefix` or empty.
fn split_prefix<'a>(line: &'a str, prefix: &str) -> (&'a str, &'a str) {
    let has_prefix = line.starts_with(prefix);
    line.split_at(if has_prefix { prefix.len() } else { 0 })
}

/// A pattern in the crate's syntax.
#[derive(Default)]
struct Glob {
    /// The plain text before a `**` that is the first wildcard and does not
    /// come after a `/`. `text` then starts with that `**`.
    before: Option<String>,
    text: String,
    is_malformed: bool,
}

impl Glob {
    /// Reads a whole pattern, or gives `None` for one that matches nothing.
    fn read(pattern: &str, is_path: bool, ignores_case: bool) -> Option<Self> {
        let mut glob = Self::default();
        let mut rest = pattern.chars();
        // The character before, and whether there was no wildcard yet.
        let (mut previous, mut is_plain) = ('/', true);
        while let Some(c) = rest.next() {
            match c {
                '*' => {
                    let after = rest.as_str().trim_start_matches('*');
                    let is_double = after.len() < rest.as_str().len();
                    // An escaped slash is one, too, but with a directory before
                    // it: `**\/a` does not match `a`.
                    let slash = after.strip_prefix('\\');
                    let slash = slash.filter(|text| text.starts_with('/'));
                    let stars = if slash.is_some() { "*/**" } else { "**" };
                    let after = slash.unwrap_or(after);
                    let is_whole = after.is_empty() || after.starts_with('/');
                    let crosses = is_path && is_double && is_whole;
                    if crosses && is_plain && previous != '/' {
                        glob.before = Some(mem::take(&mut glob.text));
                        previous = '/';
                    }
                    let crosses = crosses && previous == '/';
                    glob.text.push_str(if crosses { stars } else { "*" });
                    rest = after.chars();
                }
                '?' => glob.text.push('?'),
                '[' => {
                    let class = Class::read(&mut rest, ignores_case)?;
                    glob.is_malformed |= class.is_malformed;
                    class.write(&mut glob.text);
                }
                '\\' => {
                    previous = rest.next()?;
                    if ignores_case && previous.is_ascii_uppercase() {
                        // Git compares it with a name in lower case, so nothing
                        // matches. No class matches a `/`.
                        glob.text.push_str("[/]");
                    } else {
                        write_literal(previous, &mut glob.text);
                    }
                    is_plain = false;
                    continue;
                }
                c => write_literal(c, &mut glob.text),
            }
            is_plain &= !matches!(c, '*' | '?' | '[');
            previous = c;
        }
        Some(glob)
    }

    /// The patterns that together match what this one does.
    fn into_patterns(self) -> impl Iterator<Item = String> {
        let Self { before, text, .. } = self;
        let patterns = match before {
            None => [Some(text), None],
            Some(before) => {
                let after = text.trim_start_matches("**/");
                let at_once = if after == "**" { "*" } else { after };
                [
                    Some(format!("{before}{at_once}")),
                    Some(format!("{before}*/**/{after}")),
                ]
            }
        };
        // No name ends in a `/`, and the crate takes `**/` for any name.
        let can_match = |pattern: &String| !pattern.ends_with('/');
        patterns.into_iter().flatten().filter(can_match)
    }
}

/// Writes `c` so that it stands for itself.
fn write_literal(c: char, glob: &mut String) {
    match c {
        // The crate drops a `\` before the `/` at the end of a line, whatever is
        // before it.
        '\\' => glob.push_str("[\\]"),
        '/' => glob.push(c),
        c if c.is_ascii_punctuation() || c == ' ' => glob.extend(['\\', c]),
        c => glob.push(c),
    }
}

/// The characters in brackets, in parts that the crate reads in this order.
#[derive(Default)]
struct Class {
    /// `!` for all but these characters, or empty.
    not: &'static str,
    /// `]` if that is one of them, or empty. It is one only at the start.
    bracket: &'static str,
    /// Ranges and names. No range starts or ends with a `]` or a `-`.
    members: String,
    /// `-` if that is one of them, or empty. It is one only at the end.
    dash: &'static str,
    is_malformed: bool,
}

impl Class {
    /// Reads a class up to its end from what follows the `[`. `None` when it
    /// has no end or has an unknown name in it.
    fn read(rest: &mut Chars<'_>, ignores_case: bool) -> Option<Self> {
        let mut class = Self::default();
        if rest.as_str().starts_with(['!', '^']) {
            rest.next();
            class.not = "!";
        }
        let mut is_first = true;
        // What a `-` would make a range from.
        let mut previous = None;
        loop {
            let c = rest.next()?;
            match (c, previous) {
                (']', _) if !is_first => return Some(class),
                ('-', Some(low)) if !rest.as_str().starts_with(']') => {
                    let high = match rest.next()? {
                        '\\' => rest.next()?,
                        c => c,
                    };
                    class.add(low, high);
                    previous = None;
                }
                ('[', _) if let Some((name, after)) = split_name(rest.as_str()) => {
                    CLASS_NAMES.contains(&name).then_some(())?;
                    class.members.extend(["[:", name, ":]"]);
                    *rest = after.chars();
                    previous = None;
                }
                _ => {
                    let c = if c == '\\' { rest.next()? } else { c };
                    // Git compares it with a name in lower case.
                    if !(ignores_case && c.is_ascii_uppercase()) {
                        class.add(c, c);
                    }
                    previous = Some(c);
                }
            }
            is_first = false;
        }
    }

    fn add(&mut self, low: char, high: char) {
        if low > high {
            // No character is in it.
            self.is_malformed = true;
            return;
        }
        if low == ']' || high == ']' {
            self.bracket = "]";
        }
        if low == '-' || high == '-' {
            self.dash = "-";
        }
        // The characters next to the two.
        let low = match low {
            ']' => '^',
            '-' => '.',
            c => c,
        };
        let high = match high {
            ']' => '\\',
            '-' => ',',
            c => c,
        };
        if low <= high {
            self.members.extend([low, '-', high]);
        }
    }

    /// Writes the class. No class matches a `/`, and one before the members keeps
    /// a `!` or `^` among them from being the first.
    fn write(&self, glob: &mut String) {
        let Self {
            not,
            bracket,
            members,
            dash,
            ..
        } = self;
        glob.extend(["[", not, bracket, "/", members, dash, "]"]);
    }
}

/// The name in `:name:]`, which follows a `[` in a class, and what comes after
/// it.
fn split_name(rest: &str) -> Option<(&str, &str)> {
    let (name, after) = rest.strip_prefix(':')?.split_once(']')?;
    Some((name.strip_suffix(':')?, after))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::super::{IgnorePatterns, Reading};
    use super::GitLine;

    /// Whether Git excludes the file `name` with only `line` in the ignore file.
    fn excludes(line: &str, name: &str, ignores_case: bool) -> bool {
        let patterns =
            IgnorePatterns::parse(Path::new("/work"), line.as_bytes(), ignores_case).expect(line);
        patterns.excludes(Path::new(name), false, Reading::Git) == Some(true)
    }

    /// Checked by hand with `git check-ignore --no-index` of Git 2.43.
    #[test]
    fn a_line_matches_what_it_matches_in_git() {
        for (line, matches, others) in [
            (
                "secret{1}.txt",
                &["secret{1}.txt"][..],
                &["secret1.txt"][..],
            ),
            (
                "{a,b}.env",
                &["{a,b}.env", "x/{a,b}.env"],
                &["a.env", "b.env"],
            ),
            ("/{a,{b,c}}", &["{a,{b,c}}"], &["a", "c", "x/{a,{b,c}}"]),
            ("a{", &["a{"], &["a"]),
            ("a}", &["a}"], &["a"]),
            (r"\{a,b\}", &["{a,b}"], &["a", r"\{a,b\}"]),
            ("[{,}]a", &["{a", ",a", "}a"], &["a"]),
            // A `\` in a class.
            (r"[\]]", &["]"], &[r"\]", r"\"]),
            (r"[\-a]", &["-", "a"], &[r"\", "]"]),
            (r"[!\-]", &["a", r"\"], &["-"]),
            (r"[^\]a]", &["b", r"\"], &["]", "a"]),
            (r"[\\]", &[r"\"], &["a"]),
            (r"[Z-\]]", &["Z", "[", r"\", "]"], &["Y", "^", "-"]),
            // The rest of a class.
            ("[[:digit:]-a]", &["0", "-", "a"], &[":", "B"]),
            ("[[:alpha:]-_]", &["x", "-", "_"], &["1"]),
            ("[Z-]]", &["Z]", "-]"], &["Z", "]"]),
            ("[]-a]", &["]", "^", "a"], &["b", "-", r"\"]),
            ("a[+--]", &["a+", "a,", "a-"], &["a.", "a]"]),
            ("a[--.]", &["a-", "a."], &["a,", "aa"]),
            ("[a-]", &["a", "-"], &["b"]),
            ("[!]a]", &["b"], &["]", "a"]),
            ("[[!^]", &["[", "!", "^"], &["a"]),
            ("[[:a]", &["[", ":", "a"], &["b", "]"]),
            ("[![:]", &["a"], &["[", ":"]),
            // A class without an end or with an unknown name.
            ("[a", &[], &["[a", "a"]),
            ("[[:nope:]]", &[], &["n", "[", "n]"]),
            // Two or more stars.
            ("**/a", &["a", "x/a", "x/y/a"], &["xa"]),
            ("***/a", &["a", "x/a", "x/y/a"], &["xa"]),
            ("a/**", &["a/x", "a/x/y"], &["a", "ab"]),
            ("a/**/b", &["a/b", "a/x/y/b"], &["ab", "a/xb"]),
            (r"**\/a", &["x/a", "x/y/a"], &["a", "xa"]),
            (r"a/**\/b", &["a/x/b", "a/x/y/b"], &["ab", "a/b", "a/xb"]),
            (r"a**\/b", &["a/b", "ax/b", "a/x/b"], &["b", "ab", "a/xb"]),
            (r"a\/**/b", &["a/b", "a/x/y/b"], &["ab", "a/xb"]),
            (
                "a**/b",
                &["ab", "a/b", "ax/b", "a/x/b", "ax/y/b"],
                &["b", "a/xb"],
            ),
            ("a**/**/b", &["ab", "a/x/b", "ax/y/z/b"], &["b", "a/xb"]),
            ("a/b**", &["a/b", "a/bx", "a/b/x", "a/bx/y"], &["a", "b"]),
            ("*a**/b", &["a/b", "xax/b"], &["ab", "a/x/b"]),
            ("a**b", &["ab", "axb", "x/ab"], &["a/b"]),
            // The start and the end of a line.
            (r"\!a", &["!a"], &["a"]),
            (r"\#a", &["#a"], &["a"]),
            ("#{a", &[], &["#{a", "a"]),
            ("a  ", &["a"], &["a  "]),
            (r"a\  ", &["a "], &["a", "a  "]),
            ("{a/", &[], &["{a"]),
            ("/", &[], &["a"]),
        ] {
            for name in matches {
                assert!(excludes(line, name, false), "{line} and {name}");
            }
            for name in others {
                assert!(!excludes(line, name, false), "{line} and {name}");
            }
        }
    }

    /// The crate takes `**//` for every directory, and `!**//` would bring one
    /// back.
    #[test]
    fn a_line_with_two_slashes_at_its_end_matches_nothing() {
        for line in ["a//", "**//", "!***//", "/**/**//", "a/**//"] {
            assert_eq!(GitLine::read(line, false), GitLine::default(), "{line}");
        }
    }

    /// Git takes a name in lower case then, and a letter in a class or after a
    /// `\` as it is.
    #[test]
    fn a_line_matches_what_it_matches_in_git_when_that_ignores_case() {
        for (line, name, expected) in [
            ("{A,b}", "{a,B}", true),
            ("[a-c]", "B", true),
            ("[A-C]", "b", true),
            ("[![:upper:]]", "a", false),
            ("[!b]", "B", false),
            ("[B]", "B", false),
            ("[!B]", "B", true),
            ("B", "b", true),
            (r"\B", "B", false),
            (r"\b", "B", true),
            (r"[!\B]", "B", true),
        ] {
            assert_eq!(excludes(line, name, true), expected, "{line} and {name}");
        }
    }
}
