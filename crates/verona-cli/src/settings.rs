//! Shared project and host configuration for run and doctor (#293).

pub(crate) mod providers;

use crate::args::ConfigOverride;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use verona_config::{
    env_snapshot::EnvSnapshot,
    layer::{KeyPath, Layer},
    load::{Config, Loader},
    paths::StorageLayout,
    personal::ProjectIdentity,
};
use verona_instructions::{find_git_root, layouts::HarnessHomes};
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
    homes: HarnessHomes,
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
    let homes = harness_homes();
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

/// The process environment Verona interprets: the home directory, the other
/// harnesses' directories, the shell, the search path and the built-in
/// providers' base-URL variables. It is read on first use and kept for the
/// life of the process, and the CLI reads those variables nowhere else.
pub(crate) fn env_snapshot() -> &'static EnvSnapshot {
    static SNAPSHOT: OnceLock<EnvSnapshot> = OnceLock::new();
    SNAPSHOT.get_or_init(|| {
        EnvSnapshot::read(
            &providers::BuiltinProvider::ALL.map(providers::BuiltinProvider::base_url_var),
        )
    })
}

/// Home base supplied to the runtime permission matcher and its validator:
/// the home directory in the [`env_snapshot`], as
/// [`verona_config::paths::home_dir`] resolves it for the storage roots and
/// key file paths too. [`harness_homes`] uses the same one.
pub(crate) fn permission_home() -> Option<PathBuf> {
    env_snapshot().home().map(Path::to_path_buf)
}

/// The other harnesses' user directories, under the same home directory as
/// [`permission_home`] and moved by `CLAUDE_CONFIG_DIR` and `CODEX_HOME`.
pub(crate) fn harness_homes() -> HarnessHomes {
    harness_homes_in(env_snapshot())
}

fn harness_homes_in(env: &EnvSnapshot) -> HarnessHomes {
    let mut homes = env.home().map_or_default(HarnessHomes::under);
    if let Some(dir) = env.claude_config_dir() {
        homes = homes.with_claude_dir(dir);
    }
    if let Some(dir) = env.codex_home() {
        homes = homes.with_codex_dir(dir);
    }
    homes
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
        let mut entries: Vec<Rule> = KeyPath::new(["permissions", "rules"])
            .lookup(layer.values())
            .map(|raw| raw.clone().try_into())
            .transpose()
            .context("reading permissions.rules")?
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
mod env_tests {
    use super::*;
    use std::ffi::OsStr;
    use verona_config::env_snapshot::{CLAUDE_CONFIG_DIR, CODEX_HOME, HOME};

    #[test]
    fn harness_homes_follow_the_snapshot_home_and_its_absolute_overrides() {
        let home = std::env::temp_dir().join("home");
        let claude = std::env::temp_dir().join("claude");
        let codex = std::env::temp_dir().join("codex");
        let snapshot =
            |pairs: &[(&str, &OsStr)]| EnvSnapshot::from_pairs(pairs.iter().copied(), &[]);
        assert_eq!(
            harness_homes_in(&snapshot(&[(HOME, home.as_os_str())])),
            HarnessHomes::under(&home)
        );
        assert_eq!(
            harness_homes_in(&snapshot(&[
                (HOME, home.as_os_str()),
                (CLAUDE_CONFIG_DIR, claude.as_os_str()),
                (CODEX_HOME, codex.as_os_str()),
            ])),
            HarnessHomes::under(&home)
                .with_claude_dir(&claude)
                .with_codex_dir(&codex)
        );
        // An empty or relative override is ignored, as a relative home is.
        assert_eq!(
            harness_homes_in(&snapshot(&[
                (HOME, home.as_os_str()),
                (CLAUDE_CONFIG_DIR, OsStr::new("")),
                (CODEX_HOME, OsStr::new("relative/codex")),
            ])),
            HarnessHomes::under(&home)
        );
        assert_eq!(
            harness_homes_in(&snapshot(&[
                (HOME, OsStr::new("relative/home")),
                (CODEX_HOME, codex.as_os_str()),
            ])),
            HarnessHomes {
                codex: Some(codex.clone()),
                ..HarnessHomes::default()
            }
        );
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
