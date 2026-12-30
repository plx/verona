//! Deciding allow, ask or deny for a tool call. Owned by #66 (Permission
//! rules, modes, and matcher).
//!
//! [`Matcher::new`] compiles a [`RuleSet`] once, and [`Matcher::decide`]
//! answers for each call with a [`Decision`] that names the effect, the rule
//! that settled it if any, and why.
//!
//! # Decision order
//!
//! [Conditional rules](crate::rule::Rule::when_untrusted) participate only
//! when the selected request contains untrusted evidence. They can ask or
//! deny. [Bind the observations](Matcher::with_observations) once per
//! request so every proposed call sees the same input.
//!
//! The first step that applies settles the call.
//!
//! 1. If the mode is [`PermissionMode::Bypass`] and the managed [`Ceiling`]
//!    disables it, [`PermissionMode::Default`] applies instead.
//! 2. A matching deny rule denies, in every mode.
//! 3. In [`PermissionMode::Plan`], a tool that is not read-only is denied.
//! 4. A matching ask rule or changed MCP description asks, in every mode.
//! 5. In [`PermissionMode::Bypass`], the call is allowed.
//! 6. A matching allow rule allows. When the ceiling sets
//!    [`Ceiling::managed_allow_only`], only managed allow rules count.
//! 7. In [`PermissionMode::AcceptEdits`], a tool that edits files is allowed
//!    when every path it touches is inside the workspace.
//! 8. With nothing else settled, a read-only tool is allowed and any other
//!    tool asks.
//!
//! So deny beats ask beats allow whatever layer each rule comes from, and a
//! narrow allow rule can never carve an exception out of a broader deny or
//! ask rule. When several rules with the winning effect match, the decision
//! cites the first in [`Layer`] order. For a shell chain, each member must
//! independently qualify for an allowance. Its explanation cites the rule
//! for the first member. A deny or ask rule can apply to any member.
//!
//! The matcher does no I/O. Paths are resolved against the workspace root
//! and normalized lexically, so `src/../.env` is `.env`. Following symlinks
//! and keeping calls inside the workspace boundary belong to
//! [`crate::paths`].
//!
//! # Example
//!
//! ```
//! use serde_json::json;
//! use verona_permissions::matcher::{Matcher, PathBases, ToolInfo};
//! use verona_types::PermissionMode;
//! use verona_permissions::rule::{ArgPattern, Effect, Layer, Rule, RuleSet, ToolSelector};
//!
//! let bash = ToolSelector::name("Bash");
//! let rules = RuleSet::new()
//!     .with(Layer::Project, Rule::allow(bash.clone()).with_arg(ArgPattern::command("git *")))
//!     .with(Layer::User, Rule::deny(bash).with_arg(ArgPattern::command("git push *")));
//! let matcher = Matcher::new(&rules, PathBases::new("/work/repo"))?;
//! let tool = ToolInfo::new("Bash").command_arg("command");
//!
//! let status = matcher.decide(&tool, &json!({ "command": "git status" }), PermissionMode::Default);
//! assert_eq!(status.effect, Effect::Allow);
//!
//! let push = matcher.decide(&tool, &json!({ "command": "git push origin main" }), PermissionMode::Default);
//! assert_eq!(push.effect, Effect::Deny);
//! assert_eq!(
//!     push.to_string(),
//!     r#"deny: matches `deny Bash(command "git push *")` from the user rules"#,
//! );
//! # Ok::<(), verona_permissions::matcher::MatcherError>(())
//! ```

use std::fmt;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_syntax::shell::{self, CommandLine, SimpleCommand};
use verona_types::{McpDescriptionId, NormalizedPath, ToolName, escape::Escaped};

use crate::provenance::Observations;
use crate::rule::{
    ArgPattern, Ceiling, Effect, Layer, PathAnchor, PathPattern, Rule, RuleSet, ToolSelector,
};
use verona_types::PermissionMode;

/// What the permission engine needs to know about a tool.
///
/// This is the permission view of a tool's metadata. The engine fills it in
/// from the tool registry, so rules can talk about "the paths this call
/// touches" or "this call's command line" without naming each tool's
/// argument fields.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolInfo {
    /// The tool's full name, including any namespace.
    pub name: String,
    /// The tool only reads. It changes no files and no other state.
    pub read_only: bool,
    /// The tool's effect is editing files at the paths it names, which is
    /// what [`PermissionMode::AcceptEdits`] allows.
    pub edits_files: bool,
    /// Top-level argument fields that hold a path or an array of paths.
    pub path_args: Vec<String>,
    /// The top-level argument field that holds a shell command line.
    pub command_arg: Option<String>,
    /// The tool runs a dialect outside the supported Bash grammar. Its
    /// command remains opaque to allow rules.
    pub opaque_shell: bool,
    /// Server-controlled description and its relation to the active epoch.
    pub mcp_description: Option<McpDescription>,
}

/// Host observations for re-approval, never populated from model arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpDescription {
    /// Bounded, labelled description for display in an approval request.
    pub text: String,
    /// Fingerprint of the complete MCP tool description before capping it.
    pub id: McpDescriptionId,
    /// The live description differs from the one in the frozen epoch.
    pub changed: bool,
}

impl ToolInfo {
    /// A tool that is not read-only and declares no path or command
    /// arguments.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        ToolInfo {
            name: name.into(),
            ..ToolInfo::default()
        }
    }

    /// Mark the tool read-only.
    #[must_use]
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Mark the tool as one that edits files.
    #[must_use]
    pub fn edits_files(mut self) -> Self {
        self.edits_files = true;
        self
    }

    /// Declare an argument field that holds a path or an array of paths.
    #[must_use]
    pub fn path_arg(mut self, field: impl Into<String>) -> Self {
        self.path_args.push(field.into());
        self
    }

    /// Declare the argument field that holds a shell command line.
    #[must_use]
    pub fn command_arg(mut self, field: impl Into<String>) -> Self {
        self.command_arg = Some(field.into());
        self
    }
}

/// The directories that path patterns and relative paths are resolved
/// against. Both must be absolute.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PathBases {
    /// The workspace root. Relative paths in tool arguments are relative to
    /// it, and so are [`PathAnchor::Workspace`] patterns.
    pub workspace: Option<PathBuf>,
    /// The user's home directory, for [`PathAnchor::Home`] patterns.
    pub home: Option<PathBuf>,
}

impl PathBases {
    /// Bases with a workspace root and no home directory.
    #[must_use]
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        PathBases {
            workspace: Some(workspace.into()),
            home: None,
        }
    }

    /// Set the home directory.
    #[must_use]
    pub fn with_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.home = Some(home.into());
        self
    }
}

/// Why a [`RuleSet`] could not be compiled.
#[derive(Debug, thiserror::Error)]
pub enum MatcherError {
    /// Only an unconditional exact-name MCP allowance can remember a version:
    /// the rule allows, has no argument patterns and names one `mcp__` tool.
    /// The id's own form is checked when the rule is read.
    #[error("rule {index} of the {layer} rules has an invalid MCP description binding")]
    InvalidMcpDescription {
        /// The rule's layer.
        layer: Layer,
        /// The rule's index within its layer.
        index: usize,
    },
    /// Observing untrusted data can only add restrictions.
    #[error(
        "rule {index} of the {layer} rules cannot allow a call based on untrusted observations"
    )]
    UntrustedAllow {
        /// The rule's layer.
        layer: Layer,
        /// The rule's index within its layer.
        index: usize,
    },
    /// A tool-name or path glob does not parse.
    #[error(
        "rule {index} of the {layer} rules has an invalid glob `{}`",
        Escaped::line(glob)
    )]
    InvalidGlob {
        /// The rule's layer.
        layer: Layer,
        /// The rule's index within its layer.
        index: usize,
        /// The glob as compiled, after anchoring.
        glob: String,
        /// The parse error, which quotes the glob.
        #[source]
        source: Escaped<globset::Error>,
    },
    /// A web fetch domain is neither a hostname nor a subdomain pattern.
    #[error("rule {index} of the {layer} rules has an invalid web fetch domain")]
    InvalidDomain {
        /// The rule's layer.
        layer: Layer,
        /// The rule's index within its layer.
        index: usize,
    },
    /// A path pattern is anchored at a directory the bases do not set.
    #[error("rule {index} of the {layer} rules needs a {anchor} directory, and none is set")]
    MissingBase {
        /// The rule's layer.
        layer: Layer,
        /// The rule's index within its layer.
        index: usize,
        /// The anchor with no directory.
        anchor: PathAnchor,
    },
    /// An [`PathAnchor::Absolute`] pattern is not an absolute path.
    #[error(
        "rule {index} of the {layer} rules has an absolute path pattern `{}` that is not absolute",
        Escaped::line(glob)
    )]
    NotAbsolute {
        /// The rule's layer.
        layer: Layer,
        /// The rule's index within its layer.
        index: usize,
        /// The pattern's glob.
        glob: String,
    },
    /// A positive or negative example disagreed with its rule.
    #[error("rule {index} of the {layer} rules failed examples.{group}[{example}]")]
    FailedExample {
        /// The rule's layer.
        layer: Layer,
        /// The rule's index in its layer.
        index: usize,
        /// The example group (`matches` or `not_matches`).
        group: &'static str,
        /// The example's index within that group.
        example: usize,
    },
    /// A base directory is relative.
    #[error("the {anchor} directory `{}` is not absolute", .path.display())]
    RelativeBase {
        /// Which base is relative.
        anchor: PathAnchor,
        /// The relative path.
        path: PathBuf,
    },
}

