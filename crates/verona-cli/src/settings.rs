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
    let config = loader(cwd, layout, overrides)?.load()?;
    // A project may contribute model preferences, but may not start
    // credential helpers or grant its own tool permissions.
    let host = Config::from_layers(
        config.schema().clone(),
        config
            .layers()
            .iter()
            .filter(|l| !matches!(l.layer(), Layer::Project | Layer::Local))
            .cloned()
            .collect(),
    )?;
    Ok((config, host))
}

pub(crate) fn approval_files(
    cwd: &Path,
    layout: &StorageLayout,
    config: &Config,
) -> Result<verona_permissions::remember::ApprovalFiles> {
    let project = ProjectIdentity::resolve(config_root(cwd))?;
    Ok(
        verona_permissions::remember::ApprovalFiles::new(layout, project)
            .with_profile(config.selected_profile()),
    )
}

pub(crate) fn config_root(cwd: &Path) -> PathBuf {
    find_git_root(cwd).unwrap_or_else(|| cwd.to_owned())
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
            // Workspace trust is tracked in #184. A project file may restrict
            // a headless run, but widening its own permissions requires trust.
            if !matches!(source, RuleLayer::Project | RuleLayer::Local)
                || rule.effect != Effect::Allow
            {
                rules.push(source, rule);
            }
        }
    }
    Ok(rules)
}
