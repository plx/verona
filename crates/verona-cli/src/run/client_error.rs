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
use verona_mcp::config::ServersError;
use verona_permissions::{claude::ImportError, matcher::MatcherError, paths::PathPolicyError};
use verona_roles::config::RolesConfigError;
use verona_skills::grants::SkillGrantsError;
use verona_store::layout::LayoutError;
use verona_telemetry::init::InitError;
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
        match error.downcast_ref::<RoleError>() {
            Some(RoleError::Config(error)) => return Some(Self::config(error)),
            Some(RoleError::Definitions(error)) => return Some(Self::roles(error)),
            Some(RoleError::Settings(error)) => return Some(Self::of(error)),
            _ => {}
        }
        match error.downcast_ref::<SettingsError>() {
            Some(SettingsError::Config(error)) => return Some(Self::config(error)),
            Some(SettingsError::Roles(error)) => return Some(Self::roles(error)),
            _ => {}
        }
        match error.downcast_ref::<ConsultationError>() {
            Some(ConsultationError::Settings(error)) => return Some(Self::config(error)),
            Some(ConsultationError::Roles(error)) => return Some(Self::roles(error)),
            _ => {}
        }
        match error.downcast_ref::<HookSettingsError>() {
            Some(HookSettingsError::Config(error)) => return Some(Self::config(error)),
            Some(error @ HookSettingsError::Handler { at, .. }) => {
                return Some(Self::placed(&error.to_string(), at.as_ref()));
            }
            _ => {}
        }
        match error.downcast_ref::<SkillGrantsError>()? {
            SkillGrantsError::Config(error) => Some(Self::config(error)),
            error @ SkillGrantsError::Rules { at, .. } => {
                Some(Self::placed(&error.to_string(), at.as_ref()))
            }
        }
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
            // Why the user's `models.json` is not valid. Only a value of the
            // wrong type is quoted as it is written. Another message names no
            // value, or a price that is out of range.
            let whole = error.to_string();
            let text = without_value(&whole);
            let known = text != "invalid value";
            return Some(Self::new(if known { text } else { whole }));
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
        if let Some(LayoutError::Io { path, .. }) = error.downcast_ref() {
            return Some(Self::new(error.to_string()).hiding(path));
        }
        if let Some(LoadError::Overrides { file, .. }) = error.downcast_ref() {
            return Some(Self::new(error.to_string()).hiding(file));
        }
        match error.downcast_ref::<ServersError>() {
            Some(ServersError::Settings(error)) => return Some(Self::config(error)),
            Some(ServersError::Manifest { path, .. }) => {
                return Some(
                    Self::new(format!("reading MCP manifest {}", name(path))).hiding(path),
                );
            }
            _ => {}
        }
        match error.downcast_ref::<ManagerError>() {
            Some(ManagerError::Registry(error)) => return Some(Self::language_servers(error)),
            Some(ManagerError::Io(error)) => return Some(Self::of(error)),
            Some(ManagerError::Unmanaged(path)) => {
                return Some(
                    Self::new("no managed language server for the directory").hiding(path),
                );
            }
            _ => {}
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
        match error.downcast_ref::<InitError>() {
            Some(InitError::OpenFile { path, .. }) => {
                return Some(Self::new("cannot open the log file").hiding(path));
            }
            Some(InitError::InvalidFilter { source_kind, .. }) => {
                return Some(
                    Self::new(format!("invalid log filter from {source_kind:?}")).ending(),
                );
            }
            _ => {}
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
        let DiscoverError::Resolve { path, .. } = error;
        Self::new("cannot resolve a directory of the project").hiding(path)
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
            _ => Self::new(error.to_string()),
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

/// The name of a file or program without its directory.
fn name(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    Escaped::line(name).to_string()
}

#[cfg(test)]
mod tests;
