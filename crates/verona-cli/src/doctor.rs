//! Offline setup diagnostics for the headless CLI (#293).

mod agents;
mod invalid;
mod layouts;

use crate::settings::{
    offline::{Failure, Views},
    providers::{BuiltinProvider, chat::Clients, transport_failure},
};
use crate::{Exit, args::DoctorArgs, settings};
use serde::Serialize;
use std::{
    collections::BTreeSet,
    fmt::Display,
    fs,
    io::{self, Write},
    path::Path,
};
use verona_config::{
    layer::{KeyPath, Source},
    load::{Config, ConfigError, WarningKind},
    paths::StorageLayout,
    personal::ProjectIdentity,
};
use verona_core::roles::RoleProviders;
use verona_credentials::resolve::{CredentialError, CredentialResolver, CredentialsConfig};
use verona_instructions::DiscoverError;
use verona_mcp::config::{Inspection, MAX_MANIFEST_BYTES, ManifestError, ServerError};
use verona_model::id::{EventId, IdGen, SystemIdGen};
use verona_provider::http::ProxyConfig;
use verona_roles::{
    config::{RolesConfig, load_roles},
    resolve::Resolver,
};
use verona_store::layout::{catalog_file, objects_dir, objects_staging_dir, sessions_dir};
use verona_types::{AbsolutePath, ByteSize, ProviderId, error::ErrorChain, escape::Escaped};

