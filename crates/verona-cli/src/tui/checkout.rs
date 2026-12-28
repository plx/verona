//! Read-only checkout settings, provenance and offline diagnostics (#1640).
//!
//! Only the blocking reader sees configuration, paths and validator errors.
//! It sends the panel a bounded projection, independent of any recorded run.

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use ratatui::layout::{Constraint, Layout, Rect};
use tokio::task::JoinSet;
use verona_config::{
    layer::{KeyPath, Origin, Source},
    load::{Config, ConfigError, WarningKind},
    paths::StorageLayout,
    schema::{BUDGETS, DECISION, INSTRUCTIONS, LSP, SectionScope, SectionSpec},
};
use verona_core::budgets::Limits;
use verona_lsp::registry::Registry;
use verona_types::AbsolutePath;

use super::{Action, Browser, Completion, Id, Item, Node, Role, Row, Ui, safe};
use crate::settings::{
    self,
    offline::{SETTINGS, Setting, Views, at_fault},
};

const MAX_ROWS: usize = 4096;

fn fits(key: &KeyPath) -> bool {
    key.segments().iter().map(String::len).sum::<usize>() <= 1024 && key.to_string().len() <= 1024
}

enum View {
    New,
    Loading,
    Settings,
    Diagnostics,
    Linked(Box<Browser>),
}

pub(super) struct Checkout {
    view: View,
    heading: String,
    settings: Browser,
    diagnostics: Browser,
    shortcut: String,
}

impl Checkout {
    pub(super) fn new() -> Self {
        Self {
            view: View::New,
            heading: "Reading checkout…".into(),
            settings: Browser::new(Vec::new(), ""),
            diagnostics: Browser::new(Vec::new(), ""),
            shortcut: String::new(),
        }
    }

    /// One immutable snapshot per project. Switching tabs while it loads
    /// neither issues another read nor changes which answer we accept.
    pub(super) fn open(&mut self, cwd: &AbsolutePath, jobs: &mut JoinSet<Result<Completion>>) {
        if !matches!(self.view, View::New) {
            return;
        }
        self.view = View::Loading;
        let cwd = cwd.clone();
        jobs.spawn_blocking(move || {
            let panel = match Self::read(&cwd) {
                Ok(panel) => panel,
                // Loader errors may quote values. Keep this failure local
                // and project only the layer and position, never the text.
                Err(error) => Self::failed(&error),
            };
            Ok(Completion::Checkout(cwd, Box::new(panel)))
        });
    }

    pub(super) fn complete(&mut self, mut panel: Self) {
        if matches!(self.view, View::Loading) {
            // A filter can start before the project opens. Keep its text,
            // focus and Esc target even if the reader returns an error row.
            panel.settings.inherit_filter(&self.settings);
            *self = panel;
        }
    }

    fn read(cwd: &AbsolutePath) -> Result<Self> {
        let layout = StorageLayout::from_env()?;
        let (config, host) = settings::load(cwd, &layout, &[])?;
        let views = Views {
            config: &config,
            host: &host,
            layout: &layout,
            cwd,
        };
        let mut findings = Findings::default();
        for setting in SETTINGS {
            if let Err(error) = (setting.read)(&views) {
                findings.failed(setting, &error);
            }
        }
        Self::project(&config, &host, findings)
    }

    fn failed(error: &anyhow::Error) -> Self {
        let reason = match error.downcast_ref::<ConfigError>() {
            Some(ConfigError::Parse {
                layer, location, ..
            }) => {
                format!("Invalid TOML · {layer} {location}")
            }
            Some(ConfigError::Io { layer, .. }) => format!("Cannot read the {layer} file."),
            _ => "Could not load configuration or trust.".into(),
        };
        let row = Row::new(
            Item::CheckoutError,
            "Checkout unavailable",
            [
                reason.as_str(),
                "Run verona config validate for details.",
                "Other tabs remain available.",
            ],
        );
        let mut panel = Self::new();
        panel.heading = "Checkout unavailable".into();
        panel.view = View::Settings;
        panel.settings = Browser::new(vec![row], "");
        panel
    }

