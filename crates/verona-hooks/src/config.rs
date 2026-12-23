//! Load enabled hook subscriptions from the current host and checkout (#284).
//!
//! Discovery creates registrations without starting a process. Build a new
//! registry on each cold open, including when resuming a recorded session.

mod claude;

use std::{path::Path, sync::Arc, time::Duration};

use serde::{
    Deserialize, Deserializer,
    de::{Error as _, Unexpected},
};
use verona_config::{
    load::{Config, ConfigError},
    schema::HOOKS,
};
use verona_exec::process::CommandSpec;
use verona_types::{HttpEndpoint, Secs, endpoint::HookUrl};

use crate::{
    FailurePolicy, HandlerName, Point, Registry, VerifyUntilGreen, command::CommandHook,
    http::HttpHook,
};

pub(crate) use claude::Selector;

/// A configuration error. Diagnostics never include a command or its arguments.
#[derive(Debug, thiserror::Error)]
#[expect(clippy::error_impl_error, reason = "renamed by #790")]
pub enum Error {
    /// The configuration layers or the `[hooks]` section are invalid. The
    /// error names the key, where it is set and what was expected there.
    #[error(transparent)]
    Config(Box<ConfigError>),
    /// A handler that the `[hooks]` section declares cannot be registered.
    #[error("invalid hook settings: {0}")]
    Settings(&'static str),
    /// A Claude settings file could not be loaded or interpreted safely.
    #[error("cannot import {layer} Claude hooks: {reason}")]
    Claude {
        /// Which settings layer supplied the hook.
        layer: &'static str,
        /// A diagnostic without the contents of the file.
        reason: &'static str,
    },
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    max_continuations: Option<u32>,
    handlers: Vec<Definition>,
}

/// A handler's `timeout_secs`: at least 1 second, so a zero is refused when
/// the settings are read. The hook constructors still refuse a timeout too
/// long for the platform's clock.
type Timeout = Secs<1>;

// `Config::section` keeps what an error expected and drops the rejected value
// (#791). An error inside an internally tagged enum has no field path, so the
// key that it names is the whole list. Say which field is wrong.
fn handler_name<'de, D: Deserializer<'de>>(input: D) -> Result<HandlerName, D::Error> {
    HandlerName::deserialize(input).map_err(|_| {
        D::Error::invalid_value(
            Unexpected::Other("name"),
            &"`hooks.handlers.name` to be nonblank text",
        )
    })
}

fn handler_url<'de, D: Deserializer<'de>>(input: D) -> Result<HttpEndpoint<HookUrl>, D::Error> {
    HttpEndpoint::deserialize(input).map_err(|_| {
        D::Error::invalid_value(
            Unexpected::Other("URL"),
            &"`hooks.handlers.url` to be an HTTP or HTTPS URL without a user name, password or fragment",
        )
    })
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Definition {
    Command {
        #[serde(deserialize_with = "handler_name")]
        name: HandlerName,
        point: Point,
        command: String,
        args: Option<Vec<String>>,
        timeout_secs: Timeout,
        failure_policy: Option<FailurePolicy>,
    },
    Http {
        #[serde(deserialize_with = "handler_name")]
        name: HandlerName,
        point: Point,
        #[serde(deserialize_with = "handler_url")]
        url: HttpEndpoint<HookUrl>,
        timeout_secs: Timeout,
        failure_policy: Option<FailurePolicy>,
    },
    VerifyUntilGreen {
        #[serde(deserialize_with = "handler_name")]
        name: HandlerName,
        command: String,
        args: Option<Vec<String>>,
        timeout_secs: Timeout,
    },
}

impl Definition {
    fn register(self, registry: &mut Registry, cwd: &Path) -> Result<(), &'static str> {
        match self {
            Self::Command {
                name,
                point,
                command,
                args,
                timeout_secs,
                failure_policy,
            } => {
                if matches!(point, Point::ScopeEnter | Point::ScopeClose) {
                    return Err("scope events have no command protocol");
                }
                let spec = spec(command, args, cwd, timeout_secs.duration())?;
                let command =
                    CommandHook::new(spec)?.with_failure_policy(policy(point, failure_policy)?);
                registry.register_when(point, name, Arc::new(command), None)
            }
            Self::Http {
                name,
                point,
                url,
                timeout_secs,
                failure_policy,
            } => {
                let hook =
                    HttpHook::new(url, timeout_secs.duration(), policy(point, failure_policy)?)?;
                registry.register_when(point, name, Arc::new(hook), None)
            }
            Self::VerifyUntilGreen {
                name,
                command,
                args,
                timeout_secs,
            } => {
                let spec = spec(command, args, cwd, timeout_secs.duration())?;
                registry.register_when(
                    Point::Stop,
                    name,
                    Arc::new(VerifyUntilGreen::new(spec)?),
                    None,
                )
            }
        }
    }
}

fn policy(point: Point, configured: Option<FailurePolicy>) -> Result<FailurePolicy, &'static str> {
    if point != Point::BeforeTool && configured.is_some() {
        return Err("failure_policy only applies to before_tool");
    }
    Ok(configured.unwrap_or_default())
}

fn spec(
    command: String,
    args: Option<Vec<String>>,
    cwd: &Path,
    timeout: Duration,
) -> Result<CommandSpec, &'static str> {
    if command.trim().is_empty()
        || command.contains('\0')
        || args.iter().flatten().any(|arg| arg.contains('\0'))
    {
        return Err("invalid hook command or arguments");
    }
    let spec = match args {
        Some(args) => CommandSpec::program(command, args),
        None => CommandSpec::shell(command),
    };
    Ok(spec.cwd(cwd).timeout(timeout))
}

/// Resolve Verona handlers and optional Claude Code command hooks in order.
/// `root` must be the checkout for which the host decided trust. `claude_home`
/// is a host-owned settings directory, independent of project configuration.
/// With `claude` disabled, no Claude files are opened at any level.
///
/// # Errors
/// Rejects invalid enabled settings. Untrusted project layers are excluded
/// before interpreting any hook, even if they would disable a host handler.
pub fn load(
    config: &Config,
    cwd: &Path,
    root: &Path,
    claude: bool,
    claude_home: Option<&Path>,
) -> Result<Registry, Error> {
    let settings = config
        .execution_settings()
        .map_err(|error| Error::Config(Box::new(error)))?
        .section::<Settings>(&HOOKS)
        .map_err(|error| Error::Config(Box::new(error)))?
        .unwrap_or_default();
    let mut registry = Registry::default();
    if let Some(maximum) = settings.max_continuations {
        registry = registry.with_max_continuations(maximum);
    }
    for definition in settings.handlers {
        definition
            .register(&mut registry, cwd)
            .map_err(Error::Settings)?;
    }
    if claude {
        claude::import(
            &mut registry,
            cwd,
            claude_home,
            config.workspace_trusted().then_some(root),
        )?;
    }
    Ok(registry)
}

#[cfg(test)]
mod tests;
