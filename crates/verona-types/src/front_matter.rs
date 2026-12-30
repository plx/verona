//! [`FrontMatter`], a Markdown file split into its YAML front matter and its
//! body, and [`UnclosedFrontMatter`], the error for front matter that never
//! ends.
//!
//! Owned by #757: Fold small duplicated helpers into one home.
//!
//! Command, agent and skill files hold their settings as YAML between two
//! `---` lines at the top, with Markdown below. `verona-commands` and
//! `verona-skills` read them and split them here.
//!
//! # Rules
//!
//! - Only split. The caller parses the YAML, owns the type it becomes, and
//!   decides whether a file without front matter is an error.
//! - Return both parts exactly as the file has them, line endings included.
//!   Only a byte-order mark at the start of the file is dropped.

use thiserror::Error;

/// The line that opens and closes front matter.
const DELIMITER: &str = "---";

/// A Markdown file split into its YAML front matter, if it has any, and its
/// body.
///
/// ```
/// use verona_types::FrontMatter;
///
/// let file = FrontMatter::split("---\nname: review\n---\nRead the diff.\n")?;
/// assert_eq!(file.yaml(), Some("name: review\n"));
/// assert_eq!(file.body(), "Read the diff.\n");
///
/// let file = FrontMatter::split("Read the diff.\n")?;
/// assert_eq!(file.yaml(), None);
/// assert_eq!(file.body(), "Read the diff.\n");
/// # Ok::<(), verona_types::UnclosedFrontMatter>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrontMatter<'a> {
    yaml: Option<&'a str>,
    body: &'a str,
}

impl<'a> FrontMatter<'a> {
    /// Splits `text`, the whole contents of a file.
    ///
    /// A byte-order mark at the start is dropped first. The file has front
    /// matter when its first line is `---`, and the front matter ends at the
    /// next line that is `---`. Whitespace after either `---` is allowed, so
    /// CRLF line endings are too.
    ///
    /// # Errors
    ///
    /// Returns [`UnclosedFrontMatter`] when the first line is `---` and no
    /// later line is.
    pub fn split(text: &'a str) -> Result<Self, UnclosedFrontMatter> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut lines = text.split_inclusive('\n');
        let Some(first) = lines.next().filter(|line| is_delimiter(line)) else {
            return Ok(Self {
                yaml: None,
                body: text,
            });
        };
        let mut offset = first.len();
        for line in lines {
            if is_delimiter(line) {
                return Ok(Self {
                    yaml: Some(&text[first.len()..offset]),
                    body: &text[offset + line.len()..],
                });
            }
            offset += line.len();
        }
        Err(UnclosedFrontMatter)
    }

    /// The YAML between the delimiters, which may be empty, or `None` when
    /// the file has no front matter.
    #[must_use]
    pub const fn yaml(self) -> Option<&'a str> {
        self.yaml
    }

    /// The text after the front matter, or the whole file when it has none.
    /// A byte-order mark is not part of it.
    #[must_use]
    pub const fn body(self) -> &'a str {
        self.body
    }
}

fn is_delimiter(line: &str) -> bool {
    line.trim_end() == DELIMITER
}

/// A file opens front matter with a `---` line and never closes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("the front matter has no closing `---` line")]
pub struct UnclosedFrontMatter;

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(text: &str) -> (Option<&str>, &str) {
        let split = FrontMatter::split(text).unwrap();
        (split.yaml(), split.body())
    }

    #[test]
    fn splits_yaml_from_body() {
        let table = [
            ("---\na: 1\n---\nbody\n", Some("a: 1\n"), "body\n"),
            // A byte-order mark is dropped.
            ("\u{feff}---\na: 1\n---\nbody\n", Some("a: 1\n"), "body\n"),
            // Both parts keep their CRLF line endings.
            (
                "---\r\na: 1\r\nb: 2\r\n---\r\nx\r\ny\r\n",
                Some("a: 1\r\nb: 2\r\n"),
                "x\r\ny\r\n",
            ),
            // Whitespace may follow either delimiter.
            ("--- \t\na: 1\n---  \nbody", Some("a: 1\n"), "body"),
            // An empty block is front matter all the same.
            ("---\n---\nbody", Some(""), "body"),
            // The closing delimiter may end the file.
            ("---\na: 1\n---", Some("a: 1\n"), ""),
            // Only the first closing line counts, and an indented or longer
            // one is not a delimiter.
            (
                "---\na: |\n ---\n----\n---\nbody\n---\n",
                Some("a: |\n ---\n----\n"),
                "body\n---\n",
            ),
        ];
        for (text, yaml, body) in table {
            assert_eq!(parts(text), (yaml, body), "{text:?}");
        }
    }

    #[test]
    fn a_file_whose_first_line_is_not_a_delimiter_is_all_body() {
        for text in [
            "",
            "body\n",
            "\n---\na: 1\n---\n",
            " ---\na: 1\n---\n",
            "----\na: 1\n---\n",
        ] {
            assert_eq!(parts(text), (None, text), "{text:?}");
        }
        assert_eq!(parts("\u{feff}body"), (None, "body"));
        // Only one mark is dropped.
        assert_eq!(parts("\u{feff}\u{feff}---\n"), (None, "\u{feff}---\n"));
    }

    #[test]
    fn front_matter_that_never_ends_is_an_error() {
        for text in ["---", "---\n", "---\na: 1\n", "\u{feff}---\r\na: 1\r\n ---"] {
            assert_eq!(
                FrontMatter::split(text),
                Err(UnclosedFrontMatter),
                "{text:?}"
            );
        }
        assert_eq!(
            UnclosedFrontMatter.to_string(),
            "the front matter has no closing `---` line"
        );
    }
}
