//! An optional skill for an ordinary enter proposal (#275, spec 11.1 and 13.2).
//!
//! Its manual follows the opening acknowledgment inside the new region. A
//! finish replaces that region and the acknowledgment with a single result.

use crate::{
    skill::SkillName,
    snapshot::{Available, Snapshot},
};
use serde_json::{Value, json};
use verona_model::{
    capability,
    entry::{CapabilityAction, Retention},
    id::EntryId,
    transition::NewEntry,
    tree::Path,
};

/// Extend the enter tool's object schema only when the epoch offers both
/// scope control and the native skill loader.
pub fn extend_schema(schema: &mut Value) {
    let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) else {
        return;
    };
    properties.insert("skill".into(), json!({
        "type":"string",
        "minLength":1,
        "description":"Load this installed skill in the new scope. Its instructions leave context when the scope finishes. Use a skill that is not already active."
    }));
}

/// A selected skill and the identity of its new region-scoped entry.
#[derive(Clone, Debug)]
pub struct ScopedSkill {
    /// The winning manifest from the frozen epoch.
    pub skill: Available,
    /// The entry that identifies this activation.
    pub entry_id: EntryId,
}

/// Why the enter tool cannot load a skill in the new scope. The model reads
/// the message, so its text is part of the tool's behavior.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScopedSkillError {
    /// The frozen catalog has no skill of this name.
    #[error("unknown skill {:?} in the frozen catalog", .0.as_str())]
    Unknown(SkillName),
    /// The skill is already active in an outer region.
    #[error("Skill {:?} is already active outside the proposed scope.", .0.as_str())]
    Active(SkillName),
}

impl ScopedSkill {
    /// Resolve a new activation, retaining all earlier loads outside the region.
    ///
    /// # Errors
    /// Rejects an unknown name or a skill already active in an outer region.
    pub fn resolve(
        catalog: &Snapshot,
        path: &Path,
        name: &SkillName,
        entry_id: EntryId,
    ) -> Result<Self, ScopedSkillError> {
        let skill = catalog
            .package(name)
            .ok_or_else(|| ScopedSkillError::Unknown(name.clone()))?;
        if capability::active(path).contains(&skill.manual_ref) {
            return Err(ScopedSkillError::Active(name.clone()));
        }
        Ok(Self {
            skill: skill.clone(),
            entry_id,
        })
    }

    /// The manual load to place immediately after the opening acknowledgment.
    #[must_use]
    pub fn entry(&self) -> NewEntry {
        capability::entry(
            self.entry_id,
            self.skill.manual_ref,
            CapabilityAction::Add,
            Retention::Region,
        )
    }
}
