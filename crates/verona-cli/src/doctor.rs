//! Offline setup diagnostics for the headless CLI (#293).

mod agents;
mod layouts;

use crate::settings::providers::{BuiltinProvider, chat::Clients, transport_failure};
use crate::{Exit, args::DoctorArgs, settings};
use serde::Serialize;
use std::{
    collections::BTreeSet,
    fmt::Display,
    fs,
    io::{self, Write},
    path::Path,
};
use verona_catalog::refresh::{CatalogCache, Loaded};
use verona_config::{
    layer::{KeyPath, Source},
    load::{Config, ConfigError, WarningKind},
    paths::StorageLayout,
    personal::ProjectIdentity,
    schema::PERMISSIONS,
};
use verona_core::roles::RoleProviders;
use verona_credentials::resolve::{CredentialError, CredentialResolver, CredentialsConfig};
use verona_model::id::{EventId, IdGen, SystemIdGen};
use verona_roles::{
    config::{RolesConfig, load_roles},
    resolve::Resolver,
};
use verona_skills::grants::{Policy, SkillGrantsError};
use verona_store::layout::{catalog_file, objects_dir, objects_staging_dir, sessions_dir};
use verona_types::{ByteSize, ProviderId, error::ErrorChain, escape::Escaped};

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

pub(crate) fn run(args: &DoctorArgs, mut out: impl Write + Send + 'static) -> anyhow::Result<Exit> {
    let (args, json) = (args.clone(), args.json);
    crate::runtime::offline(
        move || Ok(diagnose(&args)),
        move |report| write_report(&report, json, &mut out),
    )
}

