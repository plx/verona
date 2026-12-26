//! What a client of `verona serve` reads when no session can open (#1476).
//!
//! The client can be another program or a remote editor. It gets the reason,
//! but no path of the host and no value of the configuration, which the text
//! of an error can hold. Every other command prints the whole error.
//!
//! [`describe`] shows an error that it does not know as it is. So an error
//! that the setup of a session can newly return needs a look: if its message
//! or a cause has a path or a value, give it an arm in [`Link::of`].

use std::{
    error::Error,
    io,
    path::{Path, PathBuf},
};

use verona_config::{
    layer::{Layer, Origin, Source},
    load::{ConfigError, without_value},
    paths::PathsError,
};
use verona_core::{
    controls::SettingsError, decisions::ConsultationError, roles::RoleError,
    scheduler::InstructionError,
};
use verona_exec::{env::EnvError, process::ProcessError};
use verona_hooks::config::HookSettingsError;
use verona_instructions::{DiscoverError, LoadError as DiscoveryError};
use verona_lsp::{manager::ManagerError, registry::RegistryError};
use verona_mcp::config::{DeclaredAt, InvalidServer, ServersError};
use verona_permissions::{claude::ImportError, matcher::MatcherError, paths::PathPolicyError};
use verona_roles::config::RolesConfigError;
use verona_skills::grants::SkillGrantsError;
use verona_store::layout::LayoutError;
use verona_telemetry::init::InitError;
use verona_tools::{result::ToolError, source::SourceError};
use verona_types::escape::Escaped;

use crate::settings::{RulePlace, SettingPlace, catalog::LoadError};

/// The text of an error for a client.
pub(super) struct Described {
    /// The error and its causes, as anyhow's `{:#}` shows them.
    pub(super) text: String,
    /// What the text leaves out, for the server's log.
    pub(super) hidden: Option<Hidden>,
}

/// The file, directory or program that an error names.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Hidden {
    pub(super) path: PathBuf,
    /// The layer of a configuration file.
    pub(super) layer: Option<Layer>,
}

