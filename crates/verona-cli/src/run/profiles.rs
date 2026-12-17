//! Resolve native and compatibility child profiles for the headless host (#238).

use crate::settings::providers::BuiltinProvider;
use std::{collections::BTreeMap, path::Path};
use verona_catalog::model::Catalog;
use verona_commands::{
    agent::{Agent, ModelPin},
    claude::{self, Sources},
    discover::{self, Origin},
};
use verona_config::paths::StorageLayout;
use verona_instructions::layouts::HarnessHomes;
use verona_tools::registry::ToolRegistry;

// Claude subagent profiles name Anthropic models by alias.
pub(super) fn aliases(catalog: &Catalog) -> BTreeMap<String, ModelPin> {
    let anthropic = BuiltinProvider::Anthropic.id();
    catalog
        .models()
        .filter(|m| m.provider.as_str() == anthropic)
        .flat_map(|model| {
            model.aliases.iter().map(|name| {
                (
                    name.clone(),
                    ModelPin {
                        provider: anthropic.into(),
                        model: model.id.as_str().into(),
                    },
                )
            })
        })
        .collect()
}

pub(super) fn load(
    layout: &StorageLayout,
    project: &Path,
    claude: bool,
    tools: &ToolRegistry,
    models: BTreeMap<String, ModelPin>,
) -> Vec<Agent> {
    let native = discover::discover_agents(layout, project);
    let mut profiles = native.agents;
    for problem in native.problems {
        tracing::warn!(%problem, "skipping invalid child agent profile");
    }
    if claude {
        let homes = HarnessHomes::from_env();
        let sources = Sources {
            tools: tools
                .names()
                .chain([
                    "child_spawn",
                    "child_send",
                    "child_wait",
                    "read_spill",
                    "archive_search",
                    "archive_load",
                ])
                .map(str::to_owned)
                .collect(),
            models,
        };
        let imported = claude::discover_agents(project, homes.claude.as_deref(), &sources);
        for problem in imported.problems {
            tracing::warn!(%problem, "skipping invalid Claude subagent");
        }
        for warning in imported.warnings {
            tracing::warn!(path = %warning.path.display(), field = %warning.message, "partially imported Claude subagent");
        }
        profiles.extend(imported.definitions);
        // Stable sort retains Verona before Claude within each scope.
        profiles.sort_by_key(|p| p.origin == Origin::User);
    }
    profiles.into_iter().map(|p| p.agent).collect()
}
