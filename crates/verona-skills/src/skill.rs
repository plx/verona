//! Agent Skills frontmatter and Markdown bodies (#179).

use std::collections::BTreeMap;

use serde::Deserialize;
use thiserror::Error;
use unicode_normalization::UnicodeNormalization;

/// Metadata from the versioned skill file. Experimental allowed-tools is a
/// declaration from the author and conveys no host permission by itself.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Metadata {
    /// Skill name, matching the containing directory in Unicode NFKC form.
    pub name: String,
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
                let mut metadata: Metadata = serde_saphyr::from_str(&text[first.len()..offset])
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
    fn validate(&mut self, directory: &str) -> Result<(), Error> {
        self.name = self.name.nfkc().collect();
        let name = self.name.as_str();
        let invalid = |reason| Error::Field {
            field: "name",
            reason,
        };
        if !(1..=64).contains(&name.chars().count()) {
            return Err(invalid("must contain 1–64 characters"));
        }
        if name.starts_with('-') || name.ends_with('-') || name.contains("--") {
            return Err(invalid("hyphens must be single and internal"));
        }
        if name != name.to_lowercase() || !name.chars().all(|c| c.is_alphanumeric() || c == '-') {
            return Err(invalid("use lowercase letters, numbers or hyphens"));
        }
        if !directory.nfkc().eq(name.chars()) {
            return Err(invalid("must match the parent directory name"));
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
