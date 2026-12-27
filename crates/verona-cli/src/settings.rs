//! Shared project and host configuration for run, doctor and config (#293).

pub(crate) mod catalog;
pub(crate) mod offline;
pub(crate) mod providers;

use crate::args::ConfigOverride;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use verona_config::{
    boundary::DiscoveryGate,
    env_snapshot::EnvSnapshot,
    ignore_files,
    layer::{KeyPath, Layer, Origin, Source},
    load::{Config, ConfigError, Loader},
    paths::StorageLayout,
    personal::ProjectIdentity,
    schema::{INSTRUCTIONS, PERMISSIONS, SANDBOX, WEB_SEARCH},
};
use verona_core::scheduler::SchedulerConfig;
use verona_exec::env::Roots;
use verona_instructions::{InstructionLoad, config_root, layouts::HarnessHomes};
use verona_permissions::approval::ApprovalConfig;
use verona_permissions::claude::{SettingsSource, import_rules};
use verona_permissions::matcher::{Matcher, PathBases};
use verona_permissions::rule::{Effect, Layer as RuleLayer, Rule, RuleSet};
use verona_permissions::section::{check_keys, default_mode};
use verona_permissions::trust::{TrustStatus, WorkspaceTrust};
use verona_sandbox::Sandbox;
use verona_tools_fs::visibility::PathVisibility;
use verona_types::{AbsolutePath, ConfigRoot, escape::Escaped};

/// The host's shell choice before any worker or shell runs (#1013).
pub(crate) enum ShellSettings {
    Sandboxed(Sandbox),
    #[cfg(unix)]
    Local(verona_exec::login::LoginSettings),
    #[cfg(not(unix))]
    Local,
}

// A serde type error can quote a supplied value independently of the
// command-line override. Retain the key and location in either case.
fn host_setting_error(host: &Config, error: ConfigError) -> ConfigError {
    // With string input the endpoint validator reports only the failed
    // policy rule. Preserve that explanation for a malformed URL.
    if let ConfigError::Invalid { key, .. } = &error
        && *key == WEB_SEARCH.path().child("searxng_url")
        && host.get(key).is_some_and(toml::Value::is_str)
    {
        error.without_override_value()
    } else {
        error.redact_value("invalid host setting, check the type and range")
    }
}

pub(crate) fn sandbox(host: &Config, cwd: &Path) -> Result<Option<Sandbox>> {
    let settings = host
        .section::<verona_sandbox::Settings>(&SANDBOX)
        .map_err(|error| host_setting_error(host, error))?
        .unwrap_or_default();
    settings.configured(cwd).map_err(|error| {
        let location = verona_sandbox::Settings::error_path(&error)
            .and_then(|path| host.locate(&path.fold(SANDBOX.path(), |key, name| key.child(name))))
            // A missing worker has no declaration. Point to its activation.
            .or_else(|| host.locate(&SANDBOX.path().child("enabled")));
        let text = match &location {
            Some(at) if matches!(at.origin, Origin::Flag { .. }) => {
                "checking host [sandbox] from the command-line overrides".into()
            }
            Some(at) => format!("checking host [sandbox] from {at}"),
            None => "checking host [sandbox]".into(),
        };
        anyhow::Error::new(error).context(SettingPlace { text, at: location })
    })
}

pub(crate) fn shell(host: &Config, cwd: &Path) -> Result<ShellSettings> {
    match sandbox(host, cwd)? {
        Some(launcher) => Ok(ShellSettings::Sandboxed(launcher)),
        #[cfg(unix)]
        None => Ok(ShellSettings::Local(
            host.section(&verona_config::schema::LOGIN_ENVIRONMENT)
                .map_err(|error| host_setting_error(host, error))?
                .unwrap_or_default(),
        )),
        #[cfg(not(unix))]
        None => Ok(ShellSettings::Local),
    }
}

pub(crate) fn web_search(host: &Config) -> Result<verona_tools_web::search::Settings> {
    Ok(host
        .section(&WEB_SEARCH)
        .map_err(|error| host_setting_error(host, error))?
        .unwrap_or_default())
}

/// Which paths the model may see. Every tool gets this one value.
pub(crate) fn visibility(config: &Config) -> Result<PathVisibility> {
    Ok(PathVisibility::from_ignore_files(ignore_files::visibility(
        config,
    )?))
}