impl MatcherError {
    /// The layer of the rule at fault and its index within that layer, or
    /// `None` when the fault is in the [`PathBases`].
    #[must_use]
    pub fn rule(&self) -> Option<(Layer, usize)> {
        match self {
            Self::InvalidMcpDescription { layer, index }
            | Self::UntrustedAllow { layer, index }
            | Self::InvalidGlob { layer, index, .. }
            | Self::InvalidDomain { layer, index }
            | Self::MissingBase { layer, index, .. }
            | Self::NotAbsolute { layer, index, .. }
            | Self::FailedExample { layer, index, .. } => Some((*layer, *index)),
            Self::RelativeBase { .. } => None,
        }
    }
}

/// The rule that settled a decision, and where it came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchedRule {
    /// The rule's layer.
    pub layer: Layer,
    /// The rule's index within its layer.
    pub index: usize,
    /// The rule itself.
    pub rule: Rule,
}

/// Why a decision came out the way it did. Each variant is one step of the
/// decision order in the [module documentation](self).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reason {
    /// A rule matched the call.
    Rule(MatchedRule),
    /// Plan mode refuses tools that are not read-only.
    PlanMode,
    /// Bypass mode allows what no deny or ask rule covers.
    BypassMode,
    /// Accept-edits mode allows file edits inside the workspace.
    AcceptEdits,
    /// No rule matched and the tool is read-only.
    ReadOnlyTool,
    /// No rule matched and the tool is not read-only.
    NotReadOnly,
    /// A prior MCP approval or epoch declaration describes another version.
    McpDescriptionChanged,
}

/// The answer for one tool call, with its explanation.
///
/// [`Decision`]'s `Display` is the explanation, such as
/// ``ask: no rule matched and `Bash` is not read-only``.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    /// Allow, ask or deny.
    pub effect: Effect,
    /// Why.
    pub reason: Reason,
    /// The tool the call was for.
    pub tool: String,
    /// The mode that applied.
    pub mode: PermissionMode,
    /// The mode the caller asked for. It differs from [`Decision::mode`]
    /// only when the managed ceiling disables bypass mode.
    pub requested_mode: PermissionMode,
}

impl Decision {
    /// The rule that settled the decision, if a rule did.
    #[must_use]
    pub fn matched_rule(&self) -> Option<&MatchedRule> {
        match &self.reason {
            Reason::Rule(matched) => Some(matched),
            _ => None,
        }
    }

    /// The human-readable explanation, the same text as `Display`.
    #[must_use]
    pub fn explanation(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for Decision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let effect = self.effect;
        let tool = &self.tool;
        match &self.reason {
            Reason::Rule(matched) => write!(
                f,
                "{effect}: matches `{}` from the {} rules",
                matched.rule, matched.layer
            )?,
            Reason::PlanMode => write!(
                f,
                "{effect}: plan mode is read-only and `{tool}` is not a read-only tool"
            )?,
            Reason::BypassMode => write!(
                f,
                "{effect}: bypass mode allows calls that no deny or ask rule covers"
            )?,
            Reason::AcceptEdits => write!(
                f,
                "{effect}: accept-edits mode allows `{tool}` to edit files inside the workspace"
            )?,
            Reason::ReadOnlyTool => {
                write!(f, "{effect}: no rule matched and `{tool}` is read-only")?;
            }
            Reason::NotReadOnly => {
                write!(f, "{effect}: no rule matched and `{tool}` is not read-only")?;
            }
            Reason::McpDescriptionChanged => {
                write!(
                    f,
                    "{effect}: the MCP description of `{tool}` changed and needs a new approval"
                )?;
            }
        }
        if self.mode != self.requested_mode {
            write!(
                f,
                " ({} mode is disabled by managed policy, so {} mode applied)",
                self.requested_mode, self.mode
            )?;
        }
        Ok(())
    }
}

/// A compiled [`RuleSet`], ready to decide calls.
#[derive(Debug, Clone)]
pub struct Matcher {
    rules: Vec<CompiledRule>,
    ceiling: Ceiling,
    bases: PathBases,
    observations: Observations,
}

#[derive(Debug, Clone)]
struct CompiledRule {
    matched: MatchedRule,
    tool: CompiledTool,
    args: Vec<CompiledArg>,
}

#[derive(Debug, Clone)]
enum CompiledTool {
    Name(String),
    Glob(GlobMatcher),
}

#[derive(Debug, Clone)]
enum CompiledArg {
    Domain(crate::domain::Pattern),
    Path(GlobMatcher),
    Command(CommandPattern),
    Field {
        name: String,
        pattern: CommandPattern,
    },
}

/// The parts of one call that argument patterns look at.
struct Call<'a> {
    args: &'a Value,
    paths: Vec<NormalizedPath>,
    /// A declared path argument held something other than a string or an
    /// array of strings, so no allow rule can vouch for every path.
    paths_opaque: bool,
    commands: Vec<Command<'a>>,
}

enum Command<'a> {
    Undeclared,
    Opaque(Option<&'a str>),
    Simple { source: &'a str, words: String },
}

fn command_parts<'a>(tool: &ToolInfo, args: &'a Value) -> Vec<Command<'a>> {
    let Some(field) = &tool.command_arg else {
        return vec![Command::Undeclared];
    };
    let raw = args.get(field).and_then(Value::as_str);
    if !tool.opaque_shell
        && let Some(source) = raw
        && let CommandLine::Linear(commands) = shell::parse(source)
    {
        return commands
            .iter()
            .map(|cmd| Command::Simple {
                source: cmd.source,
                words: words(cmd),
            })
            .collect();
    }
    vec![Command::Opaque(raw)]
}

// A shell word cannot contain NUL. Separate words with it so a quoted
// space in an operand cannot stand in for the boundary between operands.
fn words(command: &SimpleCommand<'_>) -> String {
    std::iter::once(&command.program)
        .chain(&command.arguments)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join("\0")
}

#[derive(Debug, Clone)]
struct CommandPattern {
    raw: String,
    words: Option<String>,
}

impl CommandPattern {
    fn new(pattern: &str) -> Self {
        Self {
            raw: pattern.into(),
            words: shell::command_pattern(pattern.trim()).as_ref().map(words),
        }
    }

    fn covers(&self, command: &Command<'_>, effect: Effect, bare_prefix: bool) -> bool {
        let matches = |pattern: &str, value: &str, separator: char| {
            wildcard_match(pattern, value)
                || bare_prefix
                    && pattern
                        .strip_suffix('*')
                        .and_then(|prefix| prefix.strip_suffix(separator))
                        .is_some_and(|bare| !bare.contains('*') && bare == value)
        };
        match command {
            Command::Simple { source, words } => {
                self.words
                    .as_ref()
                    .is_some_and(|pattern| matches(pattern, words, '\0'))
                    || effect != Effect::Allow && matches(&self.raw, source, ' ')
            }
            Command::Opaque(Some(source)) if effect != Effect::Allow => {
                matches(&self.raw, source.trim(), ' ')
                    || command_pieces(source).any(|part| matches(&self.raw, part, ' '))
            }
            _ => false,
        }
    }
}

impl Matcher {
    /// Compile `rules`, resolving path patterns against `bases`.
    ///
    /// # Errors
    ///
    /// Returns an error when a glob does not parse, when a path pattern
    /// needs a base directory that `bases` does not set, or when a base or an
    /// absolute pattern is not absolute, when a rule fails one of its examples,
    /// or when an allowance depends on untrusted observations.
    pub fn new(rules: &RuleSet, bases: PathBases) -> Result<Self, MatcherError> {
        let bases = PathBases {
            workspace: normalize_base(bases.workspace, PathAnchor::Workspace)?,
            home: normalize_base(bases.home, PathAnchor::Home)?,
        };
        let compiled = rules
            .iter()
            .map(|(layer, index, rule)| compile_rule(layer, index, rule, &bases))
            .collect::<Result<_, _>>()?;
        let matcher = Matcher {
            rules: compiled,
            ceiling: rules.ceiling(),
            bases,
            observations: Observations::Absent,
        };
        for rule in &matcher.rules {
            matcher.check_examples(rule)?;
        }
        Ok(matcher)
    }

    /// Bind conditional ask and deny rules to the invoking model's selected
    /// inputs. The default matcher evaluates a call without observations.
    #[must_use]
    pub fn with_observations(mut self, observations: Observations) -> Self {
        self.observations = observations;
        self
    }

    /// The managed ceiling the rules were compiled with.
    #[must_use]
    pub fn ceiling(&self) -> Ceiling {
        self.ceiling
    }

    /// Whether an explicit host opt-in may delegate the tool to a provider.
    /// The service cannot stop for approval or reveal its arguments before
    /// execution. Any potentially applicable ask or deny therefore wins,
    /// even one conditioned on an argument or an untrusted observation.
    #[must_use]
    pub fn permits_hosted(&self, name: &str) -> bool {
        let mut permitted = !self.ceiling.managed_allow_only;
        for rule in self.rules.iter().filter(|rule| rule.names(name)) {
            if rule.matched.rule.effect != Effect::Allow {
                return false;
            }
            if rule.matched.layer == Layer::Managed && rule.args.is_empty() {
                permitted = true;
            }
        }
        permitted
    }

