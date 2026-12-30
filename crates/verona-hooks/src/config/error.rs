//! Why the declared hooks could not be loaded (#790).
//!
//! No message or cause shows a command, its arguments or other text of a
//! settings file, apart from the name of a `[hooks]` handler. A parser's own
//! message can quote the file, so it is left out.

use std::{io, path::PathBuf, time::TryFromFloatSecsError};

use verona_config::{layer::Source, load::ConfigError};
use verona_types::{ByteSize, escape::Escaped};

use crate::{HandlerName, JsonError, RegisterError, SetupError, command::CommandEvent};

/// Why [`load`](super::load) could not build a registry.
#[derive(Debug, thiserror::Error)]
pub enum HookSettingsError {
    /// The configuration layers or the `[hooks]` section are invalid. The
    /// error names the key, where it is set and what was expected there.
    #[error(transparent)]
    Config(Box<ConfigError>),
    /// A handler that the `[hooks]` section declares cannot be registered.
    #[error(
        "{}key `hooks.handlers`: cannot register handler `{}`",
        at.as_ref().map_or_default(|at| format!("{at}: ")),
        Escaped::line(name)
    )]
    Handler {
        /// The handler's name.
        name: HandlerName,
        /// Where the list of handlers is set, without a `-c` argument's text.
        at: Option<Source>,
        /// What is wrong with the handler.
        source: HookEntryError,
    },
    /// A Claude settings file could not be read or used safely.
    #[error("cannot import {layer} Claude hooks from {}", Escaped::line(path.display()))]
    Claude {
        /// The settings layer of the file: `user`, `project` or `local`.
        layer: &'static str,
        /// The file.
        path: PathBuf,
        /// What is wrong with the file.
        source: ClaudeSettingsError,
    },
}

impl From<ConfigError> for HookSettingsError {
    fn from(error: ConfigError) -> Self {
        Self::Config(Box::new(error))
    }
}

/// Why a Claude settings file could not be imported. An index starts at 0, as
/// in the names of the imported handlers.
#[derive(Debug, thiserror::Error)]
pub enum ClaudeSettingsError {
    /// The file exists but could not be opened.
    #[error("cannot open settings")]
    Open(#[source] io::Error),
    /// The file could not be read, for example because it is a directory.
    #[error("cannot read settings")]
    Read(#[source] io::Error),
    /// The file is too large to be a settings file.
    #[error("settings exceed {limit}")]
    TooLarge {
        /// The most that Verona reads.
        limit: ByteSize,
    },
    /// The file is not JSON, or a value that every settings file may have is
    /// of the wrong type.
    #[error("invalid settings JSON")]
    Json(#[source] JsonError),
    /// An event's value is not a list.
    #[error("`hooks.{event:?}`: expected an array of groups")]
    Groups {
        /// The event's key.
        event: CommandEvent,
    },
    /// A group is not one that Verona knows, so it could have a condition
    /// that Verona would ignore.
    #[error(
        "`hooks.{event:?}[{group}]`: expected a `hooks` array, an optional `matcher` string and no other field"
    )]
    Group {
        /// The event's key.
        event: CommandEvent,
        /// The group's index in the event's list.
        group: usize,
    },
    /// A hook cannot be registered.
    #[error("invalid hook at `hooks.{event:?}[{group}].hooks[{hook}]`")]
    Hook {
        /// The event's key.
        event: CommandEvent,
        /// The group's index in the event's list.
        group: usize,
        /// The hook's index in the group.
        hook: usize,
        /// What is wrong with the hook.
        source: HookEntryError,
    },
}

/// Why one declared hook cannot be registered. The later variants, from
/// [`Self::NoType`] on, are for hooks in Claude settings only.
#[derive(Debug, thiserror::Error)]
pub enum HookEntryError {
    /// A command handler subscribes to a scope event.
    #[error("scope events have no command protocol")]
    ScopeEvent,
    /// `failure_policy` is set at a point where nothing can be withheld.
    #[error("failure_policy only applies to before_tool")]
    FailurePolicy,
    /// The command is blank, or it or an argument holds a null character.
    #[error("invalid hook command or arguments")]
    Command,
    /// The handler refuses its settings.
    #[error(transparent)]
    Setup(#[from] SetupError),
    /// The registry refuses the handler.
    #[error(transparent)]
    Register(#[from] RegisterError),
    /// The hook has no `type`.
    #[error("missing hook type")]
    NoType,
    /// The hook has no `command`, a field of the wrong type or one that
    /// Verona does not support.
    #[error("invalid command or unsupported condition or option")]
    Fields,
    /// The group's `matcher` is not a regular expression that Verona accepts.
    #[error("invalid hook matcher")]
    Matcher,
    /// The hook asks to run in the background.
    #[error("background command hooks are unsupported")]
    Background,
    /// `${CLAUDE_PROJECT_DIR}` cannot stand for the working directory.
    #[error("working directory is not UTF-8")]
    DirectoryNotUtf8,
    /// The hook asks for a shell other than Bash.
    #[error("unsupported command shell")]
    Shell,
    /// `timeout` is not a length of time.
    #[error("invalid timeout")]
    Timeout(#[from] TryFromFloatSecsError),
    /// `onFailure` asks to block at a point where nothing can be withheld.
    #[error("onFailure block requires a PreToolUse hook")]
    OnFailure,
}
