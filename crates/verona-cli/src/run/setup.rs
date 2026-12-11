//! Project configuration, tools and provider setup for headless sessions (#118).

use crate::args::{self, LoggingArgs, RunArgs};
use anyhow::{Context, Result, bail};
use std::{path::Path, process::Command, sync::Arc, time::SystemTime};
use verona_config::{
    layer::{KeyPath, Layer},
    load::{Config, Loader},
    paths::{ProjectSource, StorageLayout},
    personal::ProjectIdentity,
};
use verona_core::{
    api::{Engine, EngineBuilder},
    r#loop::{LoopConfig, LoopSetup},
    prepare::{ModelConfig, RequestPreamble},
    roles::RoleProviders,
    scheduler::SchedulerConfig,
};
use verona_credentials::resolve::{CredentialResolver, CredentialsConfig};
use verona_exec::{env::Environment, local::LocalEnvironment, shell_tool::ShellTool};
use verona_instructions::{InstructionLoader, find_git_root};
use verona_model::session::{ProjectBasis, SessionProjectAssigned};
use verona_permissions::rule::{Effect, Layer as RuleLayer, Rule, RuleSet};
use verona_prompt::system::{
    self, EnvironmentFacts, GitState, ModelFamily, SystemPromptInput, ToolGuidance,
};
use verona_protocol::command::{Control, PermissionMode};
use verona_provider::request::SystemBlock;
use verona_provider_anthropic::client::{AnthropicClient, resolve_credentials};
use verona_store::{catalog::ModelIndexer, layout::ProjectStore};
use verona_telemetry::init::{self, FileSink, LogConfig, LogFormat, SecretList};
use verona_tools::{
    context::EnvironmentHandle,
    registry::{ToolOrigin, ToolRegistry},
    tool::Tool,
};
use verona_tools_fs::{
    edit::{EditTool, MultiEditTool},
    glob::GlobTool,
    grep::GrepTool,
    list::ListTool,
    read::ReadTool,
    state::FileStateTracker,
    write::WriteTool,
};

pub(super) fn engine(args: &RunArgs, logging: &LoggingArgs) -> Result<(Engine, Vec<Control>)> {
    let cwd = args
        .cwd
        .as_deref()
        .unwrap_or(Path::new("."))
        .canonicalize()
        .context("resolving the working directory")?;
    if !cwd.is_dir() {
        bail!("working directory must be a directory");
    }
    let layout = StorageLayout::from_env()?;
    let project = ProjectIdentity::resolve(&cwd)?;
    let root = find_git_root(&cwd).unwrap_or_else(|| cwd.clone());
    let config = Loader::new()
        .defaults(verona_roles::defaults::builtin_table()?)
        .user_file(layout.config_dir().join("config.toml"))
        .project_root(&root)
        .personal_file(layout.personal_file(&ProjectIdentity::resolve(&root)?))
        .process_env()
        .flags(args.config.iter().map(|v| format!("{}={}", v.key, v.value)))
        .load()?;
    // A checkout may contribute model preferences, but cannot execute a
    // credential helper or direct an existing API key to its own transport.
    let host = Config::from_layers(
        config.schema().clone(),
        config
            .layers()
            .iter()
            .filter(|l| !matches!(l.layer(), Layer::Project | Layer::Local))
            .cloned()
            .collect(),
    )?;
    let resolver = CredentialResolver::new(
        host.section::<CredentialsConfig>("credentials")?
            .unwrap_or_default(),
    );
    let credentials = resolve_credentials(&resolver).context("resolving Anthropic credentials")?;
    let secrets = Arc::new(SecretList::new());
    if let verona_provider::adapter::Credentials::ApiKey(key) = &credentials {
        secrets.add(key.expose());
    }
    install_logging(logging, secrets)?;
    let mut adapter = AnthropicClient::new()?;
    if let Some(base) = std::env::var_os("ANTHROPIC_BASE_URL") {
        adapter =
            adapter.with_base_url(base.to_str().context("ANTHROPIC_BASE_URL must be UTF-8")?)?;
    }
    let adapter = Arc::new(adapter);
    let mut providers = RoleProviders::new(verona_catalog::snapshot::bundled()?);
    providers.register("anthropic", adapter.clone(), credentials.clone());
    let tools = tools()?;
    let preamble = preamble(&cwd, &layout, &tools)?;
    let model = config
        .get(&KeyPath::new([
            "providers",
            "anthropic",
            "roles",
            "main",
            "model",
        ]))
        .and_then(|v| v.as_str())
        .context("the Anthropic main role has no model")?;
    let environment: Arc<dyn Environment> = Arc::new(LocalEnvironment::new(&cwd)?);
    let setup = LoopSetup {
        adapter,
        credentials,
        preamble,
        tools: Arc::new(tools),
        environment: Some(EnvironmentHandle::new(environment)),
        config: LoopConfig::new(ModelConfig::new(model)),
    }
    .with_scope_tools()?;
    let paths = layout.project_data(&project);
    let basis = match paths.source() {
        ProjectSource::Origin(_) => ProjectBasis::OriginUrl,
        ProjectSource::RepositoryRoot(_) => ProjectBasis::RepositoryRoot,
        ProjectSource::WorkingDirectory(_) => ProjectBasis::WorkingDirectory,
    };
    let assignment = SessionProjectAssigned {
        project_id: paths.source().project_id(),
        basis,
        working_directory: Some(
            cwd.to_str()
                .context("working directory must be UTF-8")?
                .into(),
        ),
        source: None,
    };
    let controls = controls(args, &config, &host)?;
    let scheduler = SchedulerConfig {
        rules: rules(&config)?,
        home: std::env::var_os("HOME").map(Into::into),
        ..SchedulerConfig::default()
    };
    let store = Arc::new(ProjectStore::open(paths.dir(), Arc::new(ModelIndexer))?);
    Ok((
        EngineBuilder::new(store, assignment, setup)
            .roles(providers)
            .config(config)
            .permissions(scheduler)
            .build(),
        controls,
    ))
}