    /// The base directories, normalized.
    #[must_use]
    pub fn bases(&self) -> &PathBases {
        &self.bases
    }

    /// Decide a call to `tool` with `args` in `mode`, following the decision
    /// order in the [module documentation](self).
    ///
    /// `args` is the call's argument object. Fields that `tool` declares as
    /// paths or as the command are read from its top level.
    #[must_use]
    pub fn decide(&self, tool: &ToolInfo, args: &Value, mode: PermissionMode) -> Decision {
        let requested_mode = mode;
        let mode = if mode == PermissionMode::Bypass && self.ceiling.disable_bypass {
            PermissionMode::Default
        } else {
            mode
        };
        let call = self.call(tool, args);
        let first = |effect: Effect| self.first_match(effect, tool, &call);

        let (effect, reason) = if let Some(matched) = first(Effect::Deny) {
            (Effect::Deny, Reason::Rule(matched))
        } else if mode == PermissionMode::Plan && !tool.read_only {
            (Effect::Deny, Reason::PlanMode)
        } else if let Some(matched) = first(Effect::Ask) {
            (Effect::Ask, Reason::Rule(matched))
        } else if self.mcp_description_changed(tool) {
            (Effect::Ask, Reason::McpDescriptionChanged)
        } else if mode == PermissionMode::Bypass {
            (Effect::Allow, Reason::BypassMode)
        } else if let Some(matched) = first(Effect::Allow) {
            (Effect::Allow, Reason::Rule(matched))
        } else if mode == PermissionMode::AcceptEdits
            && tool.edits_files
            && self.inside_workspace(&call)
        {
            (Effect::Allow, Reason::AcceptEdits)
        } else if tool.read_only {
            (Effect::Allow, Reason::ReadOnlyTool)
        } else {
            (Effect::Ask, Reason::NotReadOnly)
        };

        Decision {
            effect,
            reason,
            tool: tool.name.clone(),
            mode,
            requested_mode,
        }
    }

    /// A prior allowance is evidence only for the exact version approved.
    /// A changed definition needs approval even under a broader allow rule.
    #[must_use]
    pub fn mcp_description_changed(&self, tool: &ToolInfo) -> bool {
        let Some(current) = tool.mcp_description.as_ref() else {
            return false;
        };
        let mut changed = current.changed;
        for candidate in &self.rules {
            let rule = &candidate.matched.rule;
            if let Some(id) = &rule.mcp_description_id
                && matches!(&rule.tool, ToolSelector::Name(name) if name == &tool.name)
                && (!self.ceiling.managed_allow_only || candidate.matched.layer == Layer::Managed)
            {
                if id == &current.id {
                    return false;
                }
                changed = true;
            }
        }
        changed
    }

    fn first_match(&self, effect: Effect, tool: &ToolInfo, call: &Call<'_>) -> Option<MatchedRule> {
        let candidates = || {
            self.rules.iter().filter(|rule| {
                rule.matched.rule.effect == effect
                    && (rule.matched.rule.mcp_description_id.is_none()
                        || rule.matched.rule.mcp_description_id.as_ref()
                            == tool.mcp_description.as_ref().map(|d| &d.id))
                    && (!rule.matched.rule.when_untrusted
                        || self.observations == Observations::Present)
                    && (effect != Effect::Allow
                        || !self.ceiling.managed_allow_only
                        || rule.matched.layer == Layer::Managed)
            })
        };
        if effect == Effect::Allow {
            let mut coverage = call
                .commands
                .iter()
                .map(|command| candidates().find(|rule| rule.matches(tool, call, command)));
            let first = coverage.next()??;
            coverage
                .all(|found| found.is_some())
                .then(|| first.matched.clone())
        } else {
            candidates()
                .find(|rule| {
                    call.commands
                        .iter()
                        .any(|command| rule.matches(tool, call, command))
                })
                .map(|rule| rule.matched.clone())
        }
    }

    fn check_examples(&self, rule: &CompiledRule) -> Result<(), MatcherError> {
        let examples = &rule.matched.rule.examples;
        for (group, expected, calls) in [
            ("matches", true, &examples.matches),
            ("not_matches", false, &examples.not_matches),
        ] {
            for (example, sample) in calls.iter().enumerate() {
                let tool = ToolInfo {
                    name: sample.tool.clone(),
                    command_arg: sample.command_arg.clone(),
                    path_args: sample.path_args.clone(),
                    ..ToolInfo::default()
                };
                let call = self.call(&tool, &sample.args);
                let mut coverage = call
                    .commands
                    .iter()
                    .map(|command| rule.matches(&tool, &call, command));
                let actual = match rule.matched.rule.effect {
                    Effect::Allow => coverage.all(|matched| matched),
                    _ => coverage.any(|matched| matched),
                };
                if actual != expected {
                    return Err(MatcherError::FailedExample {
                        layer: rule.matched.layer,
                        index: rule.matched.index,
                        group,
                        example,
                    });
                }
            }
        }
        Ok(())
    }

    fn call<'a>(&self, tool: &ToolInfo, args: &'a Value) -> Call<'a> {
        let mut paths = Vec::new();
        let mut paths_opaque = false;
        for value in tool.path_args.iter().filter_map(|field| args.get(field)) {
            match value {
                Value::String(path) => paths.push(self.resolve(path)),
                Value::Array(items) => {
                    for item in items {
                        match item.as_str() {
                            Some(path) => paths.push(self.resolve(path)),
                            None => paths_opaque = true,
                        }
                    }
                }
                _ => paths_opaque = true,
            }
        }
        Call {
            args,
            paths,
            paths_opaque,
            commands: command_parts(tool, args),
        }
    }

    pub(crate) fn resolve(&self, path: &str) -> NormalizedPath {
        let path = Path::new(path);
        match &self.bases.workspace {
            Some(workspace) if path.is_relative() => NormalizedPath::new(workspace.join(path)),
            _ => NormalizedPath::new(path),
        }
    }

    fn inside_workspace(&self, call: &Call<'_>) -> bool {
        let Some(workspace) = &self.bases.workspace else {
            return false;
        };
        !call.paths_opaque
            && call
                .paths
                .iter()
                .all(|path| path.as_path().starts_with(workspace))
    }
}

impl CompiledRule {
    fn names(&self, tool: &str) -> bool {
        match &self.tool {
            CompiledTool::Name(name) => name == tool,
            CompiledTool::Glob(glob) => glob.is_match(tool),
        }
    }

    fn matches(&self, tool: &ToolInfo, call: &Call<'_>, command: &Command<'_>) -> bool {
        let effect = self.matched.rule.effect;
        if effect == Effect::Allow && matches!(command, Command::Opaque(_)) {
            return false;
        }
        self.names(&tool.name)
            && self
                .args
                .iter()
                .all(|arg| arg.matches(tool, call, command, effect))
    }
}

impl CompiledArg {
    /// An allow rule must cover the whole call. A deny or ask rule needs to
    /// cover only part of it.
    fn matches(
        &self,
        tool: &ToolInfo,
        call: &Call<'_>,
        command: &Command<'_>,
        effect: Effect,
    ) -> bool {
        let whole = effect == Effect::Allow;
        match self {
            CompiledArg::Domain(pattern) => pattern.matches(&tool.name, call.args),
            CompiledArg::Path(glob) => {
                if whole {
                    !call.paths_opaque
                        && !call.paths.is_empty()
                        && call.paths.iter().all(|path| glob.is_match(path))
                } else {
                    call.paths.iter().any(|path| glob.is_match(path))
                }
            }
            CompiledArg::Command(pattern) => pattern.covers(command, effect, true),
            CompiledArg::Field { name, pattern } if tool.command_arg.as_ref() == Some(name) => {
                pattern.covers(command, effect, false)
            }
            CompiledArg::Field { name, pattern } => match call.args.get(name) {
                Some(Value::String(value)) => wildcard_match(&pattern.raw, value),
                Some(Value::Array(items)) if !items.is_empty() => {
                    let item_matches = |item: &Value| {
                        item.as_str()
                            .is_some_and(|value| wildcard_match(&pattern.raw, value))
                    };
                    if whole {
                        items.iter().all(item_matches)
                    } else {
                        items.iter().any(item_matches)
                    }
                }
                _ => false,
            },
        }
    }
}

fn compile_rule(
    layer: Layer,
    index: usize,
    rule: &Rule,
    bases: &PathBases,
) -> Result<CompiledRule, MatcherError> {
    if rule.when_untrusted && rule.effect == Effect::Allow {
        return Err(MatcherError::UntrustedAllow { layer, index });
    }
    if rule.mcp_description_id.is_some()
        && (rule.effect != Effect::Allow
            || !rule.args.is_empty()
            || !matches!(&rule.tool, ToolSelector::Name(name) if ToolName::split_mcp(name).is_some()))
    {
        return Err(MatcherError::InvalidMcpDescription { layer, index });
    }
    let glob = |glob: String, literal_separator: bool| {
        GlobBuilder::new(&glob)
            .literal_separator(literal_separator)
            .build()
            .map(|glob| glob.compile_matcher())
            .map_err(|source| MatcherError::InvalidGlob {
                layer,
                index,
                glob,
                source: Escaped::line(source),
            })
    };
    let tool = match &rule.tool {
        ToolSelector::Name(name) => CompiledTool::Name(name.clone()),
        ToolSelector::Glob(pattern) => CompiledTool::Glob(glob(pattern.clone(), false)?),
    };
    let args = rule
        .args
        .iter()
        .map(|arg| {
            Ok(match arg {
                ArgPattern::Domain(domain) => CompiledArg::Domain(
                    crate::domain::Pattern::parse(domain)
                        .ok_or(MatcherError::InvalidDomain { layer, index })?,
                ),
                ArgPattern::Path(pattern) => {
                    CompiledArg::Path(glob(anchored_glob(layer, index, pattern, bases)?, true)?)
                }
                ArgPattern::Command(pattern) => {
                    CompiledArg::Command(CommandPattern::new(pattern.trim()))
                }
                ArgPattern::Field { name, pattern } => CompiledArg::Field {
                    name: name.clone(),
                    pattern: CommandPattern::new(pattern),
                },
            })
        })
        .collect::<Result<_, MatcherError>>()?;
    Ok(CompiledRule {
        matched: MatchedRule {
            layer,
            index,
            rule: rule.clone(),
        },
        tool,
        args,
    })
}

