//! Capability indexes, loads and rebuild-time hoisting (data model spec 11.1–11.2, #217).
//!
//! The preamble advertises names and summaries. Each load references its immutable
//! manual on the selected path. A fold or rewind changes that path and therefore
//! the available capabilities. Hoisting proposes a copy for a new epoch.

use crate::{
    entry::{CapabilityAction, ContextEntry, EntryBody, Retention},
    id::{AttemptId, EntryId, ObjectRef},
    refs::EntryRef,
    transition::NewEntry,
    tree::{AttemptStack, Path, StackError},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

/// A manual or other guidance, available as ordinary content without a provider extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manual {
    /// Stable invocation name.
    pub name: String,
    /// Short, single-line description for the index.
    pub description: String,
    /// Full model-visible guidance that appears only when loaded.
    pub body: String,
}

/// An entry in a frozen preamble index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing {
    /// One line describing when to load this capability.
    pub description: String,
    /// Immutable full manual used by load entries.
    pub reference: ObjectRef,
}

/// A deterministic name-to-reference index for one epoch's preamble.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Index(BTreeMap<String, Listing>);

/// Invalid or ambiguous capability definitions.
#[derive(Debug, Error)]
pub enum CapabilityError {
    /// An index field is empty or could spill onto another index line.
    #[error("invalid capability {0}")]
    Invalid(&'static str),
    /// More than one capability claims the same name in an epoch.
    #[error("duplicate capability name {0:?}")]
    Duplicate(String),
}

impl Manual {
    /// This manual's single model-visible index line.
    #[must_use]
    pub fn listing_line(&self) -> String {
        listing_line(&self.name, &self.description)
    }

    /// Validates the index text and the full manual.
    ///
    /// # Errors
    ///
    /// Reports malformed index fields or a blank body.
    pub fn validate(&self) -> Result<(), CapabilityError> {
        if self.name.is_empty()
            || self
                .name
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(CapabilityError::Invalid("name"));
        }
        if self.description.trim().is_empty()
            || self
                .description
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        {
            return Err(CapabilityError::Invalid("description"));
        }
        if self.body.trim().is_empty() {
            return Err(CapabilityError::Invalid("body"));
        }
        Ok(())
    }
}

impl Index {
    /// Header sent for a nonempty capability index, including its line ending.
    pub const HEADING: &'static str = "Available capabilities:\n";

    /// Validates a manual and adds its content reference. A rejected entry
    /// leaves any prior listing untouched.
    ///
    /// # Errors
    ///
    /// Reports a blank body, invalid name or description, or duplicate name.
    pub fn insert(&mut self, manual: &Manual, reference: ObjectRef) -> Result<(), CapabilityError> {
        manual.validate()?;
        match self.0.entry(manual.name.clone()) {
            std::collections::btree_map::Entry::Occupied(_) => {
                Err(CapabilityError::Duplicate(manual.name.clone()))
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Listing {
                    description: manual.description.clone(),
                    reference,
                });
                Ok(())
            }
        }
    }

    /// Omit a listing before freezing an epoch's index.
    pub fn remove(&mut self, name: &str) {
        self.0.remove(name);
    }

    /// The advertised manual for an exact capability name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Listing> {
        self.0.get(name)
    }

    /// Returns true for an empty index.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// One model-visible line per capability, sorted by name.
    #[must_use]
    pub fn lines(&self) -> String {
        self.0
            .iter()
            .map(|(name, listing)| listing_line(name, &listing.description))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn listing_line(name: &str, description: &str) -> String {
    format!("{name}: {description}")
}

/// An original capability entry with the requested lifetime. Region retention
/// leaves with the current attempt. Session anchoring requires carrying it or
/// recording its disposition. Rederivable guidance keeps its trigger reference.
#[must_use]
pub fn entry(
    id: EntryId,
    reference: ObjectRef,
    action: CapabilityAction,
    retention: Retention,
) -> NewEntry {
    NewEntry::new(
        id,
        EntryBody::Capability {
            action,
            capability_ref: reference,
        },
    )
    .with_retention(retention)
}

/// Derives the set of available manuals from ordered additions and removals
/// on the selected path. Removed branches do not contribute.
#[must_use]
pub fn active(path: &Path) -> BTreeSet<ObjectRef> {
    active_among(path.entries())
}

/// The manuals that `entries` leave available, in their order. For the entries
/// that a planned transition keeps, which are not a path yet.
#[must_use]
pub fn active_among<'a>(
    entries: impl IntoIterator<Item = &'a ContextEntry>,
) -> BTreeSet<ObjectRef> {
    let mut set = BTreeSet::new();
    for entry in entries {
        if let EntryBody::Capability {
            action,
            capability_ref,
        } = entry.body
        {
            match action {
                CapabilityAction::Add => {
                    set.insert(capability_ref);
                }
                CapabilityAction::Remove => {
                    set.remove(&capability_ref);
                }
            }
        }
    }
    set
}