    fn project(config: &Config, host: &Config, mut findings: Findings) -> Result<Self> {
        for warning in config.warnings() {
            let (key, reason) = match &warning.kind {
                WarningKind::HostOnlySection { section } => (
                    Some(section.path()),
                    "Host-only section ignored in this file.",
                ),
                WarningKind::UnknownKey { key } => (Some(key.clone()), "Unknown key."),
                WarningKind::IgnoredEnvVar { .. } => (None, "Ignored environment setting."),
            };
            findings.add(key, Some(&warning.source), reason);
        }

        // Replacing a table can remove a leaf from the merge even when
        // its owner ignores the replacement. Keep those keys linkable too.
        let execution = config.execution_settings()?;
        let values = display_values(config, host, &execution);
        let mut keys: BTreeSet<_> = config
            .schema()
            .sections()
            .iter()
            .map(SectionSpec::path)
            .chain(values.keys().cloned())
            .collect();
        // Keep registered sections even in a very large, untrusted file.
        for (key, _) in config.provenance_under(&KeyPath::root()) {
            if keys.contains(key) {
                continue;
            }
            if keys.len() >= MAX_ROWS || !fits(key) {
                findings.add(None, None, "Some keys exceed the display limits.");
                continue;
            }
            keys.insert(key.clone());
        }
        let diagnostics = findings.rows(config, &mut keys);
        let rows = keys
            .into_iter()
            .map(|key| setting_row(config, &values, key))
            .collect();
        let trust = if config.workspace_trusted() {
            "Trusted"
        } else {
            "Untrusted"
        };
        let profile = config.selected_profile().unwrap_or("none");
        Ok(Self {
            view: View::Settings,
            heading: safe(&format!(" {trust} · Profile {profile}")),
            settings: Browser::new(rows, "No settings"),
            shortcut: format!(" d Diagnostics · {}", diagnostics.len()),
            diagnostics: Browser::new(diagnostics, "No diagnostics"),
        })
    }

    pub(super) fn browser(&self) -> &Browser {
        match &self.view {
            View::Diagnostics => &self.diagnostics,
            View::Linked(linked) => linked,
            _ => &self.settings,
        }
    }

    pub(super) fn browser_mut(&mut self) -> &mut Browser {
        match &mut self.view {
            View::Diagnostics => &mut self.diagnostics,
            View::Linked(linked) => linked,
            _ => &mut self.settings,
        }
    }

    pub(super) fn diagnostics(&mut self) {
        self.view = View::Diagnostics;
    }

    pub(super) fn can_go_back(&self) -> bool {
        matches!(self.view, View::Diagnostics | View::Linked(_))
    }

    pub(super) fn back(&mut self) {
        self.view = View::Settings;
    }

    pub(super) fn follow(&mut self, key: &KeyPath) {
        // Keep both browsers untouched, including any conflicting filter,
        // highlight, scroll anchor and viewport in the settings list.
        if let Some(row) = self.settings.row(&Item::Setting(key.clone())) {
            let mut linked = Browser::new(vec![row.clone()], "");
            linked.act(&Id::Detail, Action::Focus);
            self.view = View::Linked(Box::new(linked));
        }
    }

    pub(super) fn link_button(&self, ui: &mut Ui<'_, '_>, area: Rect) -> bool {
        let Some(Item::Diagnostic(Some(key))) = self.browser().selected().map(|row| &row.id) else {
            return false;
        };
        let [open, hint] =
            Layout::horizontal([Constraint::Length(21), Constraint::Fill(1)]).areas(area);
        ui.button(
            Id::Window,
            Id::OpenSetting(key.clone()),
            " Enter Open setting",
            open,
            false,
        );
        ui.text(hint, "  ↑↓ Move   Tab Focus   / Filter", ui.palette.bar);
        true
    }

    pub(super) fn draw(&mut self, ui: &mut Ui<'_, '_>, area: Rect) {
        let [bar, body] =
            Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
        let [heading, button] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(24)]).areas(bar);
        ui.text(heading, &self.heading, ui.palette.accent);
        ui.tree.add(
            Id::Window,
            Node::new(Id::CheckoutInfo, Role::Status, &self.heading, heading),
        );
        if self.can_go_back() {
            ui.button(
                Id::Window,
                Id::CheckoutBack,
                " Esc Back to settings",
                button,
                false,
            );
        } else if !self.shortcut.is_empty() {
            ui.button(Id::Window, Id::Diagnostics, &self.shortcut, button, false);
        }
        let title = match self.view {
            View::Diagnostics => "Diagnostics",
            View::Linked(_) => "Linked setting",
            _ => "Settings",
        };
        self.browser_mut().draw(ui, body, title);
    }
}

