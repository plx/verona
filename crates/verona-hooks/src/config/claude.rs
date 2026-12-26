//! Command hook groups from the Claude Code settings layout (#284).
//! See <https://code.claude.com/docs/en/hooks>.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{ErrorKind, Read},
    path::Path,
    sync::Arc,
    time::Duration,
};

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use verona_types::{ByteSize, ConfigRoot};

use super::{ClaudeSettingsError, HookEntryError, HookSettingsError};
use crate::{
    Event, FailurePolicy, HandlerName, RegisterError, Registry,
    command::{CommandEvent, CommandHook},
};

const MAX_FILE_BYTES: ByteSize = ByteSize::from_mib(1);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Settings {
    disable_all_hooks: Option<bool>,
    #[serde(default)]
    hooks: BTreeMap<String, Value>,
}

fn read(file: &Path) -> Result<Option<Settings>, ClaudeSettingsError> {
    let file = match File::open(file) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(ClaudeSettingsError::Open(error)),
    };
    let mut bytes = Vec::new();
    let size = file
        .take(MAX_FILE_BYTES.get() + 1)
        .read_to_end(&mut bytes)
        .map_err(ClaudeSettingsError::Read)?;
    if ByteSize::from_len(size) > MAX_FILE_BYTES {
        return Err(ClaudeSettingsError::TooLarge {
            limit: MAX_FILE_BYTES,
        });
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| ClaudeSettingsError::Json((&error).into()))
}