pub(crate) fn instruction_settings(
    config: &Config,
    host: &Config,
) -> Result<verona_instructions::imports::InstructionSettings> {
    use verona_instructions::imports::InstructionSettings;
    let mut settings = config
        .section::<InstructionSettings>(&INSTRUCTIONS)?
        .unwrap_or_default();
    settings.external_imports = host
        .section::<InstructionSettings>(&INSTRUCTIONS)?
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

/// The settings that say what the model may read. A session has them, and
/// `verona doctor` asks them which files a session would load.
pub(crate) fn reads(rules: RuleSet, visibility: PathVisibility) -> SchedulerConfig {
    SchedulerConfig {
        rules,
        visibility,
        home: permission_home(),
        ..SchedulerConfig::default()
    }
}

/// The root and read check for discovery of skills, commands and agents.
/// Keep them together so every search uses the root the policy was built for.
pub(crate) struct ProjectFiles {
    pub(crate) root: ConfigRoot,
    pub(crate) gate: Box<DiscoveryGate<'static>>,
}

impl ProjectFiles {
    pub(crate) fn new(cwd: &AbsolutePath, reads: &SchedulerConfig) -> Result<Self> {
        let root = config_root(cwd)?;
        let gate = reads.discovery_gate(&root, &Roots::new(cwd.as_path())?)?;
        Ok(Self {
            root,
            gate: Box::new(gate),
        })
    }
}

/// Loads the instruction files that a new session in `cwd` starts with. Startup
/// and `verona doctor` share this, so that both leave out the same files
/// (#1385). `cwd` is the root of the session's environment.
pub(crate) fn start_instructions(
    loader: &verona_instructions::InstructionLoader,
    reads: &SchedulerConfig,
    cwd: &Path,
) -> Result<InstructionLoad> {
    Ok(reads.load_instructions(loader, &Roots::new(cwd)?)?)
}

/// The canonical path of `dir`, or of the process's working directory.
pub(crate) fn working_directory(dir: Option<&Path>) -> Result<AbsolutePath> {
    let cwd = dir
        .unwrap_or(Path::new("."))
        .canonicalize()
        .context("resolving the working directory")?;
    if !cwd.is_dir() {
        bail!("working directory must be a directory");
    }
    Ok(cwd.try_into()?)
}

pub(crate) fn load(
    cwd: &AbsolutePath,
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

pub(crate) fn workspace_trust(
    cwd: &AbsolutePath,
    layout: &StorageLayout,
) -> Result<WorkspaceTrust> {
    Ok(WorkspaceTrust::new(layout, &config_root(cwd)?)?)
}

pub(crate) fn approval_files(
    cwd: &AbsolutePath,
    layout: &StorageLayout,
    config: &Config,
) -> Result<verona_permissions::remember::ApprovalFiles> {
    let project = ProjectIdentity::for_config_root(&config_root(cwd)?)?;
    Ok(
        verona_permissions::remember::ApprovalFiles::new(layout, project)
            .with_profile(config.selected_profile())
            .with_workspace_trust(config.workspace_trusted()),
    )
}

/// The skill allowances of a session in `cwd`. Startup, doctor and config
/// validate share this (#1429).
pub(crate) fn skill_grants(
    config: &Config,
    cwd: &AbsolutePath,
) -> Result<verona_skills::grants::Policy> {
    Ok(verona_skills::grants::Policy::from_config(
        config,
        &config_root(cwd)?,
    )?)
}

/// Execution-capable imports require both host and active source opt-ins.
pub(crate) fn claude_execution(config: &Config, host: &Config) -> Result<bool> {
    use verona_instructions::imports::InstructionSettings;
    let enabled = |settings: &Config| {
        settings
            .section::<InstructionSettings>(&INSTRUCTIONS)
            .map(|s| s.unwrap_or_default().sources.claude)
    };
    Ok(enabled(host)? && enabled(config.execution_settings()?.as_ref())?)
}

/// Resolve active MCP declarations for startup and offline validation (#1014).
/// Discovery neither starts a server nor opens a connection.
pub(crate) fn mcp_servers(
    config: &Config,
    host: &Config,
    layout: &StorageLayout,
    cwd: &AbsolutePath,
    secrets: &verona_credentials::environment::SecretEnvironment,
) -> Result<verona_mcp::config::Servers> {
    let claude = claude_execution(config, host)?;
    let homes = harness_homes();
    let state = homes.claude_state.as_deref().filter(|_| claude);
    Ok(verona_mcp::config::Servers::discover(
        config,
        &config_root(cwd)?,
        layout.config_dir(),
        claude,
        state,
        secrets,
    )?)
}

/// Whether each kind of Claude file can declare MCP servers here.
pub(crate) struct ClaudeServers {
    /// The checkout's `.mcp.json`, once the checkout is approved.
    pub(crate) manifest: bool,
    /// The user's Claude state file.
    pub(crate) state: Option<PathBuf>,
}

/// Inspects the MCP servers of a session and those that await approval, for
/// `doctor` and `config validate`. Nothing is started.
pub(crate) fn inspect_mcp_servers(
    config: &Config,
    host: &Config,
    layout: &StorageLayout,
    cwd: &AbsolutePath,
) -> Result<(ClaudeServers, verona_mcp::config::Inspection)> {
    let enabled = claude_execution(config, host)?;
    let claude = ClaudeServers {
        // No session reads the `.mcp.json` of a checkout whose settings turn it
        // off. Before the approval the file does not count, and after it the
        // switch does.
        manifest: enabled && instruction_settings(config, host)?.sources.claude,
        state: harness_homes().claude_state.filter(|_| enabled),
    };
    let inspection = verona_mcp::config::Servers::inspect(
        config,
        &config_root(cwd)?,
        layout.config_dir(),
        claude.manifest,
        claude.state.as_deref(),
    )?;
    Ok((claude, inspection))
}

pub(crate) fn hooks(
    config: &Config,
    host: &Config,
    cwd: &AbsolutePath,
) -> Result<verona_hooks::Registry> {
    let homes = harness_homes();
    Ok(verona_hooks::config::load(
        config,
        cwd.as_path(),
        &config_root(cwd)?,
        claude_execution(config, host)?,
        homes.claude.as_deref(),
    )?)
}

pub(crate) fn loader(
    cwd: &AbsolutePath,
    layout: &StorageLayout,
    overrides: &[ConfigOverride],
) -> Result<Loader> {
    let root = config_root(cwd)?;
    Ok(Loader::new()
        .defaults(verona_roles::defaults::builtin_table()?)
        .user_file(layout.user_file())
        .project_root(&root)
        .personal_file(layout.personal_file(&ProjectIdentity::for_config_root(&root)?))
        .process_env()
        .overrides(overrides.iter().cloned()))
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

/// Check permissions offline and return the rules that a session uses. Startup,
/// doctor and config validate share this check (#1011, #1353).
///
/// Building the matcher compiles globs and runs each rule's examples. The
/// scheduler does the same before it judges a turn's calls, so pass the working
/// directory and the home directory that the session gets.
pub(crate) fn validate_permissions(
    config: &Config,
    host: &Config,
    cwd: &Path,
    home: Option<PathBuf>,
) -> Result<RuleSet> {
    default_mode(config)?;
    default_mode(host)?;
    ApprovalConfig::from_config(config)?;
    let mut bases = PathBases::new(cwd);
    bases.home = home;
    let LocatedRules { rules, entries } = rules(config)?;
    Matcher::new(&rules, bases).map_err(|error| {
        let entry = error
            .rule()
            .and_then(|(layer, index)| entries.get(&layer)?.get(index))
            .cloned();
        let error = anyhow::Error::new(error);
        match entry {
            Some(entry) => error.context(entry),
            None => error,
        }
    })?;
    Ok(rules)
}

/// Where a setting is written. It is the context of an error, and it has no
/// value.
#[derive(Clone, Debug)]
pub(crate) struct SettingPlace {
    /// Shows `at`, if it does, as its own `Display` does, so that
    /// `run::client_error` can replace it for a client.
    pub(crate) text: String,
    pub(crate) at: Option<Source>,
}

impl fmt::Display for SettingPlace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// What Verona did with a permission rule or a list of them, and where that is
/// written. It is the context of an error, and it has no value.
#[derive(Clone, Debug)]
pub(crate) struct RulePlace {
    step: &'static str,
    pub(crate) key: KeyPath,
    /// The rule's index in the list at `key`.
    index: Option<usize>,
    /// Where the list is set, without the text of a `-c` argument.
    pub(crate) at: Source,
}

impl fmt::Display for RulePlace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.step, self.key)?;
        if let Some(index) = self.index {
            write!(f, "[{index}]")?;
        }
        write!(f, " from {}", self.at)
    }
}