fn install_logging(args: &LoggingArgs, secrets: Arc<SecretList>) -> Result<()> {
    let format = match args.log_format {
        args::LogFormat::Text => LogFormat::Human,
        args::LogFormat::Json => LogFormat::Json,
    };
    let filter = if args.log_level.is_some()
        || args.verbose > 0
        || args.quiet
        || (std::env::var_os(init::LOG_ENV_VAR).is_none()
            && std::env::var_os(init::FALLBACK_ENV_VAR).is_none())
    {
        Some(format!("{:?}", args.level()).to_lowercase())
    } else {
        None
    };
    init::init(&LogConfig {
        filter,
        stderr: args.log_file.is_none().then_some(format),
        file: args.log_file.as_ref().map(|path| FileSink {
            path: path.clone(),
            format,
        }),
        redactor: Some(secrets),
        ..LogConfig::default()
    })?;
    Ok(())
}

fn tools() -> Result<ToolRegistry> {
    let files = Arc::new(FileStateTracker::new());
    let mut registry = ToolRegistry::new();
    let builtins: Vec<Arc<dyn Tool>> = vec![
        Arc::new(ReadTool::new(files.clone())),
        Arc::new(EditTool::new(files.clone())),
        Arc::new(MultiEditTool::new(files.clone())),
        Arc::new(WriteTool::new(files)),
        Arc::new(GlobTool::new()),
        Arc::new(ListTool::new()),
        Arc::new(GrepTool::new()),
        Arc::new(ShellTool::new()),
    ];
    for tool in builtins {
        registry.register(ToolOrigin::Builtin, tool)?;
    }
    Ok(registry)
}

fn preamble(cwd: &Path, layout: &StorageLayout, tools: &ToolRegistry) -> Result<RequestPreamble> {
    let prompt = system::assemble(
        &system::system_registry()?,
        &SystemPromptInput {
            family: ModelFamily::new("claude")?,
            scope_guidance: None,
            tools: tools
                .definitions()
                .into_iter()
                .map(|d| ToolGuidance {
                    name: d.name,
                    guidance: d.description,
                })
                .collect(),
            environment: EnvironmentFacts {
                working_directory: cwd.to_owned(),
                platform: std::env::consts::OS.into(),
                date: httpdate::fmt_http_date(SystemTime::now()),
                git: git_state(cwd),
            },
        },
    )?;
    let mut preamble = RequestPreamble::assemble(&prompt, tools);
    let instructions = InstructionLoader::new(cwd)
        .with_user_dir(layout.config_dir())
        .load()?;
    if !instructions.text.is_empty() {
        preamble.0.system.push(SystemBlock::new(
            "preamble:project-instructions",
            instructions.text,
        ));
    }
    Ok(preamble)
}

fn git_state(cwd: &Path) -> Option<GitState> {
    find_git_root(cwd)?;
    let result = Command::new("git")
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=normal",
        ])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !result.status.success() {
        return None;
    }
    let mut state = GitState::default();
    for line in String::from_utf8_lossy(&result.stdout).lines() {
        if let Some(head) = line.strip_prefix("# branch.head ") {
            state.branch = (head != "(detached)").then(|| head.to_owned());
        } else if let Some(oid) = line.strip_prefix("# branch.oid ") {
            state.commit = (oid != "(initial)").then(|| oid.to_owned());
        } else if !line.starts_with("# ") {
            state.uncommitted_changes = true;
        }
    }
    Some(state)
}

fn rules(config: &Config) -> Result<RuleSet> {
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

fn rank(mode: PermissionMode) -> u8 {
    match mode {
        PermissionMode::Plan => 0,
        PermissionMode::Default => 1,
        PermissionMode::AcceptEdits => 2,
        PermissionMode::Bypass => 3,
    }
}

fn controls(args: &RunArgs, config: &Config, host: &Config) -> Result<Vec<Control>> {
    let mut controls = Vec::new();
    let role = args.role.as_deref().unwrap_or("main");
    if args.role.is_some() {
        controls.push(Control::Role { role: role.into() });
    }
    if let Some(model) = &args.model {
        controls.push(Control::ModelOverride {
            role: role.into(),
            provider: "anthropic".into(),
            model: model.clone(),
            effort: None,
        });
    }
    let key = KeyPath::new(["permissions", "default_mode"]);
    let configured = |config: &Config| -> Result<PermissionMode> {
        match config.get(&key) {
            Some(value) => Ok(value.clone().try_into()?),
            None => Ok(PermissionMode::default()),
        }
    };
    let explicit = args.permission_mode.map(|mode| match mode {
        args::PermissionMode::Default => PermissionMode::Default,
        args::PermissionMode::AcceptEdits => PermissionMode::AcceptEdits,
        args::PermissionMode::Plan => PermissionMode::Plan,
        args::PermissionMode::Bypass => PermissionMode::Bypass,
    });
    let effective = configured(config)?;
    let host_mode = configured(host)?;
    let mode = explicit.or_else(|| (rank(effective) > rank(host_mode)).then_some(host_mode));
    if let Some(mode) = mode {
        controls.push(Control::PermissionMode { mode });
    }
    Ok(controls)
}
