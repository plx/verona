//! Agent Skills frontmatter and Markdown bodies (#179), and the validated
//! skill name (#775).

use std::{borrow::Borrow, collections::BTreeMap, fmt, str::FromStr};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use unicode_normalization::UnicodeNormalization;

/// The most characters a skill name may have.
const MAX_NAME_CHARS: usize = 64;

/// A skill's invocation name, normalized to Unicode NFKC.
///
/// Building one normalizes the text to NFKC and then checks it: 1 to 64
/// characters, each a letter, a digit or a hyphen, with no uppercase letter
/// and every hyphen single and internal. Letters without case, such as
/// `資料`, are allowed. A name that differs from a stored one only by
/// its normalization form, such as `cafe\u{301}` for `café` or full-width
/// `ｇｕｉｄｅ` for `guide`, builds the same value, so look a skill up by a
/// `SkillName` parsed from the caller's text rather than by that text.
///
/// The type follows the validated-string shape that the `verona-types`
/// crate documentation describes. It is written by hand because the
/// constructor normalizes the text, which `validated_string!` cannot do.
/// Deserializing runs the same normalization and check, and serializing
/// writes a bare string. NFKC is idempotent, so a name stored by an earlier
/// release, which this rule produced, reads back unchanged.
///
/// ```
/// use verona_skills::skill::SkillName;
///
/// let stored: SkillName = "café".parse()?;
/// let sent: SkillName = "cafe\u{301}".parse()?;
/// assert_eq!(sent, stored);
/// assert_eq!(sent.as_str(), "café");
/// assert!("Café".parse::<SkillName>().is_err());
/// # Ok::<(), verona_skills::skill::SkillNameError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SkillName(String);

/// Why text is not a [`SkillName`]. Each message names the rule, not the
/// rejected text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SkillNameError {
    /// The normalized name is empty or longer than 64 characters.
    #[error("invalid skill name: must contain 1–64 characters")]
    Length,
    /// A hyphen starts or ends the name, or two hyphens are adjacent.
    #[error("invalid skill name: hyphens must be single and internal")]
    Hyphens,
    /// A character is an uppercase letter, or not a letter, a digit or a
    /// hyphen.
    #[error("invalid skill name: use lowercase letters, numbers or hyphens")]
    Characters,
}

impl SkillName {
    /// Normalizes `name` to NFKC and checks the result.
    ///
    /// # Errors
    /// Returns the rule that the normalized name breaks.
    pub fn new(name: impl AsRef<str>) -> Result<Self, SkillNameError> {
        let name: String = name.as_ref().nfkc().collect();
        if !(1..=MAX_NAME_CHARS).contains(&name.chars().count()) {
            return Err(SkillNameError::Length);
        }
        if name.starts_with('-') || name.ends_with('-') || name.contains("--") {
            return Err(SkillNameError::Hyphens);
        }
        if name != name.to_lowercase() || !name.chars().all(|c| c.is_alphanumeric() || c == '-') {
            return Err(SkillNameError::Characters);
        }
        Ok(Self(name))
    }

    /// The normalized name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for SkillName {
    type Error = SkillNameError;

    fn try_from(name: String) -> Result<Self, SkillNameError> {
        Self::new(name)
    }
}

impl TryFrom<&str> for SkillName {
    type Error = SkillNameError;

    fn try_from(name: &str) -> Result<Self, SkillNameError> {
        Self::new(name)
    }
}

impl FromStr for SkillName {
    type Err = SkillNameError;

    fn from_str(name: &str) -> Result<Self, SkillNameError> {
        Self::new(name)
    }
}

impl From<SkillName> for String {
    fn from(name: SkillName) -> Self {
        name.0
    }
}

impl fmt::Display for SkillName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for SkillName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Sound because the derived `Eq`, `Ord` and `Hash` compare the normalized
/// text exactly as `str` does. A `&str` key finds an entry only when it is
/// already in NFKC form.
impl Borrow<str> for SkillName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

/// Metadata from the versioned skill file. Experimental allowed-tools is a
/// declaration from the author and conveys no host permission by itself.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Metadata {
    /// Skill name, matching the containing directory in Unicode NFKC form.
    pub name: SkillName,
    /// Description used to select a skill.
    pub description: String,
    /// License name or reference to a bundled license.
    pub license: Option<String>,
    /// Optional environment requirements.
    pub compatibility: Option<String>,
    /// Author-supplied string pairs.
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    /// Space-separated declaration of tools.
    pub allowed_tools: Option<String>,
}

/// A validated skill and its original Markdown body after the closing delimiter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// Validated YAML metadata.
    pub metadata: Metadata,
    /// Markdown text, with its original line endings and whitespace.
    pub body: String,
}

/// A malformed or invalid SKILL.md.
#[derive(Debug, Error)]
#[expect(clippy::error_impl_error, reason = "renamed by #790")]
pub enum Error {
    /// The opening or closing frontmatter delimiter is absent.
    #[error("expected a {0} YAML frontmatter delimiter on its own line")]
    Delimiter(&'static str),
    /// YAML syntax, field name, or field type is invalid.
    #[error("invalid skill frontmatter: {0}")]
    Yaml(#[source] Box<serde_saphyr::Error>),
    /// A field fails a format constraint.
    #[error("invalid skill {field}: {reason}")]
    Field {
        /// Offending metadata field.
        field: &'static str,
        /// Constraint that failed.
        reason: &'static str,
    },
}

impl Skill {
    /// Parse the contents of a SKILL.md in the named skill directory.
    ///
    /// # Errors
    /// Reports missing delimiters, malformed YAML, invalid fields or a directory mismatch.
    pub fn parse(directory_name: &str, text: &str) -> Result<Self, Error> {
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let mut lines = text.split_inclusive('\n');
        let first = lines.next().ok_or(Error::Delimiter("opening"))?;
        if first.trim_end() != "---" {
            return Err(Error::Delimiter("opening"));
        }
        let mut offset = first.len();
        for line in lines {
            if line.trim_end() == "---" {
                let metadata: Metadata = serde_saphyr::from_str(&text[first.len()..offset])
                    .map_err(|err| Error::Yaml(Box::new(err)))?;
                metadata.validate(directory_name)?;
                return Ok(Self {
                    metadata,
                    body: text[offset + line.len()..].to_owned(),
                });
            }
            offset += line.len();
        }
        Err(Error::Delimiter("closing"))
    }
}

impl Metadata {
    /// The name itself was checked when the front matter was deserialized
    /// into a [`SkillName`]; the directory check needs the directory too.
    fn validate(&self, directory: &str) -> Result<(), Error> {
        if !directory.nfkc().eq(self.name.as_str().chars()) {
            return Err(Error::Field {
                field: "name",
                reason: "must match the parent directory name",
            });
        }
        if self.description.trim().is_empty() || self.description.chars().count() > 1024 {
            return Err(Error::Field {
                field: "description",
                reason: "must contain 1–1024 characters and include non-whitespace text",
            });
        }
        if self
            .compatibility
            .as_ref()
            .is_some_and(|s| s.trim().is_empty() || s.chars().count() > 500)
        {
            return Err(Error::Field {
                field: "compatibility",
                reason: "must contain 1–500 characters when present",
            });
        }
        Ok(())
    }
}
