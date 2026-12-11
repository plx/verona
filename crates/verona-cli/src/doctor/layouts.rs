//! Offline diagnostics for discovered harness resources (#171).

use super::{Report, Status};
use crate::settings;
use std::{collections::BTreeSet, fs::File, io::Read, path::Path};
use verona_config::{load::Config, paths::StorageLayout};
use verona_instructions::{
    InstructionScope, InstructionSnapshot,
    layouts::{Harness, HarnessHomes, LayoutKind, LayoutPath, LayoutReport},
};
use verona_skills::discover::{self, Root};

pub(super) fn check(
    report: &mut Report,
    cwd: &Path,
    layout: &StorageLayout,
    config: &Config,
    host: &Config,
) -> anyhow::Result<()> {
    let settings = settings::instruction_settings(config, host)?;
    let claude = settings.sources.claude;
    let homes = HarnessHomes::from_env();
    let loader = settings::instruction_loader(cwd, layout, settings, homes.clone());
    let plan = loader.plan()?;
    if claude {
        super::check_manifest(report, &plan.root.join(".mcp.json"));
    }
    let paths = loader.harness_layouts()?;
    let roots = paths
        .skill_dirs()
        .map(|item| {
            let boundary = match item.scope {
                InstructionScope::Project => plan.root.as_path(),
                InstructionScope::User => homes
                    .home
                    .as_deref()
                    .filter(|p| item.path.starts_with(p))
                    .unwrap_or_else(|| item.path.parent().unwrap_or(&item.path)),
            };
            Root {
                directory: item.path.clone(),
                boundary: boundary.to_owned(),
            }
        })
        .collect::<Vec<_>>();
    let skills = discover::discover(&roots);
    for skill in skills.skills {
        report.add(
            "layouts.skill",
            Status::Ok,
            format!("{} ({})", skill.path.display(), skill.skill.metadata.name),
            None,
        );
    }
    for problem in skills.problems {
        // Format errors can include literal values from a private manifest.
        let message = match problem.cause {
            discover::Cause::Format(_) => "invalid skill manifest".to_owned(),
            other => other.to_string(),
        };
        report.add(
            "layouts.skill",
            Status::Warning,
            format!("{} ({message})", problem.path.display()),
            None,
        );
    }
    describe(report, paths, &loader.load()?, &plan.root);
    Ok(())
}

fn describe(
    report: &mut Report,
    layouts: LayoutReport,
    snapshot: &InstructionSnapshot,
    project: &Path,
) {
    for item in layouts.paths {
        let source = match item.source {
            Harness::Claude => "claude",
            Harness::Codex => "codex",
            Harness::Agents => "agents",
        };
        let kind = match item.kind {
            LayoutKind::Instruction => "instruction",
            LayoutKind::SkillDirectory => "skills",
            LayoutKind::McpConfig => "mcp",
        };
        let name = format!("layouts.{source}.{kind}");
        let (status, state) = match usage(&item, snapshot, project) {
            Ok(state) => (Status::Ok, state),
            Err(detail) => (Status::Warning, detail),
        };
        report.add(
            name,
            status,
            format!("{} ({state})", item.path.display()),
            None,
        );
    }
}

fn usage(
    item: &LayoutPath,
    snapshot: &InstructionSnapshot,
    project: &Path,
) -> Result<String, String> {
    if !item.enabled {
        return Ok("disabled by configuration".into());
    }
    if let Some(error) = &item.error {
        return Err(error.clone());
    }
    match item.kind {
        LayoutKind::Instruction => {
            if let Some(file) = snapshot.files.iter().find(|f| f.path == item.path) {
                Ok(if file.truncated {
                    "Limited by the instruction byte cap"
                } else {
                    "Loaded in prompt"
                }
                .into())
            } else if let Some(skipped) = snapshot.skipped.iter().find(|f| f.path == item.path) {
                Err(skipped.reason.clone())
            } else {
                Ok("Alternate instruction path".into())
            }
        }
        LayoutKind::SkillDirectory => Ok("Available for skill discovery".into()),
        LayoutKind::McpConfig
            if item.source == Harness::Claude && item.scope == InstructionScope::Project =>
        {
            Ok("Checked by the project MCP diagnostic".into())
        }
        LayoutKind::McpConfig => {
            let names = mcp_names(item, project)?;
            Ok(if names.is_empty() {
                "no MCP servers declared for this project".into()
            } else {
                format!(
                    "declared servers: {}",
                    names.into_iter().collect::<Vec<_>>().join(", ")
                )
            })
        }
    }
}

// A foreign config can contain provider credentials or commands. Inspect only
// server names at the applicable scopes and omit parser input from diagnostics.
fn mcp_names(item: &LayoutPath, project: &Path) -> Result<BTreeSet<String>, &'static str> {
    const MAX_BYTES: u64 = 1024 * 1024;
    let mut text = String::new();
    File::open(&item.path)
        .and_then(|f| f.take(MAX_BYTES + 1).read_to_string(&mut text))
        .map_err(|_| "cannot read configuration as UTF-8")?;
    if text.len() as u64 > MAX_BYTES {
        return Err("MCP discovery file exceeds 1 MiB");
    }
    if item.source == Harness::Codex {
        let config = text
            .parse::<toml::Table>()
            .map_err(|_| "invalid Codex configuration TOML")?;
        let Some(servers) = config.get("mcp_servers") else {
            return Ok(BTreeSet::new());
        };
        return servers
            .as_table()
            .map(|table| table.keys().cloned().collect())
            .ok_or("mcp_servers must be a table");
    }
    let config = serde_json::from_str::<serde_json::Value>(&text)
        .map_err(|_| "invalid Claude configuration JSON")?;
    let local = project
        .to_str()
        .and_then(|project| config.get("projects")?.get(project)?.get("mcpServers"));
    let mut names = BTreeSet::new();
    for servers in [config.get("mcpServers"), local].into_iter().flatten() {
        names.extend(
            servers
                .as_object()
                .ok_or("mcpServers must be an object")?
                .keys()
                .cloned(),
        );
    }
    Ok(names)
}
