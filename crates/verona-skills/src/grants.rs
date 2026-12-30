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
use std::path::{Component, PathBuf};
use thiserror::Error;
use verona_config::{
    layer::Source,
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
use verona_types::{AbsolutePath, ConfigRoot};

#[derive(Deserialize, Default)]
struct Permissions {
    #[serde(default)]
    skill_grants: Vec<Approval>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    manifest: AbsolutePath,
    allow: String,
}

/// A malformed host approval. No part of an invalid policy takes effect.
#[derive(Debug, Error)]
pub enum SkillGrantsError {
    /// The configuration or the approval table could not be decoded.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// A requested ceiling is not representable by the permission matcher.
    #[error(
        "{}key `permissions.skill_grants`: invalid allow list",
        at.as_ref().map_or_default(|at| format!("{at}: "))
    )]
    Rules {
        /// Where the approvals are set, without a `-c` argument's text.
        at: Option<Source>,
        /// The entries that cannot be imported.
        source: ImportError,
    },
}

/// Explicit ceilings on grants, keyed by absolute discovery path. The default
/// authorizes nothing. Host ceilings do not themselves add standing rules.
#[derive(Debug, Clone, Default)]
pub struct Policy {
    ceilings: BTreeMap<AbsolutePath, Vec<Rule>>,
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
    /// Load host settings for the workspace, whose config root must be
    /// canonical. A checkout can never supply its own ceiling, even after
    /// workspace trust is granted.
    ///
    /// # Errors
    /// Rejects malformed rules and relative or duplicate manifest paths. The
    /// error names the key and where the host sets it.
    pub fn from_config(config: &Config, workspace: &ConfigRoot) -> Result<Self, SkillGrantsError> {
        let host = config.host_settings()?;
        let permissions: Permissions = host.section(&PERMISSIONS)?.unwrap_or_default();
        let key = PERMISSIONS.key(["skill_grants"]);
        let mut ceilings = BTreeMap::new();
        for Approval { manifest, allow } in permissions.skill_grants {
            let rules = skill_allowances(&allow).map_err(|source| SkillGrantsError::Rules {
                at: host.locate(&key).map(Source::without_override_value),
                source,
            })?;
            // A manifest path must identify exactly one installed source.
            let mut parts = manifest.as_path().components();
            if parts.any(|part| part == Component::ParentDir)
                || ceilings.insert(manifest, rules).is_some()
            {
                let message = "expected unique absolute manifest paths without '..'";
                return Err(host.invalid(key, message).into());
            }
        }
        Ok(Self {
            ceilings,
            untrusted_workspace: (!config.workspace_trusted())
                .then(|| workspace.as_path().to_owned()),
        })
    }

    fn ceiling(&self, skill: &Available) -> Option<&[Rule]> {
        if let Some(root) = &self.untrusted_workspace
            && (skill.path.starts_with(root) || skill.package_root.starts_with(root))
        {
            return None;
        }
        self.ceilings.get(skill.path.as_path()).map(Vec::as_slice)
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