/// The configured rules, and where each one is written.
#[derive(Default)]
struct LocatedRules {
    rules: RuleSet,
    /// The list entry and the source of each rule, by the rule's index in its
    /// layer. That index is not always the one in the list: a layer has up to
    /// four lists, one Claude rule can become several, and an allow rule of an
    /// untrusted checkout is left out.
    entries: BTreeMap<RuleLayer, Vec<RulePlace>>,
}

impl LocatedRules {
    fn push(&mut self, layer: RuleLayer, rule: Rule, entry: RulePlace) {
        self.rules.push(layer, rule);
        self.entries.entry(layer).or_default().push(entry);
    }
}

/// Decode one layer's `permissions.rules`, naming a rule that does not decode
/// as `MatcherError` names one that does not compile (#1227).
fn read_rules(layer: RuleLayer, raw: &toml::Value) -> Result<Vec<Rule>> {
    let entries: Vec<toml::Value> = raw.clone().try_into()?;
    entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| {
            entry
                .try_into()
                .map_err(shown_rule_error)
                .with_context(|| format!("rule {index} of the {layer} rules"))
        })
        .collect()
}

/// Keeps the line that the decoder adds to name the field at fault. The
/// decoder's own message is one line, so a line break in it comes from the
/// file and could pass for a line of Verona's own.
fn shown_rule_error(error: toml::de::Error) -> Escaped<toml::de::Error> {
    if error.message().contains('\n') {
        Escaped::line(error)
    } else {
        Escaped::block(error)
    }
}

