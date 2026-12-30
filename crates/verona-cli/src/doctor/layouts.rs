//! Offline diagnostics for discovered harness resources (#171).

use super::{Report, Status};
use crate::settings;
use std::{collections::BTreeSet, fs::File, io::Read, path::Path};
use verona_config::{layer::Location, load::Config, paths::StorageLayout};
use verona_instructions::{
    InstructionScope, InstructionSnapshot, config_root,
    layouts::{Harness, LayoutKind, LayoutPath, LayoutReport},
};
use verona_mcp::config::{Inspection, MAX_MANIFEST_BYTES};
use verona_skills::discover;
use verona_types::{AbsolutePath, ByteSize, layout::PROJECT_MCP_MANIFEST};

const CUT: &str = "Limited by the instruction byte cap";

pub(super) fn check(
    report: &mut Report,
    cwd: &AbsolutePath,
    layout: &StorageLayout,
    config: &Config,
    host: &Config,
) -> anyhow::Result<()> {
    let settings = settings::instruction_settings(config, host)?;
    let claude_agents = settings.sources.claude;
    let homes = settings::harness_homes();
    let loader = settings::instruction_loader(cwd.as_path(), layout, settings, homes.clone());
    let root = config_root(cwd)?;
    let (claude, inspection) = settings::inspect_mcp_servers(config, host, layout, cwd)?;
    super::check_servers(report, &inspection);
    if let (Some(path), Err(error)) = (&claude.state, &inspection.claude_state) {
        super::check_claude_state(report, path, error);
    }
    if claude.manifest {
        super::check_manifest(
            report,
            &root.as_path().join(PROJECT_MCP_MANIFEST),
            &inspection.project,
            config.workspace_trusted(),
        );
    }
    let mut paths = loader.harness_layouts()?;
    // A checkout can enable instructions while the host still forbids execution.
    for item in &mut paths.paths {
        if item.source == Harness::Claude && item.kind == LayoutKind::McpConfig {
            item.enabled = match item.scope {
                InstructionScope::Project => claude.manifest,
                InstructionScope::User => claude.state.is_some(),
            };
        }
    }
    let home = settings::permission_home();
    let snapshot = match settings::validate_permissions(config, host, cwd.as_path(), home) {
        Ok(rules) => {
            let reads = settings::reads(rules, settings::visibility(config)?);
            let files = settings::ProjectFiles::new(cwd, &reads)?;
            super::agents::check(report, cwd, layout, &files, host, claude_agents)?;
            let loader = loader.with_root(files.root.as_path());
            let skills = crate::skills::discover(
                layout,
                &loader.plan()?,
                &homes,
                &paths,
                files.gate.as_ref(),
            );
            describe_skills(report, skills);
            Some(settings::start_instructions(&loader, &reads, cwd.as_path())?.snapshot)
        }
        // The permissions check reports the error. No session starts with it.
        Err(_) => None,
    };
    describe(report, paths, snapshot.as_ref(), &inspection);
    Ok(())
}

fn describe_skills(report: &mut Report, skills: discover::Discovery) {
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
}

fn describe(
    report: &mut Report,
    layouts: LayoutReport,
    snapshot: Option<&InstructionSnapshot>,
    inspection: &Inspection,
) {
    let mut shown = BTreeSet::new();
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
        let (status, state) = match usage(&item, snapshot, inspection) {
            Ok(state) => (Status::Ok, state),
            Err(detail) => (Status::Warning, detail),
        };
        let message = format!("{} ({state})", item.path.display());
        shown.insert(message.clone());
        report.add(name, status, message, None);
    }
    // The layouts leave out imports, project `AGENTS.md` files and Verona's
    // own configuration directory. Startup logs point here for all of them
    // (#1180).
    let Some(snapshot) = snapshot else {
        return;
    };
    let skipped = snapshot
        .skipped
        .iter()
        .map(|file| (&file.path, Status::Warning, file.reason.as_str()));
    let cut = snapshot
        .files
        .iter()
        .filter(|file| file.truncated)
        .map(|file| (&file.path, Status::Ok, CUT));
    for (path, status, state) in skipped.chain(cut) {
        let message = format!("{} ({state})", path.display());
        if shown.insert(message.clone()) {
            report.add("layouts.instruction", status, message, None);
        }
    }
}

fn usage(
    item: &LayoutPath,
    snapshot: Option<&InstructionSnapshot>,
    inspection: &Inspection,
) -> Result<String, String> {
    if !item.enabled {
        return Ok("disabled by configuration".into());
    }
    if let Some(error) = &item.error {
        return Err(error.clone());
    }
    match item.kind {
        LayoutKind::Instruction => {
            let Some(snapshot) = snapshot else {
                return Err("not checked, because the permission rules cannot be used".into());
            };
            if let Some(file) = snapshot.files.iter().find(|f| f.path == item.path) {
                Ok(if file.truncated {
                    CUT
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
        LayoutKind::McpConfig
            if item.source == Harness::Claude && inspection.claude_state.is_err() =>
        {
            Ok("Checked by the servers.claude diagnostic".into())
        }
        LayoutKind::McpConfig => {
            let names = mcp_names(item, inspection)?;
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
fn mcp_names(item: &LayoutPath, inspection: &Inspection) -> Result<BTreeSet<String>, String> {
    if item.source == Harness::Codex {
        return codex_mcp_names(&item.path);
    }
    match &inspection.claude_state {
        Ok(Some(servers)) => Ok(servers.iter().cloned().collect()),
        // An error has a failed check of its own.
        Ok(None) | Err(_) => Err("cannot read configuration".into()),
    }
}

// Verona does not load Codex MCP servers, so only their names are listed.
fn codex_mcp_names(path: &Path) -> Result<BTreeSet<String>, String> {
    let mut text = String::new();
    File::open(path)
        .and_then(|f| f.take(MAX_MANIFEST_BYTES + 1).read_to_string(&mut text))
        // The system's error holds no path and no content.
        .map_err(|error| format!("cannot read configuration: {error}"))?;
    if text.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(format!(
            "MCP discovery file exceeds {}",
            ByteSize::new(MAX_MANIFEST_BYTES)
        ));
    }
    let config = text.parse::<toml::Table>().map_err(|error| {
        // The parser's error quotes the line, which can hold a credential.
        let start = error.span().map_or(0, |span| span.start);
        let line = Location::from_offset(&text, start).line;
        format!("invalid Codex configuration TOML on line {line}")
    })?;
    let Some(servers) = config.get("mcp_servers") else {
        return Ok(BTreeSet::new());
    };
    servers
        .as_table()
        .map(|table| table.keys().cloned().collect())
        .ok_or_else(|| "mcp_servers must be a table".into())
}
