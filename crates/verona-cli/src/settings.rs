//! Shared project and host configuration for run and doctor (#293).

use crate::args::ConfigOverride;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use verona_config::{
    layer::{KeyPath, Layer},
    load::{Config, Loader},
    paths::StorageLayout,
    personal::ProjectIdentity,
};
use verona_credentials::resolve::{CredentialResolver, CredentialsConfig};
use verona_instructions::find_git_root;
use verona_permissions::rule::{Effect, Layer as RuleLayer, Rule, RuleSet};
use verona_protocol::command::PermissionMode;
use verona_provider::adapter::Credentials;
use verona_provider_anthropic::client::{AnthropicClient, resolve_credentials};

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
    let root = find_git_root(cwd).unwrap_or_else(|| cwd.to_owned());
    let config = Loader::new()
        .defaults(verona_roles::defaults::builtin_table()?)
        .user_file(layout.config_dir().join("config.toml"))
        .project_root(&root)
        .personal_file(layout.personal_file(&ProjectIdentity::resolve(&root)?))
        .process_env()
        .flags(overrides.iter().map(|v| format!("{}={}", v.key, v.value)))
        .load()?;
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

pub(crate) fn anthropic_credentials(host: &Config) -> Result<Credentials> {
    let resolver = CredentialResolver::new(
        host.section::<CredentialsConfig>("credentials")?
            .unwrap_or_default(),
    );
    Ok(resolve_credentials(&resolver)?)
}

pub(crate) fn anthropic() -> Result<AnthropicClient> {
    let mut adapter = AnthropicClient::new()?;
    if let Some(base) = std::env::var_os("ANTHROPIC_BASE_URL") {
        adapter =
            adapter.with_base_url(base.to_str().context("ANTHROPIC_BASE_URL must be UTF-8")?)?;
    }
    Ok(adapter)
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
        let Some(raw) = KeyPath::new(["permissions", "rules"]).lookup(layer.values()) else {
            continue;
        };
        let entries: Vec<Rule> = raw
            .clone()
            .try_into()
            .context("reading permissions.rules")?;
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