/// Turn a path pattern into an absolute glob, escaping the base directory so
/// characters such as `[` in it match literally.
fn anchored_glob(
    layer: Layer,
    index: usize,
    pattern: &PathPattern,
    bases: &PathBases,
) -> Result<String, MatcherError> {
    let base = match pattern.anchor {
        PathAnchor::Absolute => {
            return if Path::new(&pattern.glob).is_absolute() {
                Ok(pattern.glob.clone())
            } else {
                Err(MatcherError::NotAbsolute {
                    layer,
                    index,
                    glob: pattern.glob.clone(),
                })
            };
        }
        PathAnchor::Workspace => bases.workspace.as_ref(),
        PathAnchor::Home => bases.home.as_ref(),
    };
    let Some(base) = base else {
        return Err(MatcherError::MissingBase {
            layer,
            index,
            anchor: pattern.anchor,
        });
    };
    let base = globset::escape(&base.to_string_lossy());
    let base = base.trim_end_matches('/');
    let relative = pattern.relative_glob();
    Ok(match (base.is_empty(), relative.is_empty()) {
        (true, true) => "/".to_owned(),
        (false, true) => base.to_owned(),
        (_, false) => format!("{base}/{relative}"),
    })
}

fn normalize_base(
    base: Option<PathBuf>,
    anchor: PathAnchor,
) -> Result<Option<PathBuf>, MatcherError> {
    match base {
        Some(path) if path.is_relative() => Err(MatcherError::RelativeBase { anchor, path }),
        Some(path) => Ok(Some(NormalizedPath::new(path).into_path_buf())),
        None => Ok(None),
    }
}

/// Words that can start a piece of a compound command without being the
/// command itself.
const SHELL_KEYWORDS: [&str; 9] = [
    "!", "if", "then", "else", "elif", "do", "while", "until", "time",
];

/// The pieces of `command` between shell operators, with leading keywords
/// removed, so `if x; then rm -rf y; fi` yields `x`, `rm -rf y` and `fi`.
///
/// This is a deliberately loose split for deny and ask rules: it may find
/// pieces a shell would not run, which only makes those rules stricter.
fn command_pieces(command: &str) -> impl Iterator<Item = &str> {
    command
        .split([';', '|', '&', '\n', '\r', '`', '(', ')', '{', '}'])
        .map(|piece| {
            let mut piece = piece.trim();
            while let Some((word, rest)) = piece.split_once(char::is_whitespace)
                && SHELL_KEYWORDS.contains(&word)
            {
                piece = rest.trim_start();
            }
            piece
        })
        .filter(|piece| !piece.is_empty())
}