/// Group issues by destination. Only static explanations and source locations
/// enter the rows, never a validator's message, a file path or a flag value.
#[derive(Default)]
struct Findings(BTreeMap<Option<KeyPath>, Vec<String>>);

impl Findings {
    fn failed(&mut self, setting: &Setting, error: &anyhow::Error) {
        let (key, at) = match at_fault(error) {
            Some((key, at)) => (Some(key), at),
            None => match setting.sections {
                [section] => (Some(section.path()), None),
                _ => (None, None),
            },
        };
        let reason = setting
            .doctor
            .as_ref()
            .map_or("Run verona config validate for details.", |failure| {
                failure.fix
            });
        self.add(key, at.as_ref(), &format!("Validation failed. {reason}"));
    }

    fn add(&mut self, key: Option<KeyPath>, at: Option<&Source>, reason: &str) {
        let message = at.map_or_else(|| reason.into(), |s| format!("{} · {reason}", location(s)));
        let issues = self.0.entry(key).or_default();
        if !issues.contains(&message) {
            issues.push(message);
        }
    }

    fn rows(self, config: &Config, keys: &mut BTreeSet<KeyPath>) -> Vec<Row> {
        let mut groups = BTreeMap::<_, Vec<String>>::new();
        for (key, messages) in self.0 {
            // A validator can mention a missing field or an array element.
            // Never turn one into a fake key or publish unverified text.
            let target = key.filter(|k| {
                keys.contains(k) || (keys.len() < MAX_ROWS && fits(k) && config.get(k).is_some())
            });
            if let Some(key) = &target {
                keys.insert(key.clone());
            }
            groups.entry(target).or_default().extend(messages);
        }
        groups
            .into_iter()
            .map(|(key, mut messages)| {
                let name = key
                    .as_ref()
                    .map_or_else(|| "Other diagnostics".into(), ToString::to_string);
                if key.is_some() {
                    messages.insert(0, "Enter opens this setting.".into());
                }
                Row::new(Item::Diagnostic(key), &name, messages)
            })
            .collect()
    }
}

fn location(source: &Source) -> String {
    match &source.origin {
        Origin::File {
            location: Some(at), ..
        } => format!("{} {at}", source.layer),
        _ => source.layer.to_string(),
    }
}

fn setting_row(config: &Config, values: &BTreeMap<KeyPath, [String; 2]>, key: KeyPath) -> Row {
    let spec = key
        .segments()
        .first()
        .and_then(|name| config.schema().section(name));
    let section = spec.is_some_and(|s| key == s.path());
    let label = if section {
        format!("[{key}]")
    } else {
        key.to_string()
    };
    let mut detail = Vec::new();
    if section && let Some(spec) = spec {
        detail.push(spec.summary.to_owned());
        // Count supplied keys even if their rows exceeded a display limit.
        // An owner's key can survive without a corresponding merged leaf.
        let leaves = config
            .provenance_under(&key)
            .filter(|(leaf, _)| *leaf != &key)
            .count();
        let extra = values
            .keys()
            .filter(|path| path.starts_with(&key) && config.provenance(path).is_none())
            .count();
        let count = leaves + extra;
        if count > 0 {
            detail.push(format!("Keys       {count}"));
        } else if config.get(&key).is_none() {
            detail.push("No settings supplied".into());
        }
    }
    if let Some(lines) = values.get(&key) {
        detail.extend_from_slice(lines);
    } else if let Some(sources) = config.provenance(&key) {
        // The loader requires a table for every registered section.
        // Only an empty table has provenance on the section itself.
        let value = if section { "empty table" } else { "redacted" };
        detail.push(format!(
            "Merged     {value} · {}",
            location(&sources.effective)
        ));
        detail.push("Applied    unknown".into());
    }
    // The readers in settings::offline take decision points, shadow
    // settings and backend configuration from the host. The rules reader
    // also accepts project settings.
    let host_decision = matches!(key.segments(), [section, setting, ..]
        if section == DECISION.name
            && matches!(setting.as_str(), "points" | "shadow" | "local" | "subq" | "jev"));
    // A malformed table at a host-only key does not give its children
    // the broader section's authority. A quoted dot stays in its segment.
    let scope = if key.starts_with(&LSP.key(["tools"]))
        || key.starts_with(&INSTRUCTIONS.key(["external_imports"]))
        || host_decision
    {
        Some(SectionScope::HostOnly)
    } else {
        spec.map(|s| s.scope)
    };
    let authority = match scope {
        Some(SectionScope::HostOnly) => "Host only",
        Some(SectionScope::Trusted) => "Host + trusted checkout",
        Some(SectionScope::Any) => "Per-key rules",
        None => "Unknown",
    };
    detail.push(format!("Authority  {authority}"));
    if let Some(sources) = config.provenance(&key) {
        if !SectionScope::HostOnly.admits(sources.effective.layer) {
            match scope {
                Some(SectionScope::HostOnly) => {
                    detail.push("Project and local cannot set it.".into());
                }
                Some(SectionScope::Trusted) if !config.workspace_trusted() => {
                    detail.push("Checkout ignored until trusted.".into());
                }
                _ => {}
            }
        }
        if !sources.overridden.is_empty() {
            detail.push("Earlier sources · low to high".into());
            detail.extend(sources.overridden.iter().map(location));
        }
    }
    detail.push(format!(
        "Owner      {}",
        spec.map_or("Unregistered", |s| s.owner)
    ));
    if !section && let Some(value) = config.get(&key) {
        detail.push(format!("Type       {}", value.type_str()));
    }
    Row::new(Item::Setting(key), &label, detail)
}