/// The advice when the search for the project fails.
const READABLE_PROJECT: &str = "Check that the project and its Git metadata are readable.";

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
    /// The invalid settings that have a check, and where each one is set.
    #[serde(skip)]
    reported: Vec<(KeyPath, Option<Source>)>,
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
    if let Err(error) = ProxyConfig::Environment.check() {
        report.failed(
            "proxy",
            format!("Verona sends no request through a client that uses a proxy: {error}."),
            "Use an address such as http://proxy.example:3128, or unset the variable to connect directly. In a user name or password, percent-encode characters such as @ and /.",
        );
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
        Err(err) => report.failed("storage.project", ErrorChain::new(&err), READABLE_PROJECT),
    }
    match settings::load(&cwd, &layout, &args.config) {
        Ok((config, host)) => {
            let views = Views {
                config: &config,
                host: &host,
                layout: &layout,
                cwd: &cwd,
            };
            check_settings(&mut report, &views);
        }
        // Verona does not know whose settings to load, so none is at fault.
        Err(err) if err.is::<DiscoverError>() => {
            report.failed("config", format!("{err:#}"), READABLE_PROJECT);
        }
        Err(err) => {
            // A parser's diagnostic can include the literal input. Retain its
            // location and omit values that might refer to credentials.
            let detail = match err.downcast_ref::<ConfigError>() {
                Some(ConfigError::Parse { path, location, .. }) => {
                    format!("Invalid TOML at {}:{location}.", path.display())
                }
                Some(ConfigError::Invalid { key, at, .. }) => {
                    let at = at.clone().map(Source::without_override_value);
                    invalid::name(key, at.as_ref())
                }
                Some(ConfigError::Io { path, source, .. }) => {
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

fn check_settings(report: &mut Report, views: &Views<'_>) {
    let &Views {
        config,
        host,
        layout,
        cwd,
    } = views;
    check_sandbox(report, host, cwd.as_path());
    let trust = if config.workspace_trusted() {
        "Trusted checkout."
    } else {
        "Project-defined programs and permission grants are restricted. Use verona trust to review this checkout."
    };
    report.add("workspace.trust", Status::Ok, trust, None);
    check_config(report, views);
    check_hooks(report, config, host, cwd);
    if let Err(err) = layouts::check(report, cwd, layout, config, host) {
        let failure = Failure::shown(
            "layouts",
            "Check the working directory and the [instructions] and [visibility] settings.",
        );
        invalid::failed(report, &err, &failure, None);
    }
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
        // `invalid::check` reports it.
        Err(_) => {}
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

fn check_hooks(report: &mut Report, config: &Config, host: &Config, cwd: &AbsolutePath) {
    // `invalid::check` reports an error.
    let Ok(hooks) = settings::hooks(config, host, cwd) else {
        return;
    };
    // Removal is no general fix: Claude Code itself still runs an imported
    // SessionEnd hook from the shared settings file.
    if let Some(warning) = crate::config::unreachable_end_hooks(&hooks) {
        report.add("hooks", Status::Warning, warning, None);
    }
}

fn check_config(report: &mut Report, views: &Views<'_>) {
    let &Views {
        config,
        host,
        layout,
        ..
    } = views;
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
    invalid::check(report, views);
    // That has a check for each error here. The keys and the roles can only be
    // checked with settings that load.
    let roles = load_roles(config).ok();
    let (Ok(credentials), Ok(chat)) = (host.get_section(), Clients::load(host)) else {
        return;
    };
    let credentials: CredentialsConfig = credentials.unwrap_or_default();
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
    // `invalid::check` reports an error.
    let Ok(current) = settings::catalog::load(layout, chat) else {
        return;
    };
    let (status, fix) = if current.passed_over() {
        (
            Status::Warning,
            Some("Run `verona models refresh` to replace the saved catalog."),
        )
    } else {
        (Status::Ok, None)
    };
    report.add(
        "catalog",
        status,
        format!("Using {}.", current.in_use()),
        fix,
    );
    if let Some(changes) = current.changes() {
        report.add("catalog.overrides", Status::Ok, changes, None);
    }
    if let Some(unused) = current.unused() {
        report.add(
            "catalog.overrides",
            Status::Warning,
            unused,
            Some("Check the spelling of each key, or run `verona models refresh`."),
        );
    }
    let missing = current.missing;
    let catalog = RoleProviders::new(current.catalog);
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
                let skipped = err.trace().skipped();
                let reasons = skipped.map(|(_, provider, reason)| (provider, reason));
                if let Some(advice) = missing.advice(reasons) {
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

fn check_servers(report: &mut Report, inspection: &Inspection) {
    const FIX: &str = "Use a table under mcp.servers for each configured server.";
    // A session ignores what only an unapproved checkout declares.
    if let Err(error) = &inspection.configuration {
        report.failed("servers.config", ErrorChain::new(error), FIX);
    } else if let Err(error) = &inspection.pending_configuration {
        unapproved(report, "servers.config", ErrorChain::new(error), FIX);
    }
    for (name, entry) in &inspection.servers {
        let error = match &entry.enabled {
            Ok(enabled) => {
                server(report, name, !enabled, entry.approved);
                continue;
            }
            Err(error) => error,
        };
        let fix = server_fix(&error.source);
        // The error names the key and where it is, and never a value.
        let (name, error) = (format!("server.{name}"), ErrorChain::new(error));
        if entry.approved {
            report.failed(name, error, fix);
        } else {
            unapproved(report, name, error, fix);
        }
    }
    // Each of these servers has its own check above, for what it is now.
    for (name, error) in &inspection.pending_errors {
        let fix = server_fix(&error.source);
        unapproved(
            report,
            format!("server.{name}"),
            ErrorChain::new(error),
            fix,
        );
    }
    for (name, entry) in &inspection.unmatched {
        report.add(
            format!("server.{name}"),
            Status::Warning,
            format!("{entry}."),
            Some(
                "If this is a server of your own, add its command or url. If another project \
                 declares the server, you can keep the entry for that project.",
            ),
        );
    }
}

fn server_fix(error: &ServerError) -> &'static str {
    match error {
        ServerError::Enablement(_) => "Set enabled or disabled to true or false.",
        ServerError::Endpoint(_) => {
            "Set url to an HTTP or HTTPS address without embedded credentials."
        }
        ServerError::Namespace(_)
        | ServerError::Filter(_)
        | ServerError::Declaration { .. }
        | ServerError::InvalidOverride { .. } => "Check the MCP server declaration.",
    }
}

/// A warning about a declaration that no session reads until the checkout is
/// approved.
fn unapproved(report: &mut Report, name: impl Into<String>, problem: impl Display, fix: &str) {
    report.add(
        name,
        Status::Warning,
        format!("Awaits checkout approval. After that, no session can start: {problem}"),
        Some(&format!(
            "{fix} Do this before you approve the checkout with verona trust."
        )),
    );
}

/// The check for the user's Claude state file, if a session cannot read it.
fn check_claude_state(report: &mut Report, path: &Path, error: &ManifestError) {
    report.failed(
        "servers.claude",
        format!("Cannot use {}: {}", path.display(), ErrorChain::new(error)),
        "Correct the file, or set instructions.sources.claude to false in the user configuration.",
    );
}

fn check_manifest(
    report: &mut Report,
    path: &Path,
    project: &Result<Option<usize>, ManifestError>,
    approved: bool,
) {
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
                        "{} exceeds {}.",
                        path.display(),
                        ByteSize::new(MAX_MANIFEST_BYTES)
                    ),
                    "Reduce the size of the project MCP manifest.",
                ),
                ManifestError::NotUtf8(_) | ManifestError::InvalidJson { .. } => (
                    format!("Cannot use {}: {}.", path.display(), ErrorChain::new(err)),
                    "Use JSON with a top-level mcpServers object.",
                ),
                ManifestError::MissingServers | ManifestError::InvalidServers => (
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
            if approved {
                report.failed("servers.project", message, fix);
            } else {
                unapproved(report, "servers.project", message, fix);
            }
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
