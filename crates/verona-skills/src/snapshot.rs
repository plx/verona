//! Freeze the available skills and select a bounded metadata listing for one epoch (#207).

mod manual;
pub use manual::{ManualError, ManualFragment, StaticManual};

use crate::{discover::Discovery, skill::SkillName};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::PathBuf};
use verona_model::{
    capability::{Index, Manual},
    id::ObjectRef,
};

/// Maximum UTF-8 bytes of the headless skill listing, including its heading and separators.
pub const DEFAULT_LISTING_BYTES: usize = 8192;

/// Whether an available skill reached the epoch's capability index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Inclusion {
    /// This exact manifest supplies the advertised name.
    Listed,
    /// A higher-precedence source of the same name wins.
    Shadowed,
    /// The full metadata line would exceed the listing limit.
    OverLimit,
}

/// One valid manifest in discovery order, including its immutable activation content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Available {
    /// Exact skill invocation name.
    pub name: SkillName,
    /// Single-line model-visible description.
    pub description: String,
    /// Discovered SKILL.md path.
    pub path: PathBuf,
    /// Resolved package directory containing its bundled files.
    pub package_root: PathBuf,
    /// Filesystem boundary selected by the host when discovering this package.
    pub boundary: PathBuf,
    /// Immutable manual with the exact manifest source, including its metadata.
    pub manual_ref: ObjectRef,
    /// Why this source was included or omitted.
    pub inclusion: Inclusion,
}

/// What was available and what was selected before the epoch started. Its
/// caller records the actual request separately to establish what the provider received.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Maximum bytes allotted to the rendered skill listing.
    pub max_listing_bytes: usize,
    /// Every valid source, including shadowed and size-limited entries.
    pub available: Vec<Available>,
}

impl Snapshot {
    /// Freezes every manifest once and chooses complete listing lines. A large skill
    /// can be omitted while a later, smaller one still fits. Discovery order determines
    /// precedence and budget allocation; the capability index renders by name.
    /// The recorder stores each manual and includes it in its index when requested.
    ///
    /// # Errors
    /// Returns the recorder's failure when it cannot persist a manual or include its listing.
    pub fn capture<E>(
        discovery: &Discovery,
        max_listing_bytes: usize,
        mut record: impl FnMut(&Manual, Inclusion) -> Result<ObjectRef, E>,
    ) -> Result<Self, E> {
        let mut seen = BTreeSet::new();
        let mut used = 0usize;
        let mut available = Vec::new();
        for item in &discovery.skills {
            let metadata = &item.skill.metadata;
            let description = metadata
                .description
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .replace(char::is_control, "�");
            let manual = Manual {
                name: metadata.name.as_str().to_owned(),
                description,
                body: item.source.clone(),
            };
            let inclusion = if seen.insert(&metadata.name) {
                let separator = if used == 0 { Index::HEADING.len() } else { 1 };
                let needed = manual.listing_line().len() + separator;
                if needed <= max_listing_bytes.saturating_sub(used) {
                    used += needed;
                    Inclusion::Listed
                } else {
                    Inclusion::OverLimit
                }
            } else {
                Inclusion::Shadowed
            };
            let manual_ref = record(&manual, inclusion)?;
            available.push(Available {
                name: metadata.name.clone(),
                description: manual.description,
                path: item.path.clone(),
                package_root: item.package_root.clone(),
                boundary: item.root.boundary.clone(),
                manual_ref,
                inclusion,
            });
        }
        Ok(Self {
            max_listing_bytes,
            available,
        })
    }

    /// Exact listed source for a name, with its recorded filesystem boundary and content reference.
    #[must_use]
    pub fn listed(&self, name: &SkillName) -> Option<&Available> {
        self.available
            .iter()
            .find(|entry| entry.name == *name && entry.inclusion == Inclusion::Listed)
    }
}