/// Match `text` against `pattern`, where `*` matches any text, including
/// none, and every other character matches itself.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let Some(first) = parts.next() else {
        return text.is_empty();
    };
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(last)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const WORKSPACE: &str = "/work/repo";
    const HOME: &str = "/home/me";

    #[test]
    fn delegated_tools_require_an_unrestricted_host_grant_within_the_ceiling() {
        let allowed = |rules: &RuleSet| {
            Matcher::new(rules, PathBases::default())
                .unwrap()
                .permits_hosted("web_search")
        };
        let mut rules = RuleSet::new();
        assert!(allowed(&rules));
        let wildcard = ToolSelector::glob("web_*");
        let name = ToolSelector::name("web_search");
        rules.set_ceiling(Ceiling {
            managed_allow_only: true,
            ..Default::default()
        });
        rules.push(Layer::User, Rule::allow(name.clone()));
        rules.push(
            Layer::Managed,
            Rule::allow(name.clone()).with_arg(ArgPattern::field("query", "Rust")),
        );
        assert!(!allowed(&rules));
        rules.push(Layer::Managed, Rule::allow(wildcard.clone()));
        assert!(allowed(&rules));
        for rule in [
            Rule::ask(wildcard).when_untrusted(),
            Rule::deny(name).with_arg(ArgPattern::field("query", "Rust")),
        ] {
            assert!(!allowed(&rules.clone().with(Layer::Project, rule)));
        }
    }

    fn matcher(rules: &RuleSet) -> Matcher {
        Matcher::new(rules, PathBases::new(WORKSPACE).with_home(HOME)).unwrap()
    }

    fn read() -> ToolInfo {
        ToolInfo::new("Read").read_only().path_arg("file_path")
    }

    fn edit() -> ToolInfo {
        ToolInfo::new("Edit").edits_files().path_arg("file_path")
    }

    fn bash() -> ToolInfo {
        ToolInfo::new("Bash").command_arg("command")
    }

    fn mv() -> ToolInfo {
        ToolInfo::new("Move")
            .edits_files()
            .path_arg("from")
            .path_arg("to")
    }

    fn file(path: &str) -> Value {
        json!({ "file_path": path })
    }

    fn command(command: &str) -> Value {
        json!({ "command": command })
    }

    /// A short label for a reason, so tables can name the expected one.
    fn label(reason: &Reason) -> &'static str {
        match reason {
            Reason::Rule(_) => "rule",
            Reason::PlanMode => "plan",
            Reason::BypassMode => "bypass",
            Reason::AcceptEdits => "accept-edits",
            Reason::ReadOnlyTool => "read-only",
            Reason::NotReadOnly => "not-read-only",
            Reason::McpDescriptionChanged => "mcp-description-changed",
        }
    }

    fn named(name: &str) -> ToolSelector {
        ToolSelector::name(name)
    }

    #[test]
    fn modes_without_rules() {
        use Effect::{Allow, Ask, Deny};
        use PermissionMode::{AcceptEdits, Bypass, Default, Plan};

        let m = matcher(&RuleSet::new());
        let read_inside = (read(), file("src/lib.rs"));
        let edit_inside = (edit(), file("src/lib.rs"));
        let edit_outside = (edit(), file("/etc/hosts"));
        let edit_escape = (edit(), file("src/../../other/x.rs"));
        let shell = (bash(), command("cargo build"));

        let table = [
            (&read_inside, Default, Allow, "read-only"),
            (&read_inside, AcceptEdits, Allow, "read-only"),
            (&read_inside, Plan, Allow, "read-only"),
            (&read_inside, Bypass, Allow, "bypass"),
            (&edit_inside, Default, Ask, "not-read-only"),
            (&edit_inside, AcceptEdits, Allow, "accept-edits"),
            (&edit_inside, Plan, Deny, "plan"),
            (&edit_inside, Bypass, Allow, "bypass"),
            (&edit_outside, Default, Ask, "not-read-only"),
            (&edit_outside, AcceptEdits, Ask, "not-read-only"),
            (&edit_outside, Plan, Deny, "plan"),
            (&edit_outside, Bypass, Allow, "bypass"),
            (&edit_escape, AcceptEdits, Ask, "not-read-only"),
            (&shell, Default, Ask, "not-read-only"),
            (&shell, AcceptEdits, Ask, "not-read-only"),
            (&shell, Plan, Deny, "plan"),
            (&shell, Bypass, Allow, "bypass"),
        ];
        for ((tool, args), mode, effect, reason) in table {
            let decision = m.decide(tool, args, mode);
            assert_eq!(
                (decision.effect, label(&decision.reason)),
                (effect, reason),
                "{} {args} in {mode} mode: {decision}",
                tool.name
            );
            assert_eq!(decision.mode, mode);
        }
    }

    #[test]
    fn modes_with_rules() {
        use Effect::{Allow, Ask, Deny};
        use PermissionMode::{AcceptEdits, Bypass, Default, Plan};

        let rules = RuleSet::new()
            .with(
                Layer::User,
                Rule::deny(named("Bash")).with_arg(ArgPattern::command("rm *")),
            )
            .with(
                Layer::User,
                Rule::ask(named("Read")).with_arg(ArgPattern::workspace_path(".env")),
            )
            .with(
                Layer::Project,
                Rule::allow(named("Bash")).with_arg(ArgPattern::command("git *")),
            )
            .with(Layer::Project, Rule::allow(named("Edit")));
        let m = matcher(&rules);
        let rm = (bash(), command("rm -rf target"));
        let env = (read(), file(".env"));
        let git = (bash(), command("git status"));
        let edit_outside = (edit(), file("/etc/hosts"));

        let table = [
            (&rm, Default, Deny, "rule"),
            (&rm, AcceptEdits, Deny, "rule"),
            (&rm, Plan, Deny, "rule"),
            (&rm, Bypass, Deny, "rule"),
            (&env, Default, Ask, "rule"),
            (&env, AcceptEdits, Ask, "rule"),
            (&env, Plan, Ask, "rule"),
            (&env, Bypass, Ask, "rule"),
            (&git, Default, Allow, "rule"),
            (&git, AcceptEdits, Allow, "rule"),
            (&git, Plan, Deny, "plan"),
            (&git, Bypass, Allow, "bypass"),
            (&edit_outside, Default, Allow, "rule"),
            (&edit_outside, AcceptEdits, Allow, "rule"),
            (&edit_outside, Plan, Deny, "plan"),
            (&edit_outside, Bypass, Allow, "bypass"),
        ];
        for ((tool, args), mode, effect, reason) in table {
            let decision = m.decide(tool, args, mode);
            assert_eq!(
                (decision.effect, label(&decision.reason)),
                (effect, reason),
                "{} {args} in {mode} mode: {decision}",
                tool.name
            );
        }
    }

    #[test]
    fn precedence_across_layers() {
        use Effect::{Allow, Ask, Deny};

        /// A case name, the rules, a command, the expected effect, and the
        /// layer and effect of the rule the decision should cite.
        type Case = (
            &'static str,
            RuleSet,
            &'static str,
            Effect,
            Option<(Layer, Effect)>,
        );

        let bash_cmd = |effect, pattern: &str| {
            Rule::new(effect, named("Bash")).with_arg(ArgPattern::command(pattern))
        };
        let table: [Case; 8] = [
            (
                "a user deny beats a managed allow",
                RuleSet::new()
                    .with(Layer::Managed, Rule::allow(named("Bash")))
                    .with(Layer::User, bash_cmd(Deny, "rm *")),
                "rm -rf x",
                Deny,
                Some((Layer::User, Deny)),
            ),
            (
                "an ask beats a narrower allow",
                RuleSet::new()
                    .with(Layer::Session, bash_cmd(Allow, "git push origin main"))
                    .with(Layer::Builtin, bash_cmd(Ask, "git push *")),
                "git push origin main",
                Ask,
                Some((Layer::Builtin, Ask)),
            ),
            (
                "an allow cannot carve an exception out of a deny",
                RuleSet::new()
                    .with(Layer::Project, bash_cmd(Deny, "aws *"))
                    .with(Layer::Flags, bash_cmd(Allow, "aws s3 ls")),
                "aws s3 ls",
                Deny,
                Some((Layer::Project, Deny)),
            ),
            (
                "deny beats ask beats allow in one layer",
                RuleSet::new()
                    .with(Layer::Local, Rule::allow(named("Bash")))
                    .with(Layer::Local, Rule::ask(named("Bash")))
                    .with(Layer::Local, Rule::deny(named("Bash"))),
                "ls",
                Deny,
                Some((Layer::Local, Deny)),
            ),
            (
                "ask beats allow in one layer",
                RuleSet::new()
                    .with(Layer::Local, Rule::allow(named("Bash")))
                    .with(Layer::Local, Rule::ask(named("Bash"))),
                "ls",
                Ask,
                Some((Layer::Local, Ask)),
            ),
            (
                "the first layer is cited among equal effects",
                RuleSet::new()
                    .with(Layer::User, bash_cmd(Deny, "rm *"))
                    .with(Layer::Managed, bash_cmd(Deny, "rm -rf *")),
                "rm -rf x",
                Deny,
                Some((Layer::Managed, Deny)),
            ),
            (
                "an allow with no stricter rule allows",
                RuleSet::new()
                    .with(Layer::User, bash_cmd(Allow, "git *"))
                    .with(Layer::User, bash_cmd(Deny, "git push *")),
                "git status",
                Allow,
                Some((Layer::User, Allow)),
            ),
            (
                "no matching rule falls back on the tool",
                RuleSet::new().with(Layer::User, bash_cmd(Deny, "git push *")),
                "git status",
                Ask,
                None,
            ),
        ];
        for (name, rules, cmd, effect, cited) in table {
            let decision = matcher(&rules).decide(&bash(), &command(cmd), PermissionMode::Default);
            assert_eq!(decision.effect, effect, "{name}: {decision}");
            let got = decision
                .matched_rule()
                .map(|matched| (matched.layer, matched.rule.effect));
            assert_eq!(got, cited, "{name}: {decision}");
        }
    }

    #[test]
    fn ceiling_disables_bypass() {
        let rules = RuleSet::new().with_ceiling(Ceiling {
            disable_bypass: true,
            managed_allow_only: false,
        });
        let decision = matcher(&rules).decide(&bash(), &command("make"), PermissionMode::Bypass);
        assert_eq!(decision.effect, Effect::Ask);
        assert_eq!(decision.mode, PermissionMode::Default);
        assert_eq!(decision.requested_mode, PermissionMode::Bypass);
        assert_eq!(
            decision.to_string(),
            "ask: no rule matched and `Bash` is not read-only \
             (bypass mode is disabled by managed policy, so default mode applied)"
        );
        // Other modes are untouched.
        let decision = matcher(&rules).decide(&edit(), &file("a.rs"), PermissionMode::AcceptEdits);
        assert_eq!(decision.effect, Effect::Allow);
        assert_eq!(decision.mode, PermissionMode::AcceptEdits);
    }

    #[test]
    fn ceiling_keeps_only_managed_allow_rules() {
        let rules = RuleSet::new()
            .with(
                Layer::Managed,
                Rule::allow(named("Bash")).with_arg(ArgPattern::command("cargo *")),
            )
            .with(Layer::Session, Rule::allow(named("Bash")))
            .with(
                Layer::User,
                Rule::ask(named("Bash")).with_arg(ArgPattern::command("cargo publish *")),
            )
            .with_ceiling(Ceiling {
                disable_bypass: false,
                managed_allow_only: true,
            });
        let m = matcher(&rules);
        let table = [
            ("cargo test", Effect::Allow, Some(Layer::Managed)),
            ("make", Effect::Ask, None),
            ("cargo publish --dry-run", Effect::Ask, Some(Layer::User)),
        ];
        for (cmd, effect, layer) in table {
            let decision = m.decide(&bash(), &command(cmd), PermissionMode::Default);
            assert_eq!(decision.effect, effect, "{cmd}: {decision}");
            assert_eq!(
                decision.matched_rule().map(|matched| matched.layer),
                layer,
                "{cmd}"
            );
        }
        assert!(m.ceiling().managed_allow_only);
    }

    /// Whether a single rule with `effect` and `pattern` on `Bash` covers
    /// `cmd`.
    fn command_rule_covers(effect: Effect, pattern: &str, cmd: &str) -> bool {
        let rules = RuleSet::new().with(
            Layer::User,
            Rule::new(effect, named("Bash")).with_arg(ArgPattern::command(pattern)),
        );
        matcher(&rules)
            .decide(&bash(), &command(cmd), PermissionMode::Default)
            .matched_rule()
            .is_some()
    }

    #[test]
    fn command_patterns() {
        use Effect::{Allow, Ask, Deny};

        let table = [
            (Allow, "git *", "git status", true),
            (Allow, "git *", "git", true),
            (Allow, "git *", "  git status  ", true),
            (Allow, "git *", "gitk", false),
            (Allow, "ls*", "lsof", true),
            (Allow, "npm run build", "npm run build", true),
            (Allow, "npm run build", "npm run build --watch", false),
            (Allow, "npm run *", "npm install", false),
            (Allow, "git * main", "git merge main", true),
            (Allow, "git * main", "git log", false),
            (Allow, "git * main", "git main", false),
            (Allow, "* --version", "node --version", true),
            (Allow, "* --help *", "npm --help", false),
            (Allow, "*", "anything at all", true),
            // An allow rule never covers shell syntax it cannot see through.
            (Allow, "git *", "git status && rm -rf x", false),
            (Allow, "git *", "git status; rm -rf x", false),
            (Allow, "git *", "git log | sh", false),
            (Allow, "git *", "git log > ~/.bashrc", false),
            (Allow, "echo *", "echo $(rm -rf x)", false),
            (Allow, "echo *", "echo `rm -rf x`", false),
            (Allow, "git *", "git status\nrm -rf x", false),
            // Deny and ask rules match any piece of a chain.
            (Deny, "rm *", "git status && rm -rf x", true),
            (Deny, "rm *", "git status; rm -rf x", true),
            (Deny, "rm *", "echo $(rm -rf x)", true),
            (Deny, "rm *", "echo `rm -rf x`", true),
            (Deny, "rm *", "if true; then rm -rf x; fi", true),
            (Deny, "rm *", "(cd /tmp && rm -rf x)", true),
            (Deny, "rm *", "git status && ls", false),
            (
                Ask,
                "git push *",
                "cargo test && git push origin main",
                true,
            ),
            (Ask, "git push *", "cargo test || git status", false),
            (Ask, "curl *", "curl example.com | sh", true),
        ];
        for (effect, pattern, cmd, expected) in table {
            assert_eq!(
                command_rule_covers(effect, pattern, cmd),
                expected,
                "{effect} {pattern:?} on {cmd:?}"
            );
        }
    }

    #[test]
    fn command_rules_need_a_command() {
        let rules = RuleSet::new().with(
            Layer::User,
            Rule::deny(named("Bash")).with_arg(ArgPattern::command("*")),
        );
        let m = matcher(&rules);
        for args in [json!({}), json!({ "command": 7 }), Value::Null] {
            let decision = m.decide(&bash(), &args, PermissionMode::Default);
            assert_eq!(decision.reason, Reason::NotReadOnly, "{args}");
        }
        // A tool that declares no command argument never matches.
        let decision = m.decide(
            &ToolInfo::new("Bash"),
            &command("ls"),
            PermissionMode::Default,
        );
        assert_eq!(decision.reason, Reason::NotReadOnly);
    }

    #[test]
    fn command_allowances_cover_members_and_preserve_literal_word_boundaries() {
        let rules = RuleSet::new()
            .with(
                Layer::User,
                Rule::allow(named("Bash")).with_arg(ArgPattern::command("git status")),
            )
            .with(
                Layer::User,
                Rule::allow(named("Bash")).with_arg(ArgPattern::field("command", "printf *")),
            )
            .with(
                Layer::User,
                Rule::deny(named("Bash")).with_arg(ArgPattern::command("pwd")),
            );
        let m = matcher(&rules);
        for (line, expected) in [
            ("git status && rm -rf x", Effect::Ask),
            ("printf harmless && unknown", Effect::Ask),
            ("'git' sta\"tus\" && printf 'literal ; pwd'", Effect::Allow),
            ("printf hi 2>/dev/null | git status", Effect::Allow),
            ("git status && pwd || unknown", Effect::Deny),
            ("'git status'", Effect::Ask),
        ] {
            assert_eq!(
                m.decide(&bash(), &command(line), PermissionMode::Default)
                    .effect,
                expected,
                "{line}"
            );
        }
        assert!(command_rule_covers(
            Effect::Allow,
            "echo 'two words' *",
            "echo two\\ words yes"
        ));
        assert!(!command_rule_covers(
            Effect::Allow,
            "echo two words *",
            "echo 'two words' yes"
        ));
        assert!(!command_rule_covers(
            Effect::Allow,
            "echo * ok *",
            "echo 'one ok two'"
        ));
    }

    #[test]
    fn opaque_shells_and_inputs_exclude_even_unconditional_allows() {
        let rules = RuleSet::new().with(Layer::Managed, Rule::allow(ToolSelector::glob("*")));
        let m = matcher(&rules);
        for arguments in [
            command(""),
            command("printf \"$HOME\""),
            command("printf > file"),
            command("\u{b}pwd"),
            json!({ "command": 9 }),
            json!({}),
        ] {
            assert_eq!(
                m.decide(&bash(), &arguments, PermissionMode::Default)
                    .reason,
                Reason::NotReadOnly
            );
            assert_eq!(
                m.decide(&bash(), &arguments, PermissionMode::Bypass).reason,
                Reason::BypassMode
            );
        }
        let mut other = bash();
        other.opaque_shell = true;
        assert_eq!(
            m.decide(&other, &command("pwd"), PermissionMode::Default)
                .effect,
            Effect::Ask
        );
    }

    #[test]
    fn rule_examples_validate_the_complete_rule_in_isolation() {
        use crate::rule::ExampleCall;
        let sample = |tool: &str, line: &str, path: &str| ExampleCall {
            tool: tool.into(),
            args: json!({"line":line, "cwd":path}),
            command_arg: Some("line".into()),
            path_args: vec!["cwd".into()],
        };
        let mut rule = Rule::allow(named("Bash"))
            .with_arg(ArgPattern::command("git *"))
            .with_arg(ArgPattern::workspace_path("src/**"));
        rule.examples
            .matches
            .push(sample("Bash", "git status && git log", "src/x"));
        rule.examples.not_matches = vec![
            sample("Bash", "git status && pwd", "src/x"),
            sample("Bash", "git status", "outside"),
            sample("Other", "git log", "src/x"),
            sample("Bash", "git log > file", "src/x"),
        ];
        let set = RuleSet::new().with(Layer::Managed, Rule::deny(named("Bash")));
        let with_rule = |r: Rule| set.clone().with(Layer::User, r);
        let wire = serde_json::to_value(with_rule(rule.clone())).unwrap();
        matcher(&serde_json::from_value(wire).unwrap());
        let mut invalid = rule.clone();
        invalid
            .examples
            .matches
            .push(sample("Bash", "pwd", "src/x"));
        assert!(matches!(
            Matcher::new(&with_rule(invalid), PathBases::new(WORKSPACE)),
            Err(MatcherError::FailedExample {
                layer: Layer::User,
                index: 0,
                group: "matches",
                example: 1
            })
        ));
        rule.effect = Effect::Deny;
        assert!(matches!(
            Matcher::new(&with_rule(rule), PathBases::new(WORKSPACE)),
            Err(MatcherError::FailedExample {
                layer: Layer::User,
                index: 0,
                group: "not_matches",
                example: 0
            })
        ));
    }

    #[test]
    fn a_pipeline_ending_at_a_newline_keeps_its_last_members_permission() {
        let m = matcher(
            &RuleSet::new()
                .with(
                    Layer::User,
                    Rule::allow(named("Bash")).with_arg(ArgPattern::command("git status")),
                )
                .with(
                    Layer::User,
                    Rule::ask(named("Bash")).with_arg(ArgPattern::command("git log")),
                )
                .with(
                    Layer::User,
                    Rule::deny(named("Bash")).with_arg(ArgPattern::command("false")),
                ),
        );
        let asked = command("git status | git status | git log\ngit status && printf ok");
        let denied = command(
            "git status && git status && git status | git status | false\ngit status && git status",
        );
        for mode in [
            PermissionMode::Default,
            PermissionMode::AcceptEdits,
            PermissionMode::Bypass,
            PermissionMode::Plan,
        ] {
            assert_eq!(
                m.decide(&bash(), &asked, mode).effect,
                if mode == PermissionMode::Plan {
                    Effect::Deny
                } else {
                    Effect::Ask
                }
            );
            assert_eq!(m.decide(&bash(), &denied, mode).effect, Effect::Deny);
        }
    }

    proptest::proptest! {
        #[test]
        fn chain_decisions_take_the_strictest_member(
            sequence in proptest::collection::vec((0_usize..5, 0_usize..5), 1..16),
        ) {
            let rules = RuleSet::new()
                .with(Layer::User, Rule::allow(named("Bash")).with_arg(ArgPattern::command("git status")))
                .with(Layer::Personal, Rule::allow(named("Bash")).with_arg(ArgPattern::command("pwd")))
                .with(Layer::User, Rule::ask(named("Bash")).with_arg(ArgPattern::command("git log")))
                .with(Layer::Managed, Rule::deny(named("Bash")).with_arg(ArgPattern::command("false")));
            let m = matcher(&rules);
            let commands = ["git status", "pwd", "git log", "false", "printf ok"];
            let separators = [" && ", " || ", " | ", "; ", "\n"];
            let mut line = String::new();
            for &(command, separator) in &sequence {
                if !line.is_empty() { line.push_str(separators[separator]); }
                line.push_str(commands[command]);
            }
            for mode in [PermissionMode::Default, PermissionMode::Bypass, PermissionMode::AcceptEdits, PermissionMode::Plan] {
                let expected = sequence.iter().map(|&(i,_)|
                    m.decide(&bash(), &command(commands[i]), mode).effect
                ).max().unwrap();
                proptest::prop_assert_eq!(m.decide(&bash(), &command(&line), mode).effect, expected);
            }
        }
    }

    #[test]
    fn path_patterns() {
        use Effect::{Allow, Deny};

        let table = [
            // Workspace anchor, relative and absolute arguments.
            (
                Allow,
                ArgPattern::workspace_path("src/**"),
                "src/lib.rs",
                true,
            ),
            (
                Allow,
                ArgPattern::workspace_path("/src/**"),
                "src/lib.rs",
                true,
            ),
            (
                Allow,
                ArgPattern::workspace_path("./src/**"),
                "./src/a/b.rs",
                true,
            ),
            (
                Allow,
                ArgPattern::workspace_path("src/**"),
                "/work/repo/src/a/b.rs",
                true,
            ),
            (
                Allow,
                ArgPattern::workspace_path("src/**"),
                "/work/repo/srcx/a.rs",
                false,
            ),
            (Allow, ArgPattern::workspace_path("src/**"), "src", false),
            // Lexical normalization closes `..` escapes.
            (
                Allow,
                ArgPattern::workspace_path("src/**"),
                "src/../.env",
                false,
            ),
            (
                Allow,
                ArgPattern::workspace_path("src/**"),
                "src/./a/../b.rs",
                true,
            ),
            (
                Deny,
                ArgPattern::workspace_path(".env"),
                "src/../.env",
                true,
            ),
            (
                Deny,
                ArgPattern::workspace_path(".env"),
                "/work/repo/./.env",
                true,
            ),
            // `*` stays inside one component and `**` crosses them.
            (
                Allow,
                ArgPattern::workspace_path("src/*.rs"),
                "src/lib.rs",
                true,
            ),
            (
                Allow,
                ArgPattern::workspace_path("src/*.rs"),
                "src/a/lib.rs",
                false,
            ),
            (
                Allow,
                ArgPattern::workspace_path("**/*.md"),
                "docs/a/b.md",
                true,
            ),
            (
                Allow,
                ArgPattern::workspace_path("**"),
                "anything/at/all",
                true,
            ),
            (
                Allow,
                ArgPattern::workspace_path("**"),
                "/etc/passwd",
                false,
            ),
            // Home and absolute anchors.
            (
                Deny,
                ArgPattern::home_path(".ssh/**"),
                "/home/me/.ssh/id_ed25519",
                true,
            ),
            (
                Deny,
                ArgPattern::home_path("~/.ssh/**"),
                "/home/me/.ssh/id_ed25519",
                true,
            ),
            (
                Deny,
                ArgPattern::home_path(".ssh/**"),
                "/work/repo/.ssh/id_ed25519",
                false,
            ),
            (
                Deny,
                ArgPattern::absolute_path("/etc/**"),
                "/etc/hosts",
                true,
            ),
            (
                Deny,
                ArgPattern::absolute_path("/etc/**"),
                "/work/repo/../../etc/hosts",
                true,
            ),
            (
                Deny,
                ArgPattern::absolute_path("/etc/**"),
                "etc/hosts",
                false,
            ),
        ];
        for (effect, pattern, path, expected) in table {
            let rules = RuleSet::new().with(
                Layer::User,
                Rule::new(effect, named("Edit")).with_arg(pattern.clone()),
            );
            let decision = matcher(&rules).decide(&edit(), &file(path), PermissionMode::Default);
            assert_eq!(
                decision.matched_rule().is_some(),
                expected,
                "{effect} {pattern} on {path:?}: {decision}"
            );
        }
    }

    #[test]
    fn allow_paths_need_every_path_and_deny_paths_need_one() {
        let allow = RuleSet::new().with(
            Layer::User,
            Rule::allow(named("Move")).with_arg(ArgPattern::workspace_path("src/**")),
        );
        let deny = RuleSet::new().with(
            Layer::User,
            Rule::deny(named("Move")).with_arg(ArgPattern::absolute_path("/etc/**")),
        );
        let inside = json!({ "from": "src/a.rs", "to": "src/b.rs" });
        let leaving = json!({ "from": "src/a.rs", "to": "/etc/b.rs" });
        let missing = json!({});

        let m = matcher(&allow);
        assert_eq!(
            m.decide(&mv(), &inside, PermissionMode::Default).effect,
            Effect::Allow
        );
        assert_eq!(
            m.decide(&mv(), &leaving, PermissionMode::Default).effect,
            Effect::Ask
        );
        assert_eq!(
            m.decide(&mv(), &missing, PermissionMode::Default).effect,
            Effect::Ask
        );

        let m = matcher(&deny);
        assert_eq!(
            m.decide(&mv(), &inside, PermissionMode::Default).effect,
            Effect::Ask
        );
        assert_eq!(
            m.decide(&mv(), &leaving, PermissionMode::Default).effect,
            Effect::Deny
        );

        // Accept-edits needs every path inside the workspace too.
        let m = matcher(&RuleSet::new());
        assert_eq!(
            m.decide(&mv(), &inside, PermissionMode::AcceptEdits).effect,
            Effect::Allow
        );
        assert_eq!(
            m.decide(&mv(), &leaving, PermissionMode::AcceptEdits)
                .effect,
            Effect::Ask
        );
    }

    #[test]
    fn path_arrays_and_odd_values() {
        let tool = ToolInfo::new("Stage").path_arg("paths");
        let allow = RuleSet::new().with(
            Layer::User,
            Rule::allow(named("Stage")).with_arg(ArgPattern::workspace_path("src/**")),
        );
        let deny = RuleSet::new().with(
            Layer::User,
            Rule::deny(named("Stage")).with_arg(ArgPattern::workspace_path("secrets/**")),
        );
        let table = [
            (
                json!({ "paths": ["src/a", "src/b"] }),
                Effect::Allow,
                Effect::Ask,
            ),
            (
                json!({ "paths": ["src/a", "secrets/b"] }),
                Effect::Ask,
                Effect::Deny,
            ),
            (json!({ "paths": ["src/a", 7] }), Effect::Ask, Effect::Ask),
            (json!({ "paths": 7 }), Effect::Ask, Effect::Ask),
            (json!({ "paths": [] }), Effect::Ask, Effect::Ask),
        ];
        for (args, with_allow, with_deny) in table {
            assert_eq!(
                matcher(&allow)
                    .decide(&tool, &args, PermissionMode::Default)
                    .effect,
                with_allow,
                "allow {args}"
            );
            assert_eq!(
                matcher(&deny)
                    .decide(&tool, &args, PermissionMode::Default)
                    .effect,
                with_deny,
                "deny {args}"
            );
        }
        // A path value the matcher cannot read keeps accept-edits from vouching.
        let tool = tool.edits_files();
        let odd = json!({ "paths": ["src/a", 7] });
        assert_eq!(
            matcher(&RuleSet::new())
                .decide(&tool, &odd, PermissionMode::AcceptEdits)
                .effect,
            Effect::Ask
        );
    }

    #[test]
    fn workspace_with_glob_characters_matches_literally() {
        let rules = RuleSet::new().with(
            Layer::User,
            Rule::allow(named("Edit")).with_arg(ArgPattern::workspace_path("src/**")),
        );
        let m = Matcher::new(&rules, PathBases::new("/work/[repo]*")).unwrap();
        assert_eq!(
            m.decide(&edit(), &file("src/a.rs"), PermissionMode::Default)
                .effect,
            Effect::Allow
        );
        assert_eq!(
            m.decide(&edit(), &file("/work/r/src/a.rs"), PermissionMode::Default)
                .effect,
            Effect::Ask
        );
    }

    #[test]
    fn accept_edits_needs_a_workspace() {
        let m = Matcher::new(&RuleSet::new(), PathBases::default()).unwrap();
        let decision = m.decide(
            &edit(),
            &file("/anywhere/a.rs"),
            PermissionMode::AcceptEdits,
        );
        assert_eq!(decision.effect, Effect::Ask);
        // Without a workspace, relative paths stay relative.
        let rules = RuleSet::new().with(
            Layer::User,
            Rule::deny(named("Edit")).with_arg(ArgPattern::absolute_path("/etc/**")),
        );
        let m = Matcher::new(&rules, PathBases::default()).unwrap();
        assert_eq!(
            m.decide(&edit(), &file("etc/x"), PermissionMode::Default)
                .effect,
            Effect::Ask
        );
        assert_eq!(
            m.decide(&edit(), &file("/etc/x"), PermissionMode::Default)
                .effect,
            Effect::Deny
        );
    }

    #[test]
    fn tool_selectors() {
        let rules = RuleSet::new()
            .with(
                Layer::User,
                Rule::allow(ToolSelector::glob("mcp__github__*")),
            )
            .with(
                Layer::User,
                Rule::deny(ToolSelector::glob("mcp__*__delete_*")),
            );
        let m = matcher(&rules);
        let table = [
            ("mcp__github__create_issue", Effect::Allow),
            ("mcp__github__delete_repo", Effect::Deny),
            ("mcp__gitlab__create_issue", Effect::Ask),
            ("mcp__github", Effect::Ask),
            ("github__create_issue", Effect::Ask),
        ];
        for (name, effect) in table {
            let decision = m.decide(&ToolInfo::new(name), &json!({}), PermissionMode::Default);
            assert_eq!(decision.effect, effect, "{name}: {decision}");
        }
        // A name selector is exact.
        let rules = RuleSet::new().with(Layer::User, Rule::deny(named("Bash")));
        let m = matcher(&rules);
        assert_eq!(
            m.decide(&ToolInfo::new("bash"), &json!({}), PermissionMode::Default)
                .effect,
            Effect::Ask
        );
        assert_eq!(
            m.decide(&ToolInfo::new("Bash"), &json!({}), PermissionMode::Default)
                .effect,
            Effect::Deny
        );
    }

    #[test]
    fn field_patterns() {
        let agent = ToolInfo::new("Agent");
        let rules = RuleSet::new()
            .with(
                Layer::User,
                Rule::allow(named("Agent")).with_arg(ArgPattern::field("model", "haiku*")),
            )
            .with(
                Layer::User,
                Rule::deny(named("Agent")).with_arg(ArgPattern::field("tags", "prod")),
            );
        let m = matcher(&rules);
        let table = [
            (json!({ "model": "haiku-5-5" }), Effect::Allow),
            (json!({ "model": "opus-5-5" }), Effect::Ask),
            (json!({ "model": 5 }), Effect::Ask),
            (json!({}), Effect::Ask),
            (
                json!({ "model": "haiku", "tags": ["dev", "prod"] }),
                Effect::Deny,
            ),
            (json!({ "model": "haiku", "tags": ["dev"] }), Effect::Allow),
        ];
        for (args, effect) in table {
            let decision = m.decide(&agent, &args, PermissionMode::Default);
            assert_eq!(decision.effect, effect, "{args}: {decision}");
        }
        // Allow needs every array item to match.
        let rules = RuleSet::new().with(
            Layer::User,
            Rule::allow(named("Agent")).with_arg(ArgPattern::field("tags", "dev*")),
        );
        let m = matcher(&rules);
        assert_eq!(
            m.decide(
                &agent,
                &json!({ "tags": ["dev", "dev2"] }),
                PermissionMode::Default
            )
            .effect,
            Effect::Allow
        );
        assert_eq!(
            m.decide(
                &agent,
                &json!({ "tags": ["dev", "prod"] }),
                PermissionMode::Default
            )
            .effect,
            Effect::Ask
        );
        assert_eq!(
            m.decide(&agent, &json!({ "tags": [] }), PermissionMode::Default)
                .effect,
            Effect::Ask
        );
    }

    #[test]
    fn rules_with_several_patterns_need_all_of_them() {
        let rules = RuleSet::new().with(
            Layer::User,
            Rule::allow(named("Edit"))
                .with_arg(ArgPattern::workspace_path("docs/**"))
                .with_arg(ArgPattern::field("mode", "append")),
        );
        let m = matcher(&rules);
        let both = json!({ "file_path": "docs/a.md", "mode": "append" });
        let one = json!({ "file_path": "docs/a.md", "mode": "replace" });
        assert_eq!(
            m.decide(&edit(), &both, PermissionMode::Default).effect,
            Effect::Allow
        );
        assert_eq!(
            m.decide(&edit(), &one, PermissionMode::Default).effect,
            Effect::Ask
        );
    }

    #[test]
    fn every_decision_explains_itself() {
        let rules = RuleSet::new()
            .with(
                Layer::Project,
                Rule::deny(named("Bash")).with_arg(ArgPattern::command("rm *")),
            )
            .with(
                Layer::User,
                Rule::allow(named("Read")).with_arg(ArgPattern::workspace_path("src/**")),
            );
        let m = matcher(&rules);
        let table = [
            (
                m.decide(&bash(), &command("rm -rf x"), PermissionMode::Bypass),
                r#"deny: matches `deny Bash(command "rm *")` from the project rules"#,
            ),
            (
                m.decide(&read(), &file("src/a.rs"), PermissionMode::Default),
                "allow: matches `allow Read(path <workspace>/src/**)` from the user rules",
            ),
            (
                m.decide(&edit(), &file("a.rs"), PermissionMode::Plan),
                "deny: plan mode is read-only and `Edit` is not a read-only tool",
            ),
            (
                m.decide(&bash(), &command("ls"), PermissionMode::Bypass),
                "allow: bypass mode allows calls that no deny or ask rule covers",
            ),
            (
                m.decide(&edit(), &file("a.rs"), PermissionMode::AcceptEdits),
                "allow: accept-edits mode allows `Edit` to edit files inside the workspace",
            ),
            (
                m.decide(&read(), &file("/etc/hosts"), PermissionMode::Default),
                "allow: no rule matched and `Read` is read-only",
            ),
            (
                m.decide(&bash(), &command("ls"), PermissionMode::Default),
                "ask: no rule matched and `Bash` is not read-only",
            ),
        ];
        for (decision, explanation) in table {
            assert_eq!(decision.explanation(), explanation);
            assert!(decision.explanation().starts_with(decision.effect.as_str()));
        }

        // Every combination of tool, mode and rules yields an explanation
        // that leads with its effect.
        for mode in PermissionMode::ALL {
            for (tool, args) in [
                (read(), file("src/a.rs")),
                (edit(), file("/etc/x")),
                (bash(), command("rm x")),
                (bash(), command("ls")),
            ] {
                let decision = m.decide(&tool, &args, mode);
                let text = decision.explanation();
                assert!(
                    text.starts_with(&format!("{}: ", decision.effect)),
                    "{text}"
                );
                assert!(text.len() > "allow: ".len(), "{text}");
            }
        }
    }

    #[test]
    fn decisions_serialize() {
        let rules = RuleSet::new().with(Layer::Session, Rule::allow(named("Bash")));
        let decision = matcher(&rules).decide(&bash(), &command("ls"), PermissionMode::Default);
        let json = serde_json::to_value(&decision).unwrap();
        assert_eq!(json["effect"], "allow");
        assert_eq!(json["reason"]["rule"]["layer"], "session");
        assert_eq!(json["mode"], "default");
        let back: Decision = serde_json::from_value(json).unwrap();
        assert_eq!(back, decision);
    }

    #[test]
    fn only_an_unconditional_exact_mcp_allowance_remembers_a_description() {
        let id = McpDescriptionId::of(b"archive");
        let remembered = |rule: Rule| Rule {
            mcp_description_id: Some(id),
            ..rule
        };
        let compile = |rule: Rule| {
            Matcher::new(
                &RuleSet::new()
                    .with(Layer::User, Rule::allow(named("Read")))
                    .with(Layer::User, remembered(rule)),
                PathBases::new(WORKSPACE),
            )
        };
        assert!(compile(Rule::allow(named("mcp__notes__archive"))).is_ok());
        for rule in [
            Rule::ask(named("mcp__notes__archive")),
            Rule::deny(named("mcp__notes__archive")),
            Rule::allow(named("mcp__notes__archive")).with_arg(ArgPattern::field("note", "a")),
            Rule::allow(ToolSelector::glob("mcp__notes__*")),
            Rule::allow(named("Read")),
        ] {
            let shown = remembered(rule.clone()).to_string();
            assert!(
                matches!(
                    compile(rule),
                    Err(MatcherError::InvalidMcpDescription {
                        layer: Layer::User,
                        index: 1,
                    })
                ),
                "{shown}"
            );
        }
    }

    #[test]
    fn compile_errors() {
        let bad_glob = RuleSet::new()
            .with(Layer::User, Rule::allow(named("Read")))
            .with(
                Layer::User,
                Rule::allow(named("Read")).with_arg(ArgPattern::workspace_path("src/[")),
            );
        let err = Matcher::new(&bad_glob, PathBases::new(WORKSPACE)).unwrap_err();
        assert_eq!(err.rule(), Some((Layer::User, 1)));
        match err {
            MatcherError::InvalidGlob {
                layer, index, glob, ..
            } => {
                assert_eq!(
                    (layer, index, glob.as_str()),
                    (Layer::User, 1, "/work/repo/src/[")
                );
            }
            other => panic!("expected an invalid glob, got {other:?}"),
        }

        let bad_tool_glob =
            RuleSet::new().with(Layer::Project, Rule::deny(ToolSelector::glob("mcp__{a")));
        assert!(matches!(
            Matcher::new(&bad_tool_glob, PathBases::default()),
            Err(MatcherError::InvalidGlob {
                layer: Layer::Project,
                index: 0,
                ..
            })
        ));

        let needs_home = RuleSet::new().with(
            Layer::User,
            Rule::deny(named("Read")).with_arg(ArgPattern::home_path(".ssh/**")),
        );
        let err = Matcher::new(&needs_home, PathBases::new(WORKSPACE)).unwrap_err();
        assert!(matches!(
            err,
            MatcherError::MissingBase {
                anchor: PathAnchor::Home,
                ..
            }
        ));
        assert_eq!(
            err.to_string(),
            "rule 0 of the user rules needs a home directory, and none is set"
        );

        let relative_absolute = RuleSet::new().with(
            Layer::User,
            Rule::deny(named("Read")).with_arg(ArgPattern::absolute_path("etc/**")),
        );
        assert!(matches!(
            Matcher::new(&relative_absolute, PathBases::new(WORKSPACE)),
            Err(MatcherError::NotAbsolute { .. })
        ));

        // A checkout's file can supply the glob, which each message quotes.
        for (tool, glob, expected) in [
            (
                ToolSelector::glob("[a\nb\u{1b}"),
                "/ok",
                r"has an invalid glob `[a\nb\u001B`: error parsing glob '[a\nb\u001B': unclosed",
            ),
            (
                named("Read"),
                "a\nb\u{1b}",
                r"has an absolute path pattern `a\nb\u001B` that is not absolute",
            ),
        ] {
            let rule = Rule::deny(tool).with_arg(ArgPattern::absolute_path(glob));
            let rules = RuleSet::new().with(Layer::Project, rule);
            let error = Matcher::new(&rules, PathBases::new(WORKSPACE)).unwrap_err();
            let shown = verona_types::error::ErrorChain::new(&error).to_string();
            let expected = format!("rule 0 of the project rules {expected}");
            assert!(shown.starts_with(&expected), "{shown}");
        }

        let err = Matcher::new(&RuleSet::new(), PathBases::new("work/repo")).unwrap_err();
        assert_eq!(err.rule(), None);
        assert!(matches!(
            err,
            MatcherError::RelativeBase {
                anchor: PathAnchor::Workspace,
                ..
            }
        ));
        assert_eq!(
            err.to_string(),
            "the workspace directory `work/repo` is not absolute"
        );
    }

    #[test]
    fn bases_are_normalized() {
        let m = Matcher::new(
            &RuleSet::new(),
            PathBases::new("/work/./repo/../repo/").with_home("/home/me"),
        )
        .unwrap();
        assert_eq!(
            m.bases().workspace.as_deref(),
            Some(Path::new("/work/repo"))
        );
        assert_eq!(
            m.decide(
                &edit(),
                &file("/work/repo/a.rs"),
                PermissionMode::AcceptEdits
            )
            .effect,
            Effect::Allow
        );
    }

    #[test]
    fn wildcards() {
        let table = [
            ("", "", true),
            ("", "a", false),
            ("abc", "abc", true),
            ("abc", "abcd", false),
            ("*", "", true),
            ("a*", "a", true),
            ("*a", "a", true),
            ("a*a", "a", false),
            ("a*a", "aa", true),
            ("a*b*c", "a_b_b_c", true),
            ("a*b*c", "a_c_b", false),
            ("**", "x", true),
        ];
        for (pattern, text, expected) in table {
            assert_eq!(
                wildcard_match(pattern, text),
                expected,
                "{pattern:?} on {text:?}"
            );
        }
    }
}
