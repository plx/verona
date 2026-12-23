//! [`IgnoreFileName`], the name of a file of gitignore patterns that the
//! settings list, and [`InvalidIgnoreFileName`].
//!
//! Owned by #869. Two settings hold a list of these names: which files hide
//! paths from the model (`visibility.ignore_files`), and which files keep
//! paths out of file checkpoints (`checkpoints.ignore_files`). Both lists
//! hold only [`IgnoreFileName::default`] until someone configures them.
//!
//! # Rules
//!
//! - A name is one plain file name, never a path. Its user looks for a file
//!   of that name in a directory of its own choosing, so a checkout's
//!   settings cannot make Verona read a file somewhere else.
//! - A name is shown to the model in tool descriptions and refusals, and a
//!   checkout can supply it. So it is short and has no spaces, line breaks
//!   or other characters that could pass for text of Verona's own.

/// The longest name, in characters, which are all ASCII.
const MAX_LEN: usize = 64;

/// Text that is not an [`IgnoreFileName`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "{0:?} is not the name of an ignore file: use at most {MAX_LEN} ASCII letters, digits, `.`, \
     `_` and `-`, without a directory"
)]
pub struct InvalidIgnoreFileName(String);

fn check(name: &str) -> Result<(), InvalidIgnoreFileName> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    if (1..=MAX_LEN).contains(&name.len()) && name.bytes().all(plain) && !matches!(name, "." | "..")
    {
        Ok(())
    } else {
        Err(InvalidIgnoreFileName(name.to_owned()))
    }
}

crate::validated_string! {
    /// The name of an ignore file: a file of gitignore patterns, such as
    /// `.veronaignore`, that applies to the directory it is in.
    ///
    /// ```
    /// use verona_types::IgnoreFileName;
    ///
    /// assert_eq!(IgnoreFileName::default().as_str(), ".veronaignore");
    /// assert!(IgnoreFileName::new(".aiexclude").is_ok());
    /// for refused in ["", ".", "..", "../.veronaignore", "a b", "a\nb"] {
    ///     assert!(IgnoreFileName::new(refused).is_err(), "{refused:?}");
    /// }
    /// ```
    pub struct IgnoreFileName(String);
    error = InvalidIgnoreFileName;
    validate = check;
}

/// `.veronaignore`, the one name that each list holds until someone
/// configures it.
impl Default for IgnoreFileName {
    fn default() -> Self {
        Self(".veronaignore".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_one_short_plain_file_name() {
        let longest = "x".repeat(MAX_LEN);
        for name in [
            ".veronaignore",
            ".aiexclude",
            "Agent-Ignore_2",
            "...",
            &longest,
        ] {
            assert_eq!(
                IgnoreFileName::new(name).map(String::from).as_deref(),
                Ok(name)
            );
        }
        let too_long = "x".repeat(MAX_LEN + 1);
        for name in [
            "",
            ".",
            "..",
            "/etc/passwd",
            "../.veronaignore",
            "sub/.veronaignore",
            "sub\\.veronaignore",
            "C:ignore",
            "two words",
            "line\nbreak",
            "tick`",
            "\u{202e}ignore",
            &too_long,
        ] {
            assert_eq!(
                IgnoreFileName::new(name),
                Err(InvalidIgnoreFileName(name.to_owned()))
            );
            assert!(serde_json::from_value::<IgnoreFileName>(name.into()).is_err());
        }
    }

    #[test]
    fn a_refusal_shows_control_characters_as_text() {
        let error = IgnoreFileName::new("a\u{1b}[2J\nb").expect_err("refused");
        assert_eq!(
            error.to_string(),
            "\"a\\u{1b}[2J\\nb\" is not the name of an ignore file: use at most 64 ASCII \
             letters, digits, `.`, `_` and `-`, without a directory"
        );
    }
}