fn rules(config: &Config) -> Result<LocatedRules> {
    // An unknown key can be a misspelled `deny` or `ask` list (#1228).
    check_keys(config)?;
    let mut located = LocatedRules::default();
    for layer in config.layers() {
        let source = match layer.layer() {
            Layer::Default => RuleLayer::Builtin,
            Layer::User => RuleLayer::User,
            Layer::Project => RuleLayer::Project,
            Layer::Personal => RuleLayer::Personal,
            Layer::Local => RuleLayer::Local,
            Layer::Env | Layer::Flags => RuleLayer::Flags,
        };
        let place = |step, key: &KeyPath, index| RulePlace {
            step,
            key: key.clone(),
            index,
            at: layer.source_of(key).without_override_value(),
        };
        let entry = |key: &KeyPath, index| place("checking", key, Some(index));
        let key = PERMISSIONS.key(["rules"]);
        let mut entries: Vec<(Rule, RulePlace)> = key
            .lookup(layer.values())
            .map(|raw| read_rules(source, raw))
            .transpose()
            .with_context(|| place("reading", &key, None))?
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(index, rule)| (rule, entry(&key, index)))
            .collect();
        let anchors = if layer.layer() == Layer::User {
            SettingsSource::User
        } else {
            SettingsSource::Workspace
        };
        for effect in [Effect::Deny, Effect::Ask, Effect::Allow] {
            let key = PERMISSIONS.key([effect.as_str()]);
            if let Some(raw) = key.lookup(layer.values()) {
                let strings: Vec<String> = raw
                    .clone()
                    .try_into()
                    .with_context(|| place("reading", &key, None))?;
                let import = |strings: &[String]| {
                    import_rules(effect, anchors, strings.iter().map(String::as_str))
                        .with_context(|| place("importing", &key, None))
                };
                // Name every entry that has no translation at once.
                import(&strings)?;
                for (index, string) in strings.iter().enumerate() {
                    let imported = import(std::slice::from_ref(string))?;
                    entries.extend(imported.into_iter().map(|rule| (rule, entry(&key, index))));
                }
            }
        }
        for (rule, entry) in entries {
            if config.workspace_trusted()
                || !matches!(source, RuleLayer::Project | RuleLayer::Local)
                || rule.effect != Effect::Allow
            {
                located.push(source, rule, entry);
            }
        }
    }
    Ok(located)
}

#[cfg(test)]
mod env_tests {
    use super::*;
    use std::ffi::OsStr;
    use verona_config::env_snapshot::{CLAUDE_CONFIG_DIR, CODEX_HOME, HOME};

    #[test]
    fn harness_homes_follow_the_snapshot_home_and_its_absolute_overrides() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let home = dir.path().join("home");
        let claude = dir.path().join("claude");
        let codex = dir.path().join("codex");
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
pub(crate) fn user_config(text: &str) -> Config {
    use verona_config::{layer::LayerData, schema::Schema};

    let layer = LayerData::from_toml(Layer::User, "config.toml", text).unwrap();
    Config::from_layers(Schema::builtin(), vec![layer]).unwrap()
}

#[cfg(test)]
mod shell_tests {
    use super::*;

