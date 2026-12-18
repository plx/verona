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
    ) -> Result<Self, String> {
        let skill = catalog
            .package(name)
            .ok_or_else(|| format!("unknown skill {:?} in the frozen catalog", name.as_str()))?;
        if capability::active(path).contains(&skill.manual_ref) {
            return Err(format!(
                "Skill {:?} is already active outside the proposed scope.",
                name.as_str()
            ));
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
