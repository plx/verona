//! Offline setup diagnostics for the headless CLI (#293).

mod layouts;

use crate::settings::providers::chat::Clients;
use crate::{Exit, args::DoctorArgs, settings};
use serde::Serialize;
use std::{
    collections::BTreeSet,
    fmt::Display,
    fs,
    io::{self, Read, Write},
    path::Path,
};
use verona_config::{
    layer::KeyPath,
    load::{Config, ConfigError, WarningKind},
    paths::StorageLayout,
    personal::ProjectIdentity,
};
use verona_core::roles::RoleProviders;
use verona_credentials::resolve::{CredentialError, CredentialResolver, CredentialsConfig};
use verona_model::id::{EventId, IdGen, SystemIdGen};
use verona_roles::{
    config::{RolesConfig, load_roles},
    resolve::Resolver,
};
use verona_store::layout::{catalog_file, objects_dir, objects_staging_dir, sessions_dir};
use verona_types::ProviderId;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Ok,
    Warning,
    Failed,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warning => "warning",
            Self::Failed => "failed",
        }
    }
}

#[derive(Serialize)]
struct Check {
    name: String,
    status: Status,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
}

#[derive(Default, Serialize)]
struct Report {
    checks: Vec<Check>,
}

impl Report {
    fn add(
        &mut self,
        name: impl Into<String>,
        status: Status,
        message: impl Display,
        fix: Option<&str>,
    ) {
        self.checks.push(Check {
            name: name.into(),
            status,
            message: message.to_string(),
            fix: fix.map(str::to_owned),
        });
    }

    fn failed(&mut self, name: impl Into<String>, message: impl Display, fix: &str) {
        self.add(name, Status::Failed, message, Some(fix));
    }

    fn path(&mut self, name: &str, path: &Path) {
        self.storage(name, path, probe_storage(path));
    }

    fn storage(&mut self, name: &str, path: &Path, result: io::Result<()>) {
        match result {
            Ok(()) => self.add(format!("storage.{name}"), Status::Ok, path.display(), None),
            Err(err) => self.failed(
                format!("storage.{name}"),
                format!("{}: {err}", path.display()),
                "Choose a writable VERONA_HOME or fix this storage path.",
            ),
        }
    }
}

pub(crate) fn run(args: &DoctorArgs, out: &mut impl Write) -> anyhow::Result<Exit> {
    let report = diagnose(args);
    if args.json {
        serde_json::to_writer_pretty(&mut *out, &report)?;
        writeln!(out)?;
    } else {
        for check in &report.checks {
            writeln!(
                out,
                "[{}] {}: {}",
                check.status.label(),
                check.name,
                check.message
            )?;
            if let Some(fix) = &check.fix {
                writeln!(out, "  {fix}")?;
            }
        }
    }
    Ok(
        if report.checks.iter().any(|c| c.status == Status::Failed) {
            Exit::Failure
        } else {
            Exit::Success
        },
    )
}

fn diagnose(args: &DoctorArgs) -> Report {
    let mut report = Report::default();
    let layout = match StorageLayout::from_env() {
        Ok(layout) => layout,
        Err(err) => {
            report.failed(
                "storage",
                err,
                "Set VERONA_HOME to an absolute, writable directory.",
            );
            return report;
        }
    };
    for (name, path) in [
        ("config", layout.config_dir()),
        ("data", layout.data_dir()),
        ("state", layout.state_dir()),
        ("cache", layout.cache_dir()),
        ("logs", layout.log_dir()),
    ] {
        report.path(name, path);
    }
    let cwd = match settings::working_directory(args.cwd.as_deref()) {
        Ok(cwd) => cwd,
        Err(err) => {
            report.failed(
                "project",
                err,
                "Use -C to choose an existing project directory.",
            );
            return report;
        }
    };
    match ProjectIdentity::resolve(&cwd) {
        Ok(project) => {
            let paths = layout.project_data(&project);
            let dir = paths.dir();
            report.path("project", dir);
            report.path("sessions", &sessions_dir(dir));
            report.path("objects", &objects_dir(dir));
            report.path("objects.tmp", &objects_staging_dir(dir));
            let catalog = catalog_file(dir);
            report.storage("catalog", &catalog, probe_catalog(&catalog));
        }
        Err(err) => report.failed(
            "storage.project",
            err,
            "Check that the project and its Git metadata are readable.",
        ),
    }
    match settings::load(&cwd, &layout, &args.config) {
        Ok((config, host)) => {
            check_sandbox(&mut report, &host, &cwd);
            let trust = if config.workspace_trusted() {
                "Trusted checkout."
            } else {
                "Project-defined programs and permission grants are restricted. Use verona trust to review this checkout."
            };
            report.add("workspace.trust", Status::Ok, trust, None);
            check_config(&mut report, &config, &host, &layout);
            check_hooks(&mut report, &config, &host, &cwd);
            if layouts::check(&mut report, &cwd, &layout, &config, &host).is_err() {
                report.failed(
                    "layouts",
                    "Cannot resolve instruction settings or filesystem roots.",
                    "Check the working directory and [instructions] configuration.",
                );
            }
        }
        Err(err) => {
            // A parser's diagnostic can include the literal input. Retain its
            // location and omit values that might refer to credentials.
            let detail = match err.downcast_ref::<ConfigError>() {
                Some(ConfigError::Parse { path, location, .. }) => {
                    format!("Invalid TOML at {}:{location}.", path.display())
                }
                Some(ConfigError::Invalid { key, .. }) => format!("Invalid value for {key}."),
                Some(ConfigError::Io { path, source }) => {
                    format!("Cannot read {}: {source}", path.display())
                }
                _ => "Cannot load project configuration or overrides.".into(),
            };
            report.failed(
                "config",
                detail,
                "Correct the configuration and run doctor again.",
            );
        }
    }
    report
}

