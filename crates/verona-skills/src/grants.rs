//! Host-authorized, activation-specific skill allowances (#249, spec 11.1 and 12.1).
//!
//! A skill can request a permission but cannot give it to itself. The
//! immutable receipt records the intersection at activation. A host can
//! subsequently tighten the ceiling, including when resuming a session.

use crate::{
    skill::{Skill, SkillName},
    snapshot::{Available, Snapshot},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};
use thiserror::Error;
use verona_config::{
    load::{Config, ConfigError},
    schema::PERMISSIONS,
};
use verona_model::{
    capability::Manual,
    entry::{CapabilityAction, EntryBody},
    id::{EntryId, ObjectRef},
    tree,
};
use verona_permissions::{
    claude::{ImportError, skill_allowances},
    rule::{Layer, Rule, RuleSet},
};

#[derive(Deserialize, Default)]
struct Permissions {
    #[serde(default)]
    skill_grants: Vec<Approval>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    manifest: PathBuf,
    allow: String,
}

/// A malformed host approval. No part of an invalid policy takes effect.
#[derive(Debug, Error)]
#[expect(clippy::error_impl_error, reason = "renamed by #790")]
pub enum Error {
    /// The configuration or the approval table could not be decoded.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Manifest paths must identify exactly one installed source.
    #[error("permissions.skill_grants requires unique absolute manifest paths without '..'")]
    Path,
    /// A requested ceiling is not representable by the permission matcher.
    #[error("invalid permissions.skill_grants allow list")]
    Rules(#[from] ImportError),
}

/// Explicit ceilings on grants, keyed by absolute discovery path. The default
/// authorizes nothing. Host ceilings do not themselves add standing rules.
#[derive(Debug, Clone, Default)]
pub struct Policy {
    ceilings: BTreeMap<PathBuf, Vec<Rule>>,
    untrusted_workspace: Option<PathBuf>,
}

/// Permit stored by an activation's control grant. Each rule was requested
/// by the frozen skill and pre-approved by the host for this manifest.
///
/// A permit does not read back when one of its rules has a field that [`Rule`]
/// does not know, so none of its rules apply (#1227). An unknown field beside
/// `rules` is ignored: [`Policy::include`] applies only rules that the host's
/// current settings approve too. Adding `deny_unknown_fields` here would
/// reject the `type` tag and with it every permit.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename = "verona_skill_activation")]
pub struct Permit {
    name: SkillName,
    manifest: PathBuf,
    manual_ref: ObjectRef,
    activation: EntryId,
    rules: Vec<Rule>,
}

impl Policy {
    /// Load host settings for the canonical workspace root. A checkout can
    /// never supply its own ceiling, even after workspace trust is granted.
    ///
    /// # Errors
    /// Rejects malformed rules and relative or duplicate manifest paths.
    pub fn from_config(config: &Config, workspace: &Path) -> Result<Self, Error> {
        let permissions: Permissions = config
            .host_settings()?
            .section(&PERMISSIONS)?
            .unwrap_or_default();
        let mut ceilings = BTreeMap::new();
        for Approval { manifest, allow } in permissions.skill_grants {
            if !manifest.is_absolute()
                || manifest
                    .components()
                    .any(|part| part == Component::ParentDir)
                || ceilings
                    .insert(manifest, skill_allowances(&allow)?)
                    .is_some()
            {
                return Err(Error::Path);
            }
        }
        Ok(Self {
            ceilings,
            untrusted_workspace: (!config.workspace_trusted()).then(|| workspace.to_owned()),
        })
    }

    fn ceiling(&self, skill: &Available) -> Option<&[Rule]> {
        if let Some(root) = &self.untrusted_workspace
            && (skill.path.starts_with(root) || skill.package_root.starts_with(root))
        {
            return None;
        }
        self.ceilings.get(&skill.path).map(Vec::as_slice)
    }

    /// Whether the host pre-approved any rules for this installed source.
    #[must_use]
    pub fn authorizes(&self, skill: &Available) -> bool {
        self.ceiling(skill).is_some_and(|rules| !rules.is_empty())
    }

    /// Intersect approved rules with a complete, frozen manifest. Unsupported
    /// declarations invalidate the entire request without disabling the skill.
    #[must_use]
    pub fn activate(
        &self,
        skill: &Available,
        manual: &Manual,
        activation: EntryId,
    ) -> Option<Permit> {
        let ceiling = self.ceiling(skill)?;
        let allowed = Skill::parse(skill.name.as_str(), &manual.body)
            .ok()?
            .metadata
            .allowed_tools?;
        let rules = intersection(skill_allowances(&allowed).ok()?, ceiling);
        (manual.name == skill.name.as_str() && !rules.is_empty()).then(|| Permit {
            name: skill.name.clone(),
            manifest: skill.path.clone(),
            manual_ref: skill.manual_ref,
            activation,
            rules,
        })
    }

    /// Recheck a live control grant against the host ceiling, catalog winner
    /// and selected activation. Removing or copying a manual cannot turn its
    /// old grant into authority for a new activation.
    pub fn include(
        &self,
        permit: Permit,
        catalog: &Snapshot,
        path: &tree::Path,
        rules: &mut RuleSet,
    ) {
        let Some(skill) = catalog.package(&permit.name) else {
            return;
        };
        let Some(ceiling) = self.ceiling(skill) else {
            return;
        };
        if skill.path != permit.manifest || skill.manual_ref != permit.manual_ref {
            return;
        }
        let selected = path.iter_rev().find_map(|entry| match entry.body {
            EntryBody::Capability {
                action,
                capability_ref,
            } if capability_ref == permit.manual_ref => Some((entry.id(), action)),
            _ => None,
        });
        if selected == Some((permit.activation, CapabilityAction::Add)) {
            for rule in intersection(permit.rules, ceiling) {
                rules.push(Layer::Session, rule);
            }
        }
    }
}

// Compare parsed rules for equality. Matching only a tool name would let a
// broader command glob or a different path through the host ceiling.
fn intersection(requested: Vec<Rule>, ceiling: &[Rule]) -> Vec<Rule> {
    let mut approved: HashSet<_> = ceiling.iter().collect();
    requested
        .into_iter()
        .filter(|rule| approved.remove(rule))
        .collect()
}

#[cfg(test)]
mod tests;