/// A checkout may replace an ancestor with a scalar or the setting itself
/// with a table. Only name a source that is still present in the merge.
fn masked_by(config: &Config, key: &KeyPath) -> String {
    for end in 1..key.segments().len() {
        let parent = KeyPath::new(&key.segments()[..end]);
        if let Some(sources) = config.provenance(&parent) {
            return format!("masked by {}", location(&sources.effective));
        }
    }
    if config.get(key).is_some()
        && let Some(source) = config.locate(key)
    {
        return format!("table · {}", location(&source));
    }
    "absent".into()
}

/// The entire value allow-list. The raw merge is useful only for the
/// expected scalar types. Applied values come from the owners' typed reads.
fn display_values(
    config: &Config,
    host: &Config,
    execution: &Config,
) -> BTreeMap<KeyPath, [String; 2]> {
    let mut values = BTreeMap::new();
    let mut add = |key: KeyPath,
                   owner: &Config,
                   scalar: fn(&toml::Value) -> Option<String>,
                   applied: Option<String>| {
        let source = owner.provenance(&key);
        let merged = if let Some(sources) = config.provenance(&key) {
            let value = config
                .get(&key)
                .and_then(scalar)
                .unwrap_or_else(|| "redacted".into());
            format!("{value} · {}", location(&sources.effective))
        } else if owner.get(&key).is_some() || config.get(&key).is_some() {
            // A nonempty table at a scalar path has no leaf provenance.
            // Preserve its validation target even under a replaced parent.
            masked_by(config, &key)
        } else {
            return;
        };
        let applied = applied.map_or_else(
            || "unknown".into(),
            |value| {
                let at = source.map_or_else(|| "default".into(), |p| location(&p.effective));
                format!("{value} · {at}")
            },
        );
        values.insert(
            key,
            [
                format!("Merged     {merged}"),
                format!("Applied    {applied}"),
            ],
        );
    };
    let integer = |value: &toml::Value| value.as_integer().map(|n| n.to_string());
    // The offline checks report failures. Never infer an applied value from
    // the raw merge when a typed read fails.
    let budget = host.section::<Limits>(&BUDGETS).ok().map(|limits| {
        limits
            .and_then(|l| l.session.tokens)
            .map_or_else(|| "unlimited".into(), |n| n.to_string())
    });
    add(BUDGETS.key(["session", "tokens"]), host, integer, budget);
    let registry = Registry::from_config(config).ok();
    add(
        LSP.key(["tools"]),
        host,
        |value| value.as_bool().map(|enabled| enabled.to_string()),
        registry.as_ref().map(|r| r.tools().to_string()),
    );
    add(
        LSP.key(["diagnostics", "limit"]),
        execution,
        integer,
        registry.as_ref().map(|r| r.diagnostics().limit.to_string()),
    );
    values
}