// Inspect the host configuration only. The live OS probe belongs to startup.
fn check_sandbox(report: &mut Report, host: &Config, cwd: &Path) {
    let Ok(settings) = host.section::<verona_sandbox::Settings>("sandbox") else {
        report.failed(
            "sandbox",
            "Invalid sandbox settings.",
            "Check the host [sandbox] section.",
        );
        return;
    };
    match settings.unwrap_or_default().configured(cwd) {
        Ok(None) => report.add(
            "sandbox",
            Status::Warning,
            "OS shell sandbox is disabled.",
            None,
        ),
        Ok(Some(_)) => report.add(
            "sandbox",
            Status::Ok,
            "Shell sandbox configured. Session startup checks OS support.",
            None,
        ),
        Err(error) => report.failed(
            "sandbox",
            error,
            "Check the host sandbox.worker path and workspace.",
        ),
    }
}

// Check access on a new installation without creating long-lived directories.
fn probe_storage(path: &Path) -> io::Result<()> {
    for ancestor in path.ancestors() {
        match fs::metadata(ancestor) {
            Ok(meta) if meta.is_dir() => {
                let marker = ancestor.join(format!(
                    ".verona-doctor-{}",
                    SystemIdGen.next_id::<EventId>()
                ));
                drop(fs::File::create_new(&marker)?);
                return fs::remove_file(marker);
            }
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    format!("{} is not a directory", ancestor.display()),
                ));
            }
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    && fs::symlink_metadata(ancestor).is_err() => {}
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no existing ancestor directory",
    ))
}

// Never create a database while diagnosing it. The store needs both read
// and write access to an existing catalog.
fn probe_catalog(path: &Path) -> io::Result<()> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => {
            fs::OpenOptions::new().read(true).write(true).open(path)?;
            Ok(())
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular catalog file",
        )),
        Err(err)
            if err.kind() == io::ErrorKind::NotFound && fs::symlink_metadata(path).is_err() =>
        {
            probe_storage(path.parent().expect("catalog path has a project parent"))
        }
        Err(err) => Err(err),
    }
}

fn check_hooks(report: &mut Report, config: &Config, host: &Config, cwd: &Path) {
    match settings::hooks(config, host, cwd) {
        Ok(hooks) => {
            // Removal is no general fix: Claude Code itself still runs an
            // imported SessionEnd hook from the shared settings file.
            if let Some(warning) = crate::config::unreachable_end_hooks(&hooks) {
                report.add("hooks", Status::Warning, warning, None);
            }
        }
        Err(_) => report.failed(
            "hooks",
            "Invalid enabled hook settings.",
            "Run verona config validate to check hook configuration.",
        ),
    }
}

