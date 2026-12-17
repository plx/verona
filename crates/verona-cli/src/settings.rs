//! Shared project and host configuration for run and doctor (#293).

pub(crate) mod providers;

use crate::args::ConfigOverride;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use verona_config::{
    layer::{KeyPath, Layer},
    load::{Config, Loader},
    paths::StorageLayout,
    personal::ProjectIdentity,
};
use verona_instructions::find_git_root;
use verona_permissions::claude::{SettingsSource, import_rules};
use verona_permissions::rule::{Effect, Layer as RuleLayer, Rule, RuleSet};
use verona_permissions::trust::{TrustStatus, WorkspaceTrust};
use verona_protocol::command::PermissionMode;

pub(crate) fn instruction_settings(
    config: &Config,
    host: &Config,
) -> Result<verona_instructions::imports::InstructionSettings> {
    use verona_instructions::imports::InstructionSettings;
    let mut settings = config
        .section::<InstructionSettings>("instructions")?
        .unwrap_or_default();
    settings.external_imports = host
        .section::<InstructionSettings>("instructions")?
        .unwrap_or_default()
        .external_imports;
    Ok(settings)
}

pub(crate) fn instruction_loader(
    cwd: &Path,
    layout: &StorageLayout,
    instructions: verona_instructions::imports::InstructionSettings,
    homes: verona_instructions::layouts::HarnessHomes,
) -> verona_instructions::InstructionLoader {
    verona_instructions::InstructionLoader::new(cwd)
        .with_settings(instructions)
        .with_user_dir(layout.config_dir())
        .with_harness_homes(homes)
}

pub(crate) fn working_directory(dir: Option<&Path>) -> Result<PathBuf> {
    let cwd = dir
        .unwrap_or(Path::new("."))
        .canonicalize()
        .context("resolving the working directory")?;
    if !cwd.is_dir() {
        bail!("working directory must be a directory");
    }
    Ok(cwd)
}

pub(crate) fn load(
    cwd: &Path,
    layout: &StorageLayout,
    overrides: &[ConfigOverride],
) -> Result<(Config, Config)> {
    let mut config = loader(cwd, layout, overrides)?.load()?;
    let trust = workspace_trust(cwd, layout)?;
    config.set_workspace_trusted(trust.status()? == TrustStatus::Trusted);
    // Credential helpers and provider endpoints always come from the host.
    let host = config.host_settings()?;
    Ok((config, host))
}

pub(crate) fn workspace_trust(cwd: &Path, layout: &StorageLayout) -> Result<WorkspaceTrust> {
    Ok(WorkspaceTrust::new(layout, &config_root(cwd))?)
}

pub(crate) fn approval_files(
    cwd: &Path,
    layout: &StorageLayout,
    config: &Config,
) -> Result<verona_permissions::remember::ApprovalFiles> {
    let project = ProjectIdentity::resolve(config_root(cwd))?;
    Ok(
        verona_permissions::remember::ApprovalFiles::new(layout, project)
            .with_profile(config.selected_profile())
            .with_workspace_trust(config.workspace_trusted()),
    )
}

pub(crate) fn config_root(cwd: &Path) -> PathBuf {
    find_git_root(cwd).unwrap_or_else(|| cwd.to_owned())
}

/// Execution-capable imports require both host and active source opt-ins.
pub(crate) fn claude_execution(config: &Config, host: &Config) -> Result<bool> {
    use verona_instructions::imports::InstructionSettings;
    let enabled = |settings: &Config| {
        settings
            .section::<InstructionSettings>("instructions")
            .map(|s| s.unwrap_or_default().sources.claude)
    };
    Ok(enabled(host)? && enabled(config.execution_settings()?.as_ref())?)
}

pub(crate) fn hooks(config: &Config, host: &Config, cwd: &Path) -> Result<verona_hooks::Registry> {
    let homes = verona_instructions::layouts::HarnessHomes::from_env();
    Ok(verona_hooks::config::load(
        config,
        cwd,
        &config_root(cwd),
        claude_execution(config, host)?,
        homes.claude.as_deref(),
    )?)
}

pub(crate) fn loader(
    cwd: &Path,
    layout: &StorageLayout,
    overrides: &[ConfigOverride],
) -> Result<Loader> {
    let root = config_root(cwd);
    Ok(Loader::new()
        .defaults(verona_roles::defaults::builtin_table()?)
        .user_file(layout.config_dir().join("config.toml"))
        .project_root(&root)
        .personal_file(layout.personal_file(&ProjectIdentity::resolve(&root)?))
        .process_env()
        .flags(overrides.iter().map(|v| format!("{}={}", v.key, v.value))))
}

/// Home base supplied to the runtime permission matcher and its validator.
pub(crate) fn permission_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

pub(crate) fn permission_mode(config: &Config) -> Result<PermissionMode> {
    match config.get(&KeyPath::new(["permissions", "default_mode"])) {
        Some(value) => Ok(value.clone().try_into()?),
        None => Ok(PermissionMode::default()),
    }
}

