//! [`Escaped`], which shows text without the characters that control a
//! terminal.
//!
//! Owned by #1254: Escape control characters that a checkout puts into
//! configuration messages.
//!
//! A file from an untrusted checkout can hold a character that clears the
//! screen, moves the cursor or reverses the text around it. Wrap such text
//! before it reaches a person.
//!
//! # Rules
//!
//! - Escape the characters that [`log_escape`] escapes, so that a log line
//!   and a message agree on the set.
//! - Write `\n`, `\t`, `\r` or `\uXXXX`. A JSON string and a TOML basic
//!   string read each of these as the character it stands for, so escaped
//!   JSON stays valid and keeps its values.
//! - Leave quotes and backslashes alone, so that escaping twice changes
//!   nothing.

use std::error::Error;
use std::fmt::{self, Write as _};

use crate::log_escape;

/// Displays `T` with its control characters, line separators and direction
/// overrides written as escapes. Any other text is displayed as it is.
///
/// # Examples
///
/// ```
/// use verona_types::escape::Escaped;
///
/// let key = "é\u{1b}[2J\n\u{202e}";
/// assert_eq!(Escaped::line(key).to_string(), r"é\u001B[2J\n\u202E");
/// assert_eq!(Escaped::block(key).to_string(), "é\\u001B[2J\n\\u202E");
/// ```
///
/// An escaped error is an error too, so it can hold the place of a
/// dependency's error whose message quotes such text. Its `source()` is that
/// error's own, which stays as it is.
#[derive(Debug, Clone, Copy)]
pub struct Escaped<T> {
    text: T,
    keeps_layout: bool,
}

impl<T> Escaped<T> {
    /// Text that belongs on one line, such as a key or a path. Line breaks
    /// and tabs are escaped too, so the text cannot add a line of its own.
    #[must_use]
    pub const fn line(text: T) -> Self {
        Self {
            text,
            keeps_layout: false,
        }
    }

    /// Text with a layout of its own, such as indented JSON or an error that
    /// shows an excerpt. Line breaks and tabs stay.
    #[must_use]
    pub const fn block(text: T) -> Self {
        Self {
            text,
            keeps_layout: true,
        }
    }
}

impl<T: fmt::Display> fmt::Display for Escaped<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut escaper = Escaper {
            out: f,
            keeps_layout: self.keeps_layout,
        };
        write!(escaper, "{}", self.text)
    }
}

impl<T: Error> Error for Escaped<T> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.text.source()
    }
}

struct Escaper<'a, 'f> {
    out: &'a mut fmt::Formatter<'f>,
    keeps_layout: bool,
}

impl fmt::Write for Escaper<'_, '_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        s.chars().try_for_each(|ch| match ch {
            '\n' | '\t' if self.keeps_layout => self.out.write_char(ch),
            '\n' => self.out.write_str(r"\n"),
            '\t' => self.out.write_str(r"\t"),
            '\r' => self.out.write_str(r"\r"),
            _ if log_escape(ch, None).is_some() => write!(self.out, r"\u{:04X}", u32::from(ch)),
            _ => self.out.write_char(ch),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorChain;

    const DIRECTIONS: &str = "\u{61c}\u{200e}\u{200f}\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\
                              \u{2066}\u{2067}\u{2068}\u{2069}";

    #[test]
    fn every_control_and_direction_character_is_escaped() {
        let controls = ('\0'..='\u{1f}').chain('\u{7f}'..='\u{9f}');
        for ch in controls
            .chain(DIRECTIONS.chars())
            .chain("\u{2028}\u{2029}".chars())
        {
            let line = Escaped::line(ch).to_string();
            assert!(line.is_ascii() && line.starts_with('\\'), "{ch:?}: {line}");
            // The same text inside a JSON or TOML string is the character.
            let quoted = format!("\"{line}\"");
            assert_eq!(serde_json::from_str::<char>(&quoted).expect("JSON"), ch);
            let table: toml::Table = toml::from_str(&format!("key = {quoted}")).expect("TOML");
            assert_eq!(table["key"].as_str(), Some(ch.to_string().as_str()));

            let block = Escaped::block(ch).to_string();
            if matches!(ch, '\n' | '\t') {
                assert_eq!(block, ch.to_string());
            } else {
                assert_eq!(block, line);
            }
        }
    }

    #[test]
    fn other_text_stays_as_it_is_and_escaping_twice_changes_nothing() {
        for text in [
            "",
            "roles.\"my role\"",
            r"C:\new\u001B",
            "é ü 日本 שלום 👩\u{200d}💻",
        ] {
            assert_eq!(Escaped::line(text).to_string(), text);
            assert_eq!(Escaped::block(text).to_string(), text);
        }
        let once = Escaped::line("a\u{9b}\n\"\\").to_string();
        assert_eq!(once, "a\\u009B\\n\"\\");
        assert_eq!(Escaped::line(&once).to_string(), once);
    }

    #[test]
    fn an_escaped_error_keeps_its_cause() {
        #[derive(Debug, thiserror::Error)]
        #[error("no glob `a\n`")]
        struct Glob(#[source] fmt::Error);

        let error = Escaped::line(Glob(fmt::Error));
        assert_eq!(
            ErrorChain::new(&error).to_string(),
            format!(r"no glob `a\n`: {}", fmt::Error)
        );
    }
}