fn check_config(report: &mut Report, config: &Config, host: &Config, layout: &StorageLayout) {
    report.add("config", Status::Ok, "Loaded layered configuration.", None);
    for warning in config.warnings() {
        match &warning.kind {
            WarningKind::UnknownKey { key } if key != &KeyPath::new(["credentials"]) => {
                report.add(
                    "config",
                    Status::Warning,
                    format!("Unknown configuration key {key}."),
                    None,
                );
            }
            WarningKind::IgnoredEnvVar { var, .. } => report.add(
                "config",
                Status::Warning,
                format!("Ignored environment variable {var}."),
                None,
            ),
            WarningKind::UnknownKey { .. } => {}
        }
    }
    if settings::rules(config).is_err()
        || settings::permission_mode(config).is_err()
        || settings::permission_mode(host).is_err()
    {
        report.failed(
            "permissions",
            "The permission rules or default mode are invalid.",
            "Correct permissions.rules and permissions.default_mode in your settings.",
        );
    }
    if let Some(section) = config.values().get("mcp") {
        match section.get("servers").and_then(|v| v.as_table()) {
            Some(servers) => {
                for (name, entry) in servers {
                    server(
                        report,
                        name,
                        entry
                            .get("enabled")
                            .is_some_and(|v| v.as_bool() == Some(false)),
                        config.workspace_trusted()
                            || host.get(&KeyPath::new(["mcp", "servers", name])).is_some(),
                    );
                }
            }
            None => report.failed(
                "servers.config",
                "The mcp section has no servers table.",
                "Use a table under mcp.servers for each configured server.",
            ),
        }
    }
    let roles = match load_roles(config) {
        Ok(roles) => Some(roles),
        Err(err) => {
            report.failed(
                "roles",
                err.key().map_or_else(
                    || "Invalid role definitions or provider preferences.".to_owned(),
                    |key| format!("Invalid role or provider setting at {key}."),
                ),
                "Check role definitions, fallback references and provider preferences.",
            );
            None
        }
    };
    let Ok(credentials) = host.section::<CredentialsConfig>("credentials") else {
        report.failed(
            "credentials",
            "Invalid credential source configuration.",
            "Check the credentials.<provider> table in host settings.",
        );
        return;
    };
    let Ok(chat) = Clients::load(host) else {
        report.failed(
            "transport.chat_completions",
            "Invalid Chat Completions deployment.",
            "Check chat_completions in the host settings.",
        );
        return;
    };
    let available = check_credentials(
        report,
        credentials.unwrap_or_default(),
        roles.as_ref(),
        &chat,
    );
    if let Some(roles) = roles {
        check_roles(report, roles, &available, layout, &chat);
    }
}

fn check_roles(
    report: &mut Report,
    roles: RolesConfig,
    available: &BTreeSet<ProviderId>,
    layout: &StorageLayout,
    chat: &Clients,
) {
    for warning in roles.warnings {
        report.add(
            "roles",
            Status::Warning,
            format!("Suspicious role configuration at {}.", warning.key),
            None,
        );
    }
    let catalog = match verona_catalog::refresh::CatalogCache::new(layout.cache_dir())
        .load()
        .map_err(anyhow::Error::from)
        .and_then(|loaded| chat.catalog(loaded.catalog))
    {
        Ok(loaded) => RoleProviders::new(loaded),
        Err(err) => {
            report.failed(
                "catalog",
                err,
                "Reinstall Verona with a valid bundled catalog.",
            );
            return;
        }
    };
    let resolver = Resolver::new(&roles.input, available, &catalog);
    for role in roles.input.roles.keys() {
        let name = format!("role.{role}");
        match resolver.resolve(role) {
            Ok(choice) => report.add(
                name,
                Status::Ok,
                format!(
                    "{} / {} (role {})",
                    choice.provider, choice.model, choice.served_by
                ),
                None,
            ),
            Err(err) => report.failed(
                name,
                err,
                "Check the provider credentials, model preferences and role requirements.",
            ),
        }
    }
}