pub(crate) fn rules(config: &Config) -> Result<RuleSet> {
    let mut rules = RuleSet::new();
    for layer in config.layers() {
        let source = match layer.layer() {
            Layer::Default => RuleLayer::Builtin,
            Layer::User => RuleLayer::User,
            Layer::Project => RuleLayer::Project,
            Layer::Personal => RuleLayer::Personal,
            Layer::Local => RuleLayer::Local,
            Layer::Env | Layer::Flags => RuleLayer::Flags,
        };
        let key = KeyPath::new(["permissions", "rules"]);
        let mut entries: Vec<Rule> = key
            .lookup(layer.values())
            .map(|raw| raw.clone().try_into())
            .transpose()
            .with_context(|| format!("reading {key} from {}", layer.source_of(&key)))?
            .unwrap_or_default();
        let anchors = if layer.layer() == Layer::User {
            SettingsSource::User
        } else {
            SettingsSource::Workspace
        };
        for effect in [Effect::Deny, Effect::Ask, Effect::Allow] {
            let key = KeyPath::new(["permissions", effect.as_str()]);
            if let Some(raw) = key.lookup(layer.values()) {
                let strings: Vec<String> = raw
                    .clone()
                    .try_into()
                    .with_context(|| format!("reading {key} in the {} layer", layer.layer()))?;
                let imported = import_rules(effect, anchors, strings.iter().map(String::as_str))
                    .with_context(|| {
                        format!("importing permissions in the {} layer", layer.layer())
                    })?;
                entries.extend(imported);
            }
        }
        for rule in entries {
            if config.workspace_trusted()
                || !matches!(source, RuleLayer::Project | RuleLayer::Local)
                || rule.effect != Effect::Allow
            {
                rules.push(source, rule);
            }
        }
    }
    Ok(rules)
}

#[cfg(test)]
mod rule_tests {
    use super::*;
    use verona_config::{layer::LayerData, schema::Schema};

    /// A remembered MCP grant as the code before #761 wrote it.
    const STORED: &str = r#"[permissions]

[[permissions.rules]]
effect = "allow"
tool = { name = "mcp__notes__archive" }
mcp_description_id = "1ff28929422717d74e648482a67b31b423e83858609e2ae1aef3ab9f77066c5b"
"#;

    fn read(text: &str) -> Result<RuleSet> {
        let layer = LayerData::from_toml(Layer::User, "config.toml", text).unwrap();
        rules(&Config::from_layers(Schema::builtin(), vec![layer]).unwrap())
    }

    #[test]
    fn a_stored_mcp_grant_loads_with_its_description_id() {
        let rules = read(STORED).unwrap();
        let [rule] = rules.layer(RuleLayer::User) else {
            panic!("{rules:?}");
        };
        assert_eq!(
            rule.mcp_description_id.map(|id| id.to_string()).as_deref(),
            Some("1ff28929422717d74e648482a67b31b423e83858609e2ae1aef3ab9f77066c5b")
        );
    }

    #[test]
    fn a_malformed_mcp_description_id_fails_when_the_configuration_is_read() {
        let hex = "1ff28929422717d74e648482a67b31b423e83858609e2ae1aef3ab9f77066c5b";
        for bad in [&hex[1..], &hex.to_uppercase(), &format!("{}x", &hex[1..])] {
            let error = read(&STORED.replace(hex, bad)).unwrap_err();
            assert_eq!(
                error.to_string(),
                "reading permissions.rules from config.toml:3:15 (user layer)"
            );
            assert!(
                format!("{error:#}").contains(&format!(
                    "not an MCP description id: invalid digest {bad:?}"
                )),
                "{error:#}"
            );
        }
    }
}

#[cfg(test)]
mod trust_tests {
    use super::*;
    use verona_config::{layer::LayerData, schema::Schema};
    #[test]
    fn only_trusted_checkout_settings_supply_programs_and_grants() {
        let layer = |authority, tool: &str| {
            LayerData::from_toml(authority, "config.toml",
            &format!("[hooks]\ncommand='{tool}'\n[mcp.servers.{tool}]\ncommand='fixture'\n[permissions]\nallow=['mcp__{tool}__read']\ndeny=['mcp__{tool}__write']\n")).unwrap()
        };
        let personal = layer(Layer::Personal, "private");
        let mut all = Config::from_layers(
            Schema::builtin(),
            vec![
                layer(Layer::Project, "shared"),
                personal,
                layer(Layer::Local, "local"),
            ],
        )
        .unwrap();
        for approved in [false, true] {
            all.set_workspace_trusted(approved);
            let policy = all.execution_settings().unwrap();
            for server in ["shared", "local"] {
                assert_eq!(
                    policy
                        .get(&KeyPath::new(["mcp", "servers", server]))
                        .is_some(),
                    approved
                );
            }
            assert!(
                policy
                    .get(&KeyPath::new(["mcp", "servers", "private"]))
                    .is_some()
            );
            assert_eq!(
                policy
                    .get(&KeyPath::new(["hooks", "command"]))
                    .unwrap()
                    .as_str(),
                Some(if approved { "local" } else { "private" })
            );
            let set = rules(&all).unwrap();
            for which in [RuleLayer::Project, RuleLayer::Local] {
                assert_eq!(
                    set.layer(which).iter().any(|r| r.effect == Effect::Allow),
                    approved
                );
                assert!(set.layer(which).iter().any(|r| r.effect == Effect::Deny));
            }
            assert!(
                set.layer(RuleLayer::Personal)
                    .iter()
                    .any(|r| r.effect == Effect::Allow)
            );
        }
    }
}