/// Describes `error` and its causes for a client.
pub(super) fn describe(error: &anyhow::Error) -> Described {
    // anyhow finds a context by its type only from the outermost error, so
    // compare the text of each link with the ones that name a file.
    let places: Vec<_> = [
        error
            .downcast_ref::<RulePlace>()
            .map(|place| (place.to_string(), Some(&place.at))),
        error
            .downcast_ref::<SettingPlace>()
            .map(|place| (place.to_string(), place.at.as_ref())),
    ]
    .into_iter()
    .flatten()
    .collect();

    let mut texts = Vec::new();
    let mut hidden = None;
    let mut next: Option<&(dyn Error + 'static)> = Some(error.as_ref());
    while let Some(error) = next {
        let whole = error.to_string();
        let place = places.iter().find(|(text, _)| *text == whole);
        let link = match place {
            Some((_, at)) => Link::placed(&whole, *at),
            None => Link::of(error),
        };
        texts.push(link.text);
        hidden = hidden.or(link.hidden);
        next = if link.ends { None } else { error.source() };
    }
    Described {
        text: texts.join(": "),
        hidden,
    }
}

/// One error of a chain, as a client reads it.
struct Link {
    text: String,
    hidden: Option<Hidden>,
    /// Whether to leave out the causes.
    ends: bool,
}

impl Link {
    fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            hidden: None,
            ends: false,
        }
    }

    fn hiding(mut self, path: impl Into<PathBuf>) -> Self {
        self.hidden = Some(Hidden {
            path: path.into(),
            layer: None,
        });
        self
    }

    /// Leaves out the causes, because they repeat what this text leaves out.
    fn ending(mut self) -> Self {
        self.ends = true;
        self
    }

    /// `whole`, a message that shows `at` as its own text does.
    fn placed(whole: &str, at: Option<&Source>) -> Self {
        let Some(at) = at else {
            return Self::new(whole);
        };
        let mut link = Self::new(whole.replace(&at.to_string(), &at.without_path()));
        link.hidden = file(at);
        link
    }

    /// The message of `error` alone. An error that shows another one as its own
    /// does not have it as a source, so each of these types is here.
    fn of(error: &(dyn Error + 'static)) -> Self {
        Self::of_settings(error)
            .or_else(|| Self::of_values(error))
            .or_else(|| Self::of_host(error))
            .unwrap_or_else(|| Self::new(error.to_string()))
    }

    /// An error that names a setting and where it is.
    fn of_settings(error: &(dyn Error + 'static)) -> Option<Self> {
        if let Some(error) = error.downcast_ref::<ConfigError>() {
            return Some(Self::config(error));
        }
        if let Some(error) = error.downcast_ref::<RolesConfigError>() {
            return Some(Self::roles(error));
        }
        if let Some(error) = error.downcast_ref::<RegistryError>() {
            return Some(Self::language_servers(error));
        }
        if let Some(error) = error.downcast_ref::<RoleError>() {
            return Some(Self::role(error));
        }
        if let Some(error) = error.downcast_ref::<SettingsError>() {
            return Some(Self::session_settings(error));
        }
        if let Some(error) = error.downcast_ref::<ConsultationError>() {
            return Some(Self::decisions(error));
        }
        if let Some(error) = error.downcast_ref::<HookSettingsError>() {
            return Some(match error {
                HookSettingsError::Config(error) => Self::config(error),
                HookSettingsError::Handler { at, .. } => {
                    Self::placed(&error.to_string(), at.as_ref())
                }
                HookSettingsError::Claude { layer, path, .. } => Self::new(format!(
                    "cannot import {layer} Claude hooks from {}",
                    name(path)
                ))
                .hiding(path),
            });
        }
        error
            .downcast_ref::<SkillGrantsError>()
            .map(|error| match error {
                SkillGrantsError::Config(error) => Self::config(error),
                SkillGrantsError::Rules { at, .. } => Self::placed(&error.to_string(), at.as_ref()),
            })
    }

    /// An error that quotes a value.
    fn of_values(error: &(dyn Error + 'static)) -> Option<Self> {
        if let Some(error) = error.downcast_ref::<MatcherError>() {
            return Some(Self::rule(error));
        }
        if let Some(error) = error.downcast_ref::<ImportError>() {
            // Leaves out each rule as it is written.
            let reasons = error.diagnostics.iter().map(|issue| {
                format!(
                    "permissions.{}[{}]: {}",
                    error.effect, issue.index, issue.reason
                )
            });
            return Some(Self::new(reasons.collect::<Vec<_>>().join("; ")));
        }
        // How `settings::rules` reports a rule that does not decode.
        if let Some(error) = error.downcast_ref::<toml::de::Error>() {
            return Some(Self::new(without_value(error.message())));
        }
        if let Some(error) = error.downcast_ref::<Escaped<toml::de::Error>>() {
            // A line under the message names the field at fault.
            let shown = error.to_string();
            let (message, field) = shown.split_once('\n').unwrap_or((&shown, ""));
            let text = format!("{}\n{field}", without_value(message));
            return Some(Self::new(text.trim_end()));
        }
        if let Some(error) = error.downcast_ref::<Escaped<serde_json::Error>>() {
            // Why the user's `models.json` is not valid. Only two kinds of
            // message quote a value: the ones that `without_value` knows, and
            // `MoneyError`, which ends with a price that is out of range.
            let whole = error.to_string();
            let text = without_value(&whole);
            let text = match whole.rsplit_once(", not ") {
                _ if text != "invalid value" => text,
                Some((expected, _)) if whole.starts_with("expected a finite, ") => expected.into(),
                _ => whole,
            };
            return Some(Self::new(text));
        }
        error
            .is::<serde_json::Error>()
            .then(|| Self::new("the JSON of a saved record is not valid"))
    }

    /// An error about a file, a directory or a program.
    fn of_host(error: &(dyn Error + 'static)) -> Option<Self> {
        if let Some(error) = error.downcast_ref::<PathsError>() {
            return Some(match error {
                PathsError::Io { path, .. } | PathsError::RelativeHome(path) => {
                    Self::new(error.without_paths()).hiding(path)
                }
                PathsError::NoHomeDir => Self::new(error.without_paths()),
            });
        }
        // These two leave the path out of their own message.
        if let Some(error) = error.downcast_ref::<LayoutError>() {
            let link = Self::new(error.to_string());
            return Some(match error {
                LayoutError::Io { path, .. } => link.hiding(path),
                LayoutError::Journal(_) | LayoutError::Catalog(_) => link,
            });
        }
        if let Some(error) = error.downcast_ref::<LoadError>() {
            let link = Self::new(error.to_string());
            return Some(match error {
                LoadError::Overrides { file, .. } => link.hiding(file),
                LoadError::Catalog(_) => link,
            });
        }
        if let Some(error) = error.downcast_ref::<ServersError>() {
            return Some(match error {
                ServersError::Settings(error) => Self::config(error),
                ServersError::Manifest { path, .. } => {
                    Self::new(format!("reading MCP manifest {}", name(path))).hiding(path)
                }
                ServersError::Server(error) => Self::server(error),
                ServersError::Start { .. }
                | ServersError::Catalogue { .. }
                | ServersError::TimedOut { .. } => Self::new(error.to_string()),
            });
        }
        // Why an MCP server did not start or list its tools.
        if error.is::<Escaped<ToolError>>() || error.is::<Escaped<SourceError>>() {
            return Some(Self::new(without_url(&error.to_string())));
        }
        if let Some(error) = error.downcast_ref::<ManagerError>() {
            return Some(match error {
                ManagerError::Registry(error) => Self::language_servers(error),
                ManagerError::Io(error) => Self::of(error),
                ManagerError::Unmanaged(path) => {
                    Self::new("no managed language server for the directory").hiding(path)
                }
                ManagerError::Uri(path) => {
                    Self::new("no URI can name a path to a language server").hiding(path)
                }
                ManagerError::Path(_) => {
                    Self::new("a language server cannot use a path of the project")
                }
                ManagerError::Install(_) | ManagerError::Client(_) => Self::new(error.to_string()),
            });
        }
        match error.downcast_ref::<InstructionError>() {
            Some(InstructionError::Load(DiscoveryError::Discover(error))) => {
                return Some(Self::directory(error));
            }
            Some(InstructionError::Rules(error)) => return Some(Self::rule(error)),
            Some(InstructionError::Paths(error)) => return Some(Self::of(error)),
            Some(InstructionError::Root(error)) => return Some(Self::environment(error)),
            None => {}
        }
        if let Some(error) = error.downcast_ref::<DiscoverError>() {
            return Some(Self::directory(error));
        }
        if error.is::<PathPolicyError>() {
            return Some(Self::new("could not protect the execution roots").ending());
        }
        if let Some(error) = error.downcast_ref::<EnvError>() {
            return Some(Self::environment(error));
        }
        if let Some(error) = error.downcast_ref::<ProcessError>() {
            return Some(Self::process(error));
        }
        if let Some(error) = error.downcast_ref::<InitError>() {
            return Some(match error {
                InitError::OpenFile { path, .. } => {
                    Self::new("cannot open the log file").hiding(path)
                }
                InitError::InvalidFilter { source_kind, .. } => {
                    Self::new(format!("invalid log filter from {source_kind:?}")).ending()
                }
                InitError::AlreadyInitialized(_) | InitError::Privacy(_) => {
                    Self::new(error.to_string())
                }
                #[cfg(all(feature = "dev-disclosure", debug_assertions))]
                InitError::Warning(_) => Self::new(error.to_string()),
            });
        }
        // An I/O error shows the error that it holds as its own.
        error
            .downcast_ref::<io::Error>()
            .and_then(io::Error::get_ref)
            .map(|cause| Self::of(cause))
    }

    fn config(error: &ConfigError) -> Self {
        let mut link = Self::new(error.without_paths());
        link.hidden = match error {
            ConfigError::Io { layer, path, .. } | ConfigError::Parse { layer, path, .. } => {
                Some(Hidden {
                    path: path.clone(),
                    layer: Some(*layer),
                })
            }
            ConfigError::Invalid { at, .. } => at.as_ref().and_then(file),
            ConfigError::InvalidOverride { .. } | ConfigError::InvalidKey { .. } => None,
        };
        link
    }

    fn server(error: &InvalidServer) -> Self {
        let whole = error.to_string();
        match &error.at {
            Some(DeclaredAt::Settings(at)) => Self::placed(&whole, Some(at)),
            Some(at @ DeclaredAt::Manifest(path)) => {
                Self::new(whole.replace(&at.to_string(), &name(path))).hiding(path)
            }
            None => Self::new(whole),
        }
    }

    fn roles(error: &RolesConfigError) -> Self {
        match error {
            RolesConfigError::Config(error) => Self::config(error),
            RolesConfigError::UnknownFallback { .. }
            | RolesConfigError::FallbackCycle { .. }
            | RolesConfigError::LooserDataPolicy { .. } => {
                Self::placed(&error.to_string(), error.location())
            }
        }
    }

    fn role(error: &RoleError) -> Self {
        match error {
            RoleError::Config(error) => Self::config(error),
            RoleError::Definitions(error) => Self::roles(error),
            RoleError::Settings(error) => Self::session_settings(error),
            RoleError::Catalog(_)
            | RoleError::Defaults(_)
            | RoleError::Resolve(_)
            | RoleError::Parameter { .. } => Self::new(error.to_string()),
        }
    }

    fn session_settings(error: &SettingsError) -> Self {
        match error {
            SettingsError::Config(error) => Self::config(error),
            SettingsError::Roles(error) => Self::roles(error),
            // TOML's error shows the line at fault.
            SettingsError::DecodeLayer(_) => {
                Self::new("the recorded configuration could not be decoded").ending()
            }
            SettingsError::EncodeLayer(_) => {
                Self::new("the configuration could not be recorded").ending()
            }
            SettingsError::Session(_)
            | SettingsError::Store(_)
            | SettingsError::Decode { .. }
            | SettingsError::InvalidCacheTtl
            | SettingsError::InvalidCheck
            | SettingsError::UnsupportedControl
            | SettingsError::MissingLoop => Self::new(error.to_string()),
        }
    }

    fn decisions(error: &ConsultationError) -> Self {
        match error {
            ConsultationError::Settings(error) => Self::config(error),
            ConsultationError::Roles(error) => Self::roles(error),
            ConsultationError::Object(error) => Self::session_settings(error),
            ConsultationError::Configuration(_)
            | ConsultationError::ApprovalPolicy(_)
            | ConsultationError::NoContext
            | ConsultationError::UnknownInvocation
            | ConsultationError::AlreadyRequested
            | ConsultationError::WrongSession
            | ConsultationError::Data(_)
            | ConsultationError::Evaluation(_)
            | ConsultationError::Session(_) => Self::new(error.to_string()),
        }
    }

    fn language_servers(error: &RegistryError) -> Self {
        match error {
            RegistryError::Config(error) => Self::config(error),
            RegistryError::Invalid(_) => Self::new("invalid language server definition"),
            RegistryError::Missing(path) => {
                Self::new(format!("language server {} not found", name(path))).hiding(path)
            }
        }
    }

    /// A pattern of a rule is a value and can be a path.
    fn rule(error: &MatcherError) -> Self {
        match error {
            MatcherError::InvalidGlob { layer, index, .. } => Self::new(format!(
                "rule {index} of the {layer} rules has an invalid glob"
            ))
            .ending(),
            MatcherError::NotAbsolute { layer, index, .. } => Self::new(format!(
                "rule {index} of the {layer} rules has an absolute path pattern that is not absolute"
            )),
            MatcherError::RelativeBase { anchor, path } => {
                Self::new(format!("the {anchor} directory is not absolute")).hiding(path)
            }
            MatcherError::InvalidMcpDescription { .. }
            | MatcherError::UntrustedAllow { .. }
            | MatcherError::InvalidDomain { .. }
            | MatcherError::MissingBase { .. }
            | MatcherError::FailedExample { .. } => Self::new(error.to_string()),
        }
    }

    fn directory(error: &DiscoverError) -> Self {
        match error {
            DiscoverError::Resolve { path, .. } => {
                Self::new("cannot resolve a directory of the project").hiding(path)
            }
            DiscoverError::GitLookup { dir, .. } => {
                Self::new("cannot tell whether a directory is the root of a Git repository")
                    .hiding(dir)
            }
        }
    }

    /// The setup opens an environment only for the working directory.
    fn environment(error: &EnvError) -> Self {
        let text = "cannot use the working directory";
        match error {
            EnvError::InvalidPath { path, .. }
            | EnvError::OutsideRoots { path }
            | EnvError::EscapesRoots { path, .. }
            | EnvError::NotFound { path }
            | EnvError::IsADirectory { path }
            | EnvError::NotADirectory { path }
            | EnvError::PermissionDenied { path }
            | EnvError::Io { path, .. } => Self::new(text).hiding(path),
            EnvError::Process(error) => Self::process(error),
            EnvError::Unsupported { .. } | EnvError::Backend(_) => Self::new(error.to_string()),
        }
    }

    fn process(error: &ProcessError) -> Self {
        match error {
            ProcessError::Spawn { program, .. } => {
                let program = Path::new(program);
                Self::new(format!("failed to start {}", name(program))).hiding(program)
            }
            ProcessError::Wait(_) | ProcessError::Capture(_) => Self::new(error.to_string()),
        }
    }
}

/// The file that `at` names.
fn file(at: &Source) -> Option<Hidden> {
    match &at.origin {
        Origin::File { path, .. } => Some(Hidden {
            path: path.clone(),
            layer: Some(at.layer),
        }),
        Origin::Builtin | Origin::Env { .. } | Origin::Flag { .. } => None,
    }
}

/// `text` without the address that `reqwest` adds to the message of a failed
/// request. The address is a value of the configuration.
fn without_url(text: &str) -> String {
    let mut parts = text.split(" for url (");
    let mut shown = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        shown.push_str(part.split_once(')').map_or("", |(_, rest)| rest));
    }
    shown
}

/// The name of a file or program without its directory.
fn name(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    Escaped::line(name).to_string()
}

#[cfg(test)]
mod tests;
