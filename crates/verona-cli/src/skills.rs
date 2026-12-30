//! Skill discovery shared by headless sessions and offline diagnostics (#207).
use verona_config::{boundary::DiscoveryGate, load::PROJECT_DIR, paths::StorageLayout};
use verona_instructions::{
    InstructionScope, SearchPlan,
    layouts::{HarnessHomes, LayoutReport},
};
use verona_skills::discover::{self, Discovery, Root};

#[cfg(test)]
mod tests;

pub(crate) fn discover(
    layout: &StorageLayout,
    plan: &SearchPlan,
    homes: &HarnessHomes,
    paths: &LayoutReport,
    gate: &DiscoveryGate<'_>,
) -> Discovery {
    let mut roots = Vec::new();
    for dir in plan.project_dirs().into_iter().rev() {
        roots.push(Root {
            directory: dir.join(PROJECT_DIR).join("skills"),
            boundary: plan.root.clone(),
        });
        for item in paths.skill_dirs().filter(|item| {
            item.scope == InstructionScope::Project
                && item.path.parent().and_then(std::path::Path::parent) == Some(dir.as_path())
        }) {
            roots.push(Root {
                directory: item.path.clone(),
                boundary: plan.root.clone(),
            });
        }
    }
    roots.push(Root {
        directory: layout.config_dir().join("skills"),
        boundary: layout.config_dir().to_owned(),
    });
    for item in paths
        .skill_dirs()
        .filter(|item| item.scope == InstructionScope::User)
    {
        let boundary = homes
            .home
            .as_deref()
            .filter(|home| item.path.starts_with(home))
            .unwrap_or_else(|| item.path.parent().unwrap_or(&item.path));
        roots.push(Root {
            directory: item.path.clone(),
            boundary: boundary.to_owned(),
        });
    }
    discover::discover(&roots, gate)
}