    #[test]
    fn startup_selects_the_local_login_settings_only_on_unix() {
        let dir = tempfile::tempdir().unwrap();
        let host = user_config("[login_environment]\nenabled = true\ntimeout_ms = 41");
        let local = shell(&host, dir.path()).unwrap();
        #[cfg(unix)]
        assert!(
            matches!(local, ShellSettings::Local(login) if login.enabled && login.timeout_ms.get() == 41)
        );
        #[cfg(not(unix))]
        assert!(matches!(local, ShellSettings::Local));

        // The section has to decode even when the capture switch is off.
        let invalid = user_config("[login_environment]\nenabled = false\ntimeout_ms = 0");
        assert_eq!(shell(&invalid, dir.path()).is_err(), cfg!(unix));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn startup_selects_a_checked_sandbox_without_a_probe_or_login_settings() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("checkout");
        let worker = dir.path().join("worker");
        std::fs::create_dir(&cwd).unwrap();
        std::fs::write(&worker, b"not an executable").unwrap();
        let host = user_config(&format!(
            "sandbox.enabled = true\nsandbox.worker = {}\nlogin_environment.timeout_ms = 0",
            serde_json::json!(worker)
        ));
        assert!(matches!(
            shell(&host, &cwd),
            Ok(ShellSettings::Sandboxed(_))
        ));
        let missing = user_config("sandbox.enabled = true");
        assert!(sandbox(&missing, &cwd).is_err());
        assert!(shell(&missing, &cwd).is_err());
    }
}

#[cfg(test)]
mod rule_tests {
    use super::*;
    use verona_permissions::matcher::ToolInfo;

    /// A remembered MCP grant as the code before #761 wrote it.
    const STORED: &str = r#"[permissions]

[[permissions.rules]]
effect = "allow"
tool = { name = "mcp__notes__archive" }
mcp_description_id = "1ff28929422717d74e648482a67b31b423e83858609e2ae1aef3ab9f77066c5b"
"#;

    fn read(text: &str) -> Result<RuleSet> {
        Ok(rules(&user_config(text))?.rules)
    }

    /// What the rules that load from `text` say about one `shell` command.
    fn decide(text: &str, command: &str) -> Result<Effect> {
        let matcher = Matcher::new(&read(text)?, PathBases::new("/work"))?;
        let shell = ToolInfo::new("shell").command_arg("command");
        let args = serde_json::json!({ "command": command });
        Ok(matcher
            .decide(&shell, &args, verona_types::PermissionMode::Default)
            .effect)
    }

    #[test]
    fn a_misspelled_args_never_widens_an_allow_rule() {
        const NARROW: &str = r#"
[[permissions.rules]]
effect = "deny"
tool = { name = "write" }

[[permissions.rules]]
effect = "allow"
tool = { name = "shell" }
args = [{ command = "git status" }]
"#;
        assert_eq!(decide(NARROW, "git status").unwrap(), Effect::Allow);
        assert_eq!(decide(NARROW, "git push").unwrap(), Effect::Ask);

        let error = decide(&NARROW.replace("args", "arg"), "git push").unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.starts_with(
                "reading permissions.rules from config.toml:2:15 (user layer): \
                 rule 1 of the user rules: unknown field `arg`"
            ),
            "{message}"
        );
    }

    #[test]
    fn an_unknown_field_in_a_part_of_a_rule_names_the_rule_and_the_field_or_part() {
        for (rest, expected) in [
            ("tool={nme='edit'}", "unknown variant `nme`"),
            // A second key is refused by its count, so only the part is named.
            ("tool={name='edit',exact=true}", "in `tool`"),
            (
                "tool={name='edit'},args=[{command='pwd',exact=true}]",
                "in `args`",
            ),
            (
                "tool={name='edit'},args=[{path={anchor='home',glob='a',exact=true}}]",
                "unknown field `exact`",
            ),
            (
                "tool={name='edit'},args=[{field={name='mode',pattern='a',exact=true}}]",
                "unknown field `exact`",
            ),
            (
                "tool={name='edit'},examples={not_match=[]}",
                "unknown field `not_match`",
            ),
            (
                "tool={name='edit'},examples={matches=[{tool='edit',args={},paths=[]}]}",
                "unknown field `paths`",
            ),
        ] {
            let error = read(&format!("permissions.rules=[{{effect='allow',{rest}}}]"));
            let message = format!("{:#}", error.unwrap_err());
            assert!(
                message.contains("(user layer): rule 0 of the user rules: ")
                    && message.contains(expected),
                "{rest}: {message}"
            );
        }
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
    use verona_config::{
        layer::LayerData,
        schema::{HOOKS, MCP, Schema},
    };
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
                    policy.get(&MCP.key(["servers", server])).is_some(),
                    approved
                );
            }
            assert!(policy.get(&MCP.key(["servers", "private"])).is_some());
            assert_eq!(
                policy.get(&HOOKS.key(["command"])).unwrap().as_str(),
                Some(if approved { "local" } else { "private" })
            );
            let set = rules(&all).unwrap().rules;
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
