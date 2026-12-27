//! Literal native manuals read from a captured inventory (#1585).

use std::{collections::BTreeSet, fmt, str};

use serde::{Deserialize, Serialize};
use verona_config::packages::{Package, PackageError, PackageFile, decode_manifest};
use verona_model::capability::{CapabilityError, Manual};
use verona_types::{
    Blake3Digest, FrontMatter, UnclosedFrontMatter,
    resource::{ResourceKind, ResourceLabel, ResourceName},
};

/// A declaration or selection that cannot produce immutable guidance.
#[derive(Debug, thiserror::Error)]
pub enum ManualError {
    /// The caller supplied an invalid alias or section key.
    #[error(transparent)]
    Name(#[from] verona_types::resource::LabelError),
    /// A file is missing, undeclared or the wrong kind.
    #[error("manual source is unavailable")]
    Missing,
    /// Only literal UTF-8 text is supported.
    #[error("manual text is not UTF-8")]
    Text(#[from] str::Utf8Error),
    /// The front matter did not have a closing delimiter.
    #[error(transparent)]
    Delimiter(#[from] UnclosedFrontMatter),
    /// Unsupported fields or invalid YAML.
    #[error(transparent)]
    Metadata(#[from] PackageError),
    /// The index text or body is invalid.
    #[error(transparent)]
    Content(#[from] CapabilityError),
    /// A section key or file was used more than once.
    #[error("duplicate manual section")]
    Duplicate,
    /// Only declared sections are selectable.
    #[error("manual section is unavailable")]
    Section,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    name: Option<ResourceName>,
    description: Option<String>,
    #[serde(default)]
    sections: Vec<Section>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Section {
    key: ResourceName,
    description: String,
    source: PackageFile,
}

/// The content of one capability entry. Only the host supplies the file
/// identity. There is no input, evaluation context or executable field.
#[derive(Serialize)]
pub struct ManualFragment {
    #[serde(flatten)]
    manual: Manual,
    section: Option<ResourceName>,
    source: PackageFile,
}

impl fmt::Debug for ManualFragment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ManualFragment")
            .field("section", &self.section)
            .finish_non_exhaustive()
    }
}

impl ManualFragment {
    /// Ordinary capability content, including the complete literal body.
    #[must_use]
    pub const fn manual(&self) -> &Manual {
        &self.manual
    }

    /// The root body has no section key.
    #[must_use]
    pub const fn section(&self) -> Option<&ResourceName> {
        self.section.as_ref()
    }

    /// The source inside the recorded package, never a path to reopen.
    #[must_use]
    pub const fn source(&self) -> &PackageFile {
        &self.source
    }
}

/// A complete registration, with the root first, then sections in author order.
#[derive(Debug)]
pub struct StaticManual {
    label: ResourceLabel,
    revision: Blake3Digest,
    fragments: Vec<ManualFragment>,
}

impl StaticManual {
    /// Parse a resolved manual from the package and revision chosen by the host.
    /// This consumes no ambient state and follows no links in the text.
    ///
    /// # Errors
    ///
    /// Rejects a missing or malformed declaration or any invalid section,
    /// including sections the caller does not plan to load.
    pub fn parse(
        package: &Package,
        label: ResourceLabel,
        revision: Blake3Digest,
    ) -> Result<Self, ManualError> {
        let declaration = package
            .resources()
            .get(&label.name)
            .filter(|d| d.kind == ResourceKind::Manual)
            .ok_or(ManualError::Missing)?;
        let bytes = package.source(&label.name).ok_or(ManualError::Missing)?;
        let parts = FrontMatter::split(str::from_utf8(bytes)?)?;
        let header = match parts.yaml() {
            Some(yaml) if !yaml.trim().is_empty() => decode_manifest::<Header>(yaml.as_bytes())?,
            _ => Header::default(),
        };
        let name = header.name.as_ref().unwrap_or(&label.name).to_string();
        let mut fragments = Vec::with_capacity(header.sections.len() + 1);
        let mut sources = BTreeSet::from([declaration.source.clone()]);
        let mut keys = BTreeSet::new();
        let root = Manual {
            description: header.description.unwrap_or_else(|| name.clone()),
            name: name.clone(),
            body: parts.body().to_owned(),
        };
        root.validate()?;
        fragments.push(ManualFragment {
            manual: root,
            section: None,
            source: declaration.source.clone(),
        });
        for section in header.sections {
            // No repeated expansion of one large asset under many keys.
            if !keys.insert(section.key.clone()) || !sources.insert(section.source.clone()) {
                return Err(ManualError::Duplicate);
            }
            let bytes = package.asset(&section.source).ok_or(ManualError::Missing)?;
            let manual = Manual {
                name: name.clone(),
                description: section.description,
                body: str::from_utf8(bytes)?.to_owned(),
            };
            manual.validate()?;
            fragments.push(ManualFragment {
                manual,
                section: Some(section.key),
                source: section.source,
            });
        }
        Ok(Self {
            label,
            revision,
            fragments,
        })
    }

    /// Absolute identity, independent of any spelling offered to a caller.
    #[must_use]
    pub const fn label(&self) -> &ResourceLabel {
        &self.label
    }

    /// Immutable package revision captured by the host.
    #[must_use]
    pub const fn revision(&self) -> Blake3Digest {
        self.revision
    }

    /// Select all fragments or one declared section.
    ///
    /// # Errors
    ///
    /// An unknown key cannot fall back to the whole manual.
    pub fn select(&self, section: Option<&ResourceName>) -> Result<&[ManualFragment], ManualError> {
        let Some(key) = section else {
            return Ok(&self.fragments);
        };
        self.fragments
            .iter()
            .find(|fragment| fragment.section() == Some(key))
            .map(std::slice::from_ref)
            .ok_or(ManualError::Section)
    }
}