pub(super) fn import(
    registry: &mut Registry,
    cwd: &Path,
    home: Option<&Path>,
    trusted: Option<&ConfigRoot>,
) -> Result<(), HookSettingsError> {
    let mut enabled = true;
    let mut sources = Vec::new();
    for (layer, file) in [
        ("user", home.map(|dir| dir.join("settings.json"))),
        (
            "project",
            trusted.map(|root| root.as_path().join(".claude/settings.json")),
        ),
        (
            "local",
            trusted.map(|root| root.as_path().join(".claude/settings.local.json")),
        ),
    ] {
        if let Some(path) = file {
            let settings = match read(&path) {
                Ok(Some(settings)) => settings,
                Ok(None) => continue,
                Err(source) => {
                    return Err(HookSettingsError::Claude {
                        layer,
                        path,
                        source,
                    });
                }
            };
            if let Some(disabled) = settings.disable_all_hooks {
                enabled = !disabled;
            }
            sources.push((layer, path, settings));
        }
    }
    if enabled {
        let mut identities = BTreeMap::new();
        for (layer, path, settings) in sources {
            settings
                .register(registry, layer, cwd, &mut identities)
                .map_err(|source| HookSettingsError::Claude {
                    layer,
                    path,
                    source,
                })?;
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    #[serde(default)]
    matcher: String,
    hooks: Vec<Value>,
}

impl Settings {
    fn register(
        self,
        registry: &mut Registry,
        layer: &str,
        cwd: &Path,
        identities: &mut BTreeMap<String, usize>,
    ) -> Result<(), ClaudeSettingsError> {
        for (key, groups) in self.hooks {
            let Ok(event) = CommandEvent::deserialize(Value::String(key.clone())) else {
                // Non-overlapping Claude events have no Verona equivalent.
                continue;
            };
            let Value::Array(groups) = groups else {
                return Err(ClaudeSettingsError::Groups { event });
            };
            for (i, group) in groups.into_iter().enumerate() {
                #[expect(
                    clippy::map_err_ignore,
                    reason = "the parser's message can quote the group"
                )]
                let group: Group = serde_json::from_value(group)
                    .map_err(|_| ClaudeSettingsError::Group { event, group: i })?;
                for (j, hook) in group.hooks.into_iter().enumerate() {
                    let imported = (|| {
                        let kind = hook
                            .get("type")
                            .and_then(Value::as_str)
                            .ok_or(HookEntryError::NoType)?;
                        if kind != "command" {
                            return Ok(());
                        }
                        // A duplicate in another settings layer can have a
                        // different matcher. Select the first matching entry
                        // for each command when the event is actually delivered.
                        let next = identities.len();
                        let identity = *identities.entry(hook.to_string()).or_insert(next);
                        let filter = Selector::new(event, &group.matcher, identity)?;
                        #[expect(
                            clippy::map_err_ignore,
                            reason = "the parser's message can quote the hook"
                        )]
                        let command: CommandSettings =
                            serde_json::from_value(hook).map_err(|_| HookEntryError::Fields)?;
                        let name = HandlerName::new(format!("claude.{layer}.{key}.{i}.{j}"))
                            .map_err(RegisterError::from)?;
                        registry.register_when(
                            event.point(),
                            name,
                            Arc::new(command.build(cwd, event)?),
                            Some(filter),
                        )?;
                        Ok(())
                    })();
                    imported.map_err(|source| ClaudeSettingsError::Hook {
                        event,
                        group: i,
                        hook: j,
                        source,
                    })?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CommandSettings {
    #[serde(rename = "type")]
    _kind: String,
    command: String,
    args: Option<Vec<String>>,
    timeout: Option<f64>,
    on_failure: Option<FailurePolicy>,
    shell: Option<String>,
    #[serde(default, rename = "async")]
    asynchronous: bool,
    #[serde(default)]
    async_rewake: bool,
    #[serde(rename = "statusMessage")]
    _status: Option<String>,
    // Claude ignores this option in settings files.
    #[serde(rename = "once")]
    _once: Option<bool>,
}

impl CommandSettings {
    fn build(mut self, cwd: &Path, event: CommandEvent) -> Result<CommandHook, HookEntryError> {
        if self.asynchronous || self.async_rewake {
            return Err(HookEntryError::Background);
        }
        let dir = cwd.to_str().ok_or(HookEntryError::DirectoryNotUtf8)?;
        if let Some(args) = &mut self.args {
            for argument in std::iter::once(&mut self.command).chain(args) {
                *argument = argument.replace("${CLAUDE_PROJECT_DIR}", dir);
            }
        } else if self.shell.as_deref().is_some_and(|shell| shell != "bash") {
            return Err(HookEntryError::Shell);
        }
        let seconds = self.timeout.unwrap_or(match event {
            CommandEvent::SessionEnd => 1.5,
            CommandEvent::UserPromptSubmit => 30.0,
            _ => 600.0,
        });
        let timeout = Duration::try_from_secs_f64(seconds)?;
        let spec =
            super::spec(self.command, self.args, cwd, timeout)?.env("CLAUDE_PROJECT_DIR", cwd);
        let hook = CommandHook::new(spec)?;
        if event == CommandEvent::PreToolUse {
            Ok(hook.with_failure_policy(self.on_failure.unwrap_or(FailurePolicy::Continue)))
        } else if self.on_failure == Some(FailurePolicy::Block) {
            Err(HookEntryError::OnFailure)
        } else {
            Ok(hook)
        }
    }
}

#[derive(Clone)]
pub(crate) struct Selector {
    event: CommandEvent,
    matcher: Matcher,
    identity: usize,
}

#[derive(Clone)]
enum Matcher {
    All,
    Exact(Vec<String>),
    Pattern(Regex),
}

impl Selector {
    pub(super) fn new(
        event: CommandEvent,
        matcher: &str,
        identity: usize,
    ) -> Result<Self, HookEntryError> {
        let matcher = if matches!(event, CommandEvent::Stop | CommandEvent::UserPromptSubmit)
            || matches!(matcher, "" | "*")
        {
            Matcher::All
        } else if matcher
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_- ,|".contains(&b))
        {
            Matcher::Exact(
                matcher
                    .split([',', '|'])
                    .map(|s| s.trim().to_owned())
                    .collect(),
            )
        } else {
            #[expect(
                clippy::map_err_ignore,
                reason = "the error's message quotes the pattern"
            )]
            let pattern = Regex::new(matcher).map_err(|_| HookEntryError::Matcher)?;
            Matcher::Pattern(pattern)
        };
        Ok(Self {
            event,
            matcher,
            identity,
        })
    }

    pub(crate) fn select(&self, event: &Event, selected: &mut BTreeSet<usize>) -> bool {
        self.matches(event) && selected.insert(self.identity)
    }

    pub(super) fn matches(&self, event: &Event) -> bool {
        if CommandEvent::from_event(event) != Some(self.event) {
            return false;
        }
        let value = match event {
            Event::BeforeTool { call, .. } | Event::AfterTool { call, .. } => call.name.as_str(),
            Event::SessionStart => "startup",
            Event::SessionEnd => "other",
            _ => return true,
        };
        match &self.matcher {
            Matcher::All => true,
            Matcher::Exact(names) => names.iter().any(|name| name == value),
            Matcher::Pattern(regex) => regex.is_match(value),
        }
    }
}