fn check_credentials(
    report: &mut Report,
    credentials: CredentialsConfig,
    roles: Option<&RolesConfig>,
    chat: &Clients,
) -> BTreeSet<ProviderId> {
    let supported: BTreeSet<_> = settings::providers::SUPPORTED
        .into_iter()
        .chain(chat.names())
        .collect();
    let mut names: BTreeSet<_> = supported.iter().copied().map(str::to_owned).collect();
    if let Some(roles) = roles {
        names.extend(roles.input.providers.keys().map(ToString::to_string));
    }
    names.extend(credentials.providers.keys().cloned());
    let resolver = CredentialResolver::new(credentials);
    let mut transports: BTreeSet<_> = chat.names().collect();
    for provider in settings::providers::SUPPORTED {
        if settings::providers::adapter(provider).is_ok() {
            transports.insert(provider);
        } else {
            report.failed(
                format!("transport.{provider}"),
                format!("Cannot initialize the {provider} transport."),
                &format!(
                    "Check {}_BASE_URL and the host TLS configuration.",
                    provider.to_ascii_uppercase()
                ),
            );
        }
    }
    let mut available = BTreeSet::new();
    for provider in chat.names().filter(|p| chat.anonymous(p)) {
        names.remove(provider);
        report.add(
            format!("credentials.{provider}"),
            Status::Ok,
            "No key required by the configured deployment.",
            None,
        );
        available.insert(provider.into());
    }
    let results: Vec<_> = names
        .into_iter()
        .map(|provider| {
            let key = resolver.resolve(&provider);
            (provider, key)
        })
        .collect();
    let has_transport = !available.is_empty()
        || results
            .iter()
            .any(|(provider, key)| key.is_ok() && transports.contains(provider.as_str()));
    for (provider, key) in results {
        let name = format!("credentials.{provider}");
        match key {
            Ok(key) => {
                if supported.contains(provider.as_str()) {
                    report.add(
                        name,
                        Status::Ok,
                        format!("Found a key in {}.", key.source),
                        None,
                    );
                    if transports.contains(provider.as_str()) {
                        available.insert(provider.into());
                    }
                } else {
                    report.add(name,Status::Warning,format!("Found a key in {}. This provider has no headless transport in this build.",key.source),None);
                }
            }
            Err(CredentialError::NotFound { .. })
                if (has_transport || !supported.contains(provider.as_str()))
                    && resolver.config().provider(&provider).is_none() =>
            {
                report.add(
                    name,
                    Status::Warning,
                    "No key configured for this optional provider.",
                    None,
                );
            }
            Err(err) => {
                let alternative = format!(
                    "configure a readable key file or working helper in credentials.{provider}"
                );
                let fix = match resolver.env_var_names(&provider).first() {
                    Some(var) => format!("Set {var} or {alternative}."),
                    None => format!("To supply this key, {alternative}."),
                };
                report.failed(name, err, &fix);
            }
        }
    }
    available
}

// Doctor inspects the declarations without starting a server.
fn check_manifest(report: &mut Report, path: &Path, trusted: bool) {
    const MAX_MANIFEST_SIZE: u64 = 1024 * 1024;
    match fs::metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            report.add(
                "servers.project",
                Status::Ok,
                "No project .mcp.json manifest.",
                None,
            );
            return;
        }
        Ok(meta) if meta.is_file() => {}
        _ => {
            report.failed(
                "servers.project",
                format!("Cannot read {} as a file.", path.display()),
                "Check the project MCP manifest path.",
            );
            return;
        }
    }
    // Bound reads of a project-supplied file, including files that grow
    // between metadata lookup and open.
    let mut bytes = Vec::new();
    if let Err(err) = fs::File::open(path)
        .and_then(|file| file.take(MAX_MANIFEST_SIZE + 1).read_to_end(&mut bytes))
    {
        report.failed(
            "servers.project",
            format!("Cannot read {}: {err}", path.display()),
            "Check the MCP manifest permissions.",
        );
        return;
    }
    if bytes.len() as u64 > MAX_MANIFEST_SIZE {
        report.failed(
            "servers.project",
            "The MCP manifest exceeds 1 MiB.",
            "Reduce the size of the project MCP manifest.",
        );
        return;
    }
    let manifest = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
    let Some(servers) = manifest
        .as_ref()
        .and_then(|v| v.get("mcpServers"))
        .and_then(|v| v.as_object())
    else {
        report.failed(
            "servers.project",
            format!("{} has no valid mcpServers object.", path.display()),
            "Use JSON with a top-level mcpServers object.",
        );
        return;
    };
    if servers.is_empty() {
        report.add(
            "servers.project",
            Status::Ok,
            "No declared project servers.",
            None,
        );
    }
    for (name, entry) in servers {
        server(
            report,
            name,
            entry.get("disabled").and_then(serde_json::Value::as_bool) == Some(true),
            trusted,
        );
    }
}

fn server(report: &mut Report, name: &str, disabled: bool, approved: bool) {
    let check = format!("server.{name}");
    if disabled {
        report.add(check, Status::Ok, "Disabled in configuration.", None);
    } else if approved {
        report.add(
            check,
            Status::Ok,
            "Enabled. Connectivity is checked at session startup.",
            None,
        );
    } else {
        report.add(
            check,
            Status::Warning,
            "Project server awaits checkout approval.",
            Some("Review this checkout with verona trust."),
        );
    }
}