/// A placement for a new epoch derived from repeated rederivable loads in
/// sibling attempts. The source epoch stays intact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hoist {
    /// Nearest enclosing attempt, or the outer session region at the root.
    pub region: Option<AttemptId>,
    /// The immutable guidance object to place.
    pub capability: ObjectRef,
    /// Original trigger for this rederivable guidance.
    pub trigger: ObjectRef,
    /// Every distinct source load, in canonical identity order.
    pub sources: Vec<EntryRef>,
}

impl Hoist {
    /// Returns the replacement load for the enclosing region during a rebuild.
    /// It remains rederivable and names the original entries as its derivation.
    #[must_use]
    pub fn copy(&self, id: EntryId) -> NewEntry {
        let mut copied = entry(
            id,
            self.capability,
            CapabilityAction::Add,
            Retention::Rederivable {
                trigger_ref: self.trigger,
            },
        );
        copied.derived_from.clone_from(&self.sources);
        copied
    }
}

/// Finds the nearest region shared by repeated uses of the same triggered
/// guidance. The caller supplies selected historical paths from one session
/// and epoch. A conflicting lifetime, explicit removal or existing load in
/// the common region precludes a shared placement.
///
/// # Errors
///
/// Reports a malformed attempt stack on any examined path.
pub fn plan_hoist(
    paths: &[&Path],
    capability: ObjectRef,
    trigger: ObjectRef,
) -> Result<Option<Hoist>, StackError> {
    let mut uses = BTreeMap::new();
    let mut origin = None;
    for path in paths {
        let mut stack = AttemptStack::default();
        for item in path.entries() {
            stack.apply(item)?;
            let EntryBody::Capability {
                action,
                capability_ref,
            } = item.body
            else {
                continue;
            };
            if capability_ref != capability {
                continue;
            }
            let owner = (item.base.defined_by.session_id, item.base.epoch_id);
            if *origin.get_or_insert(owner) != owner
                || action == CapabilityAction::Remove
                || item.base.retention
                    != (Retention::Rederivable {
                        trigger_ref: trigger,
                    })
            {
                return Ok(None);
            }
            let reference = EntryRef {
                session_id: owner.0,
                entry_id: item.id(),
            };
            uses.entry(reference).or_insert_with(|| stack.attempt_ids());
        }
    }
    let mut stacks = uses.values();
    let Some(first) = stacks.next() else {
        return Ok(None);
    };
    let mut common = first.as_slice();
    for stack in stacks {
        let shared = common
            .iter()
            .zip(stack)
            .take_while(|(left, right)| left == right)
            .count();
        common = &common[..shared];
    }
    if uses.values().any(|stack| stack.len() == common.len()) {
        return Ok(None);
    }
    let region = common.last().copied();
    Ok(Some(Hoist {
        region,
        capability,
        trigger,
        sources: uses.into_keys().collect(),
    }))
}