fn write_report(report: &Report, json: bool, out: &mut impl Write) -> anyhow::Result<Exit> {
    if json {
        crate::output::write_json_pretty(out, report)?;
    } else {
        // A name or message can quote a file from an untrusted checkout.
        for check in &report.checks {
            writeln!(
                out,
                "[{}] {}: {}",
                check.status.label(),
                Escaped::line(&check.name),
                Escaped::line(&check.message)
            )?;
            if let Some(fix) = &check.fix {
                writeln!(out, "  {}", Escaped::line(fix))?;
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
    // Permission rules, key files and the default storage roots below all
    // use this one home directory.
    match settings::permission_home() {
        Some(home) => report.add("home", Status::Ok, home.display(), None),
        None => report.add(
            "home",
            Status::Warning,
            "No absolute home directory. Permission rules anchored at ~ are rejected, and ~ in key file paths and instruction imports is not expanded.",
            Some("Set HOME to an absolute path."),
        ),
    }
    let layout = match StorageLayout::from_env() {
        Ok(layout) => layout,
        Err(err) => {
            report.failed(
                "storage",
                ErrorChain::new(&err),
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
                format!("{err:#}"),
                "Use -C to choose an existing project directory.",
            );
            return report;
        }
    };
    match ProjectIdentity::resolve(&cwd).and_then(|project| layout.project_data(&project)) {
        Ok(paths) => {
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
            ErrorChain::new(&err),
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
            check_config(&mut report, &config, &host, &layout, &cwd);
            check_hooks(&mut report, &config, &host, &cwd);
            if let Err(err) = layouts::check(&mut report, &cwd, &layout, &config, &host) {
                report.failed(
                    "layouts",
                    without_value(&err),
                    "Check the working directory and the [instructions] and [visibility] settings.",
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
                Some(ConfigError::Invalid { key, at, .. }) => invalid_setting(key, at.clone()),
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
    match settings::sandbox(host, cwd) {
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
            format!("{error:#}"),
            "Check the host [sandbox] section and workspace.",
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
            let parent = path.parent().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "catalog path has no parent")
            })?;
            probe_storage(parent)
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
        // The hook loader's errors show a handler's name and no other
        // settings value.
        Err(err) => report.failed(
            "hooks",
            without_value(&err),
            "Run verona config validate to check hook configuration.",
        ),
    }
}

/// Shows an error with its causes. If it is about a setting in an ordinary
/// section, such as the switch for Claude imports, its message can quote the
/// value, so only the key and the location are shown.
fn without_value(err: &anyhow::Error) -> String {
    match err.downcast_ref::<ConfigError>() {
        Some(ConfigError::Invalid { key, at, .. }) => invalid_setting(key, at.clone()),
        _ => format!("{err:#}"),
    }
}

/// Names a setting and where it is set, without the parser's message or a `-c`
/// argument, which can quote the value.
fn invalid_setting(key: &KeyPath, at: Option<Source>) -> String {
    match at.map(Source::without_override_value) {
        Some(at) => format!("Invalid value for {key} at {at}."),
        None => format!("Invalid value for {key}."),
    }
}

fn check_permissions(report: &mut Report, config: &Config, host: &Config, cwd: &Path) {
    if settings::validate_permissions(config, host, cwd, settings::permission_home()).is_err() {
        report.failed(
            "permissions",
            "The [permissions] section has an unknown key or an invalid rule, default mode or approval timeout.",
            "Run verona config validate to find the setting, then correct it.",
        );
    }
}

/// Reads the skill allowances as a session does when it starts (#1429).
///
/// The report leaves out the reason, because it can quote a path or a rule.
/// `verona config validate` prints it.
fn check_skill_grants(report: &mut Report, config: &Config, host: &Config, cwd: &Path) {
    let Err(err) = Policy::from_config(config, &settings::config_root(cwd)) else {
        return;
    };
    let (key, at) = match err {
        SkillGrantsError::Config(ConfigError::Invalid { key, at, .. }) => (key, at),
        SkillGrantsError::Config(_) | SkillGrantsError::Path | SkillGrantsError::Rules(_) => {
            let key = PERMISSIONS.key(["skill_grants"]);
            // A checkout can set the key too, but a session ignores it there.
            let at = host.locate(&key);
            (key, at)
        }
    };
    report.failed(
        "permissions.skill_grants",
        invalid_setting(&key, at),
        "Give each entry its own absolute manifest path without '..' and an allow list of supported rules. Run verona config validate for the reason.",
    );
}

fn check_config(
    report: &mut Report,
    config: &Config,
    host: &Config,
    layout: &StorageLayout,
    cwd: &Path,
) {
    report.add("config", Status::Ok, "Loaded layered configuration.", None);
    for warning in config.warnings() {
        match &warning.kind {
            WarningKind::UnknownKey { key } => report.add(
                "config",
                Status::Warning,
                format!("Unknown configuration key {key}."),
                None,
            ),
            WarningKind::IgnoredEnvVar { var, .. } => report.add(
                "config",
                Status::Warning,
                format!("Ignored environment variable {var}."),
                None,
            ),
            WarningKind::HostOnlySection { section } => report.add(
                "config",
                Status::Warning,
                format!(
                    "Host-only section [{}] is ignored in {}.",
                    section.name, warning.source
                ),
                Some(&format!(
                    "Move [{}] to the user or personal configuration file.",
                    section.name
                )),
            ),
        }
    }
    check_permissions(report, config, host, cwd);
    check_skill_grants(report, config, host, cwd);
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
    let credentials = match host.get_section::<CredentialsConfig>() {
        Ok(credentials) => credentials.unwrap_or_default(),
        Err(err) => {
            report.failed(
                "credentials",
                ErrorChain::new(&err),
                "Check the credentials.<provider> table in host settings.",
            );
            return;
        }
    };
    let chat = match Clients::load(host) {
        Ok(chat) => chat,
        Err(err) => {
            report.failed(
                "transport.chat_completions",
                format!("{err:#}"),
                "Check chat_completions in the host settings.",
            );
            return;
        }
    };
    let available = check_credentials(report, credentials, roles.as_ref(), &chat);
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
    let loaded = CatalogCache::new(layout.cache_dir())
        .load()
        .map_err(anyhow::Error::from);
    if let Ok(loaded) = &loaded {
        let (status, fix) = match loaded.passed_over {
            Some(_) => (
                Status::Warning,
                Some("Run `verona models refresh` to replace the saved catalog."),
            ),
            None => (Status::Ok, None),
        };
        let in_use = settings::catalog::in_use(loaded);
        report.add("catalog", status, format!("Using {in_use}."), fix);
    }
    let refreshable = loaded.as_ref().is_ok_and(Loaded::has_saved);
    let catalog = match loaded.and_then(|loaded| chat.catalog(loaded.catalog)) {
        Ok(loaded) => RoleProviders::new(loaded),
        Err(err) => {
            report.failed(
                "catalog",
                format!("{err:#}"),
                "Reinstall Verona with a valid bundled catalog.",
            );
            return;
        }
    };
    let resolver = Resolver::new(&roles.input, available, &catalog);
    for role in roles.input.roles.keys() {
        let name = format!("role.{role}");
        match resolver.resolve(role) {
            Ok(choice) => {
                let selected = format!(
                    "{} / {} (role {})",
                    choice.provider, choice.model, choice.served_by
                );
                // The policy can change the choice. An error says so itself.
                let reasons = choice.trace.data_policy_reasons();
                let message = reasons
                    .iter()
                    .fold(selected, |text, reason| format!("{text}. {reason}"));
                report.add(name, Status::Ok, message, None);
            }
            Err(err) => {
                let mut fix = "Check the provider credentials, model preferences, data policies and role requirements."
                    .to_owned();
                let reasons = err.trace().skipped().map(|(_, _, reason)| reason);
                if let Some(advice) = settings::catalog::refresh_advice(refreshable, reasons) {
                    fix = format!("{fix} {advice}.");
                }
                report.failed(name, err, &fix);
            }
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
    let mut names: BTreeSet<_> = supported.iter().copied().map(ProviderId::from).collect();
    if let Some(roles) = roles {
        names.extend(roles.input.providers.keys().cloned());
    }
    names.extend(credentials.providers.keys().cloned());
    let resolver = CredentialResolver::new(credentials);
    let mut transports: BTreeSet<_> = chat.names().collect();
    for builtin in BuiltinProvider::ALL {
        let provider = builtin.id();
        match builtin.adapter(None) {
            Ok(_) => {
                transports.insert(provider);
            }
            Err(err) => report.failed(
                format!("transport.{provider}"),
                transport_failure(&provider.into(), err),
                &format!(
                    "Check {} and the host TLS configuration.",
                    builtin.base_url_var()
                ),
            ),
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
                        available.insert(provider);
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
                report.failed(name, ErrorChain::new(&err), &fix);
            }
        }
    }
    available
}

fn check_servers(report: &mut Report, inspection: &verona_mcp::config::Inspection) {
    use verona_mcp::config::{ServerError, ServerSource};
    if inspection.configuration.is_err() {
        report.failed(
            "servers.config",
            "The mcp section has no servers table.",
            "Use a table under mcp.servers for each configured server.",
        );
    }
    for (name, entry) in &inspection.servers {
        match &entry.enabled {
            Ok(enabled) => server(report, name, !enabled, entry.approved),
            Err((source, error)) => {
                let (message, fix) = match error {
                    ServerError::Enablement => (
                        "The enabled or disabled flag is not a boolean.".to_owned(),
                        "Set enabled or disabled to true or false.",
                    ),
                    ServerError::Endpoint(rule) => (
                        ErrorChain::new(rule).to_string(),
                        "Set url to an HTTP or HTTPS address without embedded credentials.",
                    ),
                    ServerError::Namespace(_)
                    | ServerError::Filter(_)
                    | ServerError::Declaration(_)
                    | ServerError::InvalidOverride(_) => {
                        (error.to_string(), "Check the MCP server declaration.")
                    }
                };
                let status = if *source == ServerSource::ClaudeState {
                    Status::Warning
                } else {
                    Status::Failed
                };
                report.add(format!("server.{name}"), status, message, Some(fix));
            }
        }
    }
}

fn check_manifest(
    report: &mut Report,
    path: &Path,
    project: &Result<Option<usize>, verona_mcp::config::ManifestError>,
) {
    use verona_mcp::config::{MAX_MANIFEST_BYTES, ManifestError};
    match project {
        Ok(Some(0)) => report.add(
            "servers.project",
            Status::Ok,
            "No declared project servers.",
            None,
        ),
        Ok(Some(_)) => {}
        Ok(None) => report.add(
            "servers.project",
            Status::Ok,
            "No project .mcp.json manifest.",
            None,
        ),
        Err(err) => {
            let (message, fix) = match err {
                ManifestError::Inaccessible(_) | ManifestError::NotAFile => (
                    format!("Cannot read {} as a file.", path.display()),
                    "Check the project MCP manifest path.",
                ),
                ManifestError::Read(err) => (
                    format!("Cannot read {}: {err}", path.display()),
                    "Check the MCP manifest permissions.",
                ),
                ManifestError::TooLarge => (
                    format!(
                        "The MCP manifest exceeds {}.",
                        ByteSize::new(MAX_MANIFEST_BYTES)
                    ),
                    "Reduce the size of the project MCP manifest.",
                ),
                ManifestError::NotUtf8
                | ManifestError::InvalidJson
                | ManifestError::MissingServers
                | ManifestError::InvalidServers => (
                    format!("{} has no valid mcpServers object.", path.display()),
                    "Use JSON with a top-level mcpServers object.",
                ),
                ManifestError::InvalidDeclaration => (
                    format!(
                        "{} declares a server that is not an object.",
                        path.display()
                    ),
                    "Use a JSON object for each server under mcpServers.",
                ),
            };
            report.failed("servers.project", message, fix);
        }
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
