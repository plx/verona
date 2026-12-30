//! Permission rules and layered rule sets. Owned by #66 (Permission rules,
//! modes, and matcher).
//!
//! A [`Rule`] pairs an [`Effect`] with a [`ToolSelector`] and optional
//! [`ArgPattern`]s. A [`RuleSet`] holds rules by [`Layer`] together with the
//! managed [`Ceiling`]. These types are plain data: they serialize for
//! configuration and the journal, and [`crate::matcher::Matcher`] compiles
//! them for matching.
//!
//! [`crate::claude`] imports supported Claude Code strings. For example,
//! `Bash(git:*)` names Verona's `shell` tool with the command pattern
//! `git *`, and `mcp__github__*` selects the server's registered tools.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use verona_types::McpDescriptionId;

/// What a rule, or a decision, says about a tool call.
///
/// Effects are ordered by strictness, so `Allow < Ask < Deny`. When rules
/// with different effects match the same call, the strictest one wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Effect {
    /// Run the call without asking.
    Allow,
    /// Ask the user before running the call.
    Ask,
    /// Refuse the call.
    Deny,
}

impl Effect {
    /// The effect's name as it appears in configuration and explanations.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Effect::Allow => "allow",
            Effect::Ask => "ask",
            Effect::Deny => "deny",
        }
    }
}

impl fmt::Display for Effect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which tools a rule applies to.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolSelector {
    /// Exactly one tool, by its full name.
    Name(String),
    /// Every tool whose full name matches a glob, such as `mcp__github__*`
    /// for one namespace or `*` for every tool. `*` matches any text.
    Glob(String),
}

impl ToolSelector {
    /// Select one tool by its full name.
    #[must_use]
    pub fn name(name: impl Into<String>) -> Self {
        ToolSelector::Name(name.into())
    }

    /// Select every tool whose name matches `glob`.
    #[must_use]
    pub fn glob(glob: impl Into<String>) -> Self {
        ToolSelector::Glob(glob.into())
    }
}

impl fmt::Display for ToolSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ToolSelector::Name(name) | ToolSelector::Glob(name) => f.write_str(name),
        }
    }
}

/// The directory a [`PathPattern`] is relative to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PathAnchor {
    /// The glob is an absolute path. Claude Code writes these as `//path`.
    Absolute,
    /// The glob is relative to the workspace root. Claude Code writes these
    /// as `/path`, relative to the project, or `./path`.
    Workspace,
    /// The glob is relative to the user's home directory. Claude Code writes
    /// these as `~/path`, and a leading `~/` in the glob is accepted.
    Home,
}

impl PathAnchor {
    /// The anchor's name as it appears in configuration and explanations.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            PathAnchor::Absolute => "absolute",
            PathAnchor::Workspace => "workspace",
            PathAnchor::Home => "home",
        }
    }
}

impl fmt::Display for PathAnchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A glob over the paths a tool call touches.
///
/// The glob uses [`globset`] syntax with `/` as a literal separator: `*` and
/// `?` stay inside one path component, `**` crosses components, and
/// `src/**` matches everything inside `src` but not `src` itself.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathPattern {
    /// The directory the glob is relative to.
    pub anchor: PathAnchor,
    /// The glob itself.
    pub glob: String,
}

impl PathPattern {
    /// The glob relative to its anchor directory, without a leading `./` or
    /// `/`, or for a home pattern a leading `~/`. An absolute pattern's glob
    /// is returned unchanged.
    #[must_use]
    pub fn relative_glob(&self) -> &str {
        let glob = self.glob.as_str();
        let glob = match self.anchor {
            PathAnchor::Absolute => return glob,
            PathAnchor::Home => glob.strip_prefix("~/").unwrap_or(glob),
            PathAnchor::Workspace => glob,
        };
        glob.trim_start_matches("./").trim_start_matches('/')
    }
}

impl fmt::Display for PathPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let glob = self.relative_glob();
        match self.anchor {
            PathAnchor::Absolute => f.write_str(glob),
            PathAnchor::Workspace => write!(f, "<workspace>/{glob}"),
            PathAnchor::Home => write!(f, "~/{glob}"),
        }
    }
}

/// A condition on a tool call's arguments.
///
/// Patterns apply to the arguments that [`crate::matcher::ToolInfo`]
/// declares, so a rule can say "paths under `src`" without naming the field
/// each tool uses for its path.
///
/// An allow rule must cover the whole call: every path the call touches must
/// match, and a command must be a single simple command. A deny or ask rule
/// needs to cover only part of it: one matching path, or one matching
/// command in a chain, is enough.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum ArgPattern {
    /// Exact HTTP(S) host or `*.example.org` subdomain of a web fetch.
    Domain(String),
    /// The paths the call touches match a glob.
    Path(PathPattern),
    /// The call's command line matches a wildcard pattern.
    ///
    /// `*` matches any text, spaces included, and a pattern without `*`
    /// matches one exact command. A pattern that ends in ` *` and has no
    /// other `*` also matches the bare command, so `git *` matches `git` and
    /// `git status` but not `gitk`.
    ///
    /// Each member of a shell chain is matched separately after quote
    /// removal. Literal word boundaries are significant. An allow rule
    /// requires a parsed command. Deny and ask rules also check the
    /// original spelling of opaque input.
    Command(String),
    /// A named top-level argument matches a wildcard pattern, with `*`
    /// matching any text. Only string values match.
    Field {
        /// The argument's name.
        name: String,
        /// The wildcard pattern.
        pattern: String,
    },
}

impl ArgPattern {
    /// Paths matching `glob` relative to the workspace root.
    #[must_use]
    pub fn workspace_path(glob: impl Into<String>) -> Self {
        ArgPattern::Path(PathPattern {
            anchor: PathAnchor::Workspace,
            glob: glob.into(),
        })
    }

    /// Paths matching `glob` relative to the home directory.
    #[must_use]
    pub fn home_path(glob: impl Into<String>) -> Self {
        ArgPattern::Path(PathPattern {
            anchor: PathAnchor::Home,
            glob: glob.into(),
        })
    }

    /// Paths matching the absolute glob `glob`.
    #[must_use]
    pub fn absolute_path(glob: impl Into<String>) -> Self {
        ArgPattern::Path(PathPattern {
            anchor: PathAnchor::Absolute,
            glob: glob.into(),
        })
    }

    /// A command line matching the wildcard `pattern`.
    #[must_use]
    pub fn command(pattern: impl Into<String>) -> Self {
        ArgPattern::Command(pattern.into())
    }

    /// The argument `name` matching the wildcard `pattern`.
    #[must_use]
    pub fn field(name: impl Into<String>, pattern: impl Into<String>) -> Self {
        ArgPattern::Field {
            name: name.into(),
            pattern: pattern.into(),
        }
    }
}

impl fmt::Display for ArgPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[expect(
            clippy::use_debug,
            reason = "`Debug` quotes and escapes the pattern, which can hold any text"
        )]
        match self {
            ArgPattern::Domain(domain) => write!(f, "domain {domain}"),
            ArgPattern::Path(path) => write!(f, "path {path}"),
            ArgPattern::Command(pattern) => write!(f, "command {pattern:?}"),
            ArgPattern::Field { name, pattern } => write!(f, "{name} {pattern:?}"),
        }
    }
}

/// A sample tool call for checking a permission rule when loading it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExampleCall {
    /// Full registered tool name.
    pub tool: String,
    /// Arguments as they would be sent to the tool.
    pub args: serde_json::Value,
    /// Which argument holds the Bash-compatible command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_arg: Option<String>,
    /// Which arguments hold paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_args: Vec<String>,
}

/// Calls a rule should cover or exclude. A failed example prevents the
/// matcher from installing the rule set.
#[derive(Debug, Clone, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleExamples {
    /// Calls the rule must cover.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<ExampleCall>,
    /// Calls the rule must exclude.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_matches: Vec<ExampleCall>,
}

impl RuleExamples {
    fn is_empty(&self) -> bool {
        self.matches.is_empty() && self.not_matches.is_empty()
    }
}

/// One permission rule: an effect, the tools it covers, and optional
/// argument patterns that must all match.
///
/// A rule without argument patterns covers every call to the selected tools,
/// except that opaque shell commands are always excluded from allow rules.
///
/// Reading a rule therefore rejects a field it does not know, in the rule and
/// in each of its parts (#1227). To ignore a misspelled `args`, or a condition
/// that a newer version stored, would let an allow rule cover more calls than
/// its author chose.
///
/// ```
/// use verona_permissions::rule::Rule;
///
/// let stored = r#"{"effect":"allow","tool":{"name":"shell"},"arg":[{"command":"git status"}]}"#;
/// let error = serde_json::from_str::<Rule>(stored).unwrap_err();
/// assert!(error.to_string().starts_with("unknown field `arg`"));
/// assert!(serde_json::from_str::<Rule>(&stored.replace("arg", "args")).is_ok());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// What the rule says about the calls it covers.
    pub effect: Effect,
    /// The tools the rule covers.
    pub tool: ToolSelector,
    /// Restrict this ask or deny rule to requests containing untrusted evidence.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub when_untrusted: bool,
    /// A remembered MCP allowance applies only to this exact host-observed
    /// description fingerprint (#248). This is never a call argument.
    /// Reading a rule rejects an id that is not 64 lowercase hex digits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_description_id: Option<McpDescriptionId>,
    /// Conditions on the arguments. All of them must match.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<ArgPattern>,
    /// Optional self-tests evaluated with the same matcher as live calls.
    #[serde(default, skip_serializing_if = "RuleExamples::is_empty")]
    pub examples: RuleExamples,
}

impl Rule {
    /// A rule with no argument patterns.
    #[must_use]
    pub fn new(effect: Effect, tool: ToolSelector) -> Self {
        Rule {
            effect,
            tool,
            when_untrusted: false,
            mcp_description_id: None,
            args: Vec::new(),
            examples: RuleExamples::default(),
        }
    }

    /// An allow rule for every call to `tool`.
    #[must_use]
    pub fn allow(tool: ToolSelector) -> Self {
        Rule::new(Effect::Allow, tool)
    }

    /// An ask rule for every call to `tool`.
    #[must_use]
    pub fn ask(tool: ToolSelector) -> Self {
        Rule::new(Effect::Ask, tool)
    }

    /// A deny rule for every call to `tool`.
    #[must_use]
    pub fn deny(tool: ToolSelector) -> Self {
        Rule::new(Effect::Deny, tool)
    }

    /// Apply this restriction only in the presence of untrusted observations.
    /// The matcher rejects the condition on an allow rule.
    #[must_use]
    pub fn when_untrusted(mut self) -> Self {
        self.when_untrusted = true;
        self
    }

    /// Add an argument pattern that must also match.
    #[must_use]
    pub fn with_arg(mut self, pattern: ArgPattern) -> Self {
        self.args.push(pattern);
        self
    }
}

impl fmt::Display for Rule {
    /// Formats as `effect Tool(pattern, pattern)`, for example
    /// `deny Bash(command "rm *")`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.effect, self.tool)?;
        if let Some((first, rest)) = self.args.split_first() {
            write!(f, "({first}")?;
            for pattern in rest {
                write!(f, ", {pattern}")?;
            }
            f.write_str(")")?;
        }
        if self.when_untrusted {
            f.write_str(" with untrusted observations in context")?;
        }
        if let Some(id) = &self.mcp_description_id {
            write!(f, " for MCP description {id}")?;
        }
        Ok(())
    }
}

/// Where a rule came from.
///
/// Layers never change which effect wins: deny beats ask beats allow
/// whatever layer each rule sits in. The layer order, from first to last as
/// declared here, only picks which rule a decision cites when several rules
/// with the winning effect match. Only the [`Layer::Managed`] layer is
/// special, through the [`Ceiling`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Layer {
    /// Policy set by an administrator. The [`Ceiling`] belongs to this layer.
    ///
    /// The `verona` CLI has no managed settings source and never produces
    /// this layer. Managed rules apply only when a host that embeds Verona
    /// adds them to the [`RuleSet`] it passes through
    /// `SchedulerConfig::rules`. Managed policy is tracked in #138.
    Managed,
    /// Rules given on the command line for one run.
    Flags,
    /// Rules remembered from approvals in this session.
    Session,
    /// The project's local, uncommitted configuration, for one checkout.
    Local,
    /// The person's own configuration for this project, kept outside it and
    /// shared by every worktree of it. Rules remembered "for this project"
    /// land here.
    Personal,
    /// The project's shared configuration.
    Project,
    /// The user's own configuration.
    User,
    /// Rules Verona ships with.
    Builtin,
}

impl Layer {
    /// Every layer, in citation order.
    pub const ALL: [Layer; 8] = [
        Layer::Managed,
        Layer::Flags,
        Layer::Session,
        Layer::Local,
        Layer::Personal,
        Layer::Project,
        Layer::User,
        Layer::Builtin,
    ];

    /// The layer's name as it appears in configuration and explanations.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Layer::Managed => "managed",
            Layer::Flags => "flags",
            Layer::Session => "session",
            Layer::Local => "local",
            Layer::Personal => "personal",
            Layer::Project => "project",
            Layer::User => "user",
            Layer::Builtin => "builtin",
        }
    }
}

impl fmt::Display for Layer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Limits that managed policy places on every other layer.
///
/// Only managed configuration should set the ceiling. Lower layers can
/// still add deny and ask rules, because those only tighten.
///
/// The `verona` CLI has no managed settings source and never sets a
/// ceiling. A ceiling applies only when a host that embeds Verona sets it
/// with [`RuleSet::set_ceiling`] or [`RuleSet::with_ceiling`] and passes the
/// rule set through `SchedulerConfig::rules`. Managed policy is tracked in
/// #138.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Ceiling {
    /// Treat [`verona_types::PermissionMode::Bypass`] as
    /// [`verona_types::PermissionMode::Default`].
    #[serde(default)]
    pub disable_bypass: bool,
    /// Ignore allow rules from every layer except [`Layer::Managed`].
    #[serde(default)]
    pub managed_allow_only: bool,
}

/// Rules from every layer, plus the managed ceiling.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RuleSet {
    #[serde(default)]
    layers: BTreeMap<Layer, Vec<Rule>>,
    #[serde(default)]
    ceiling: Ceiling,
}

impl RuleSet {
    /// An empty rule set with no ceiling.
    #[must_use]
    pub fn new() -> Self {
        RuleSet::default()
    }

    /// Append `rule` to `layer`.
    pub fn push(&mut self, layer: Layer, rule: Rule) {
        self.layers.entry(layer).or_default().push(rule);
    }

    /// Append `rule` to `layer`, builder style.
    #[must_use]
    pub fn with(mut self, layer: Layer, rule: Rule) -> Self {
        self.push(layer, rule);
        self
    }

    /// Replace every rule in `layer`, for example after reloading a file.
    pub fn replace_layer(&mut self, layer: Layer, rules: Vec<Rule>) {
        if rules.is_empty() {
            self.layers.remove(&layer);
        } else {
            self.layers.insert(layer, rules);
        }
    }

    /// The rules in `layer`, in the order they were added.
    #[must_use]
    pub fn layer(&self, layer: Layer) -> &[Rule] {
        self.layers.get(&layer).map_or(&[], Vec::as_slice)
    }

    /// Every rule with its layer and its index within that layer, in
    /// citation order.
    pub fn iter(&self) -> impl Iterator<Item = (Layer, usize, &Rule)> {
        self.layers.iter().flat_map(|(layer, rules)| {
            rules
                .iter()
                .enumerate()
                .map(move |(index, rule)| (*layer, index, rule))
        })
    }

    /// The number of rules across every layer.
    #[must_use]
    pub fn len(&self) -> usize {
        self.layers.values().map(Vec::len).sum()
    }

    /// Whether no layer has a rule.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The managed ceiling.
    #[must_use]
    pub fn ceiling(&self) -> Ceiling {
        self.ceiling
    }

    /// Set the managed ceiling.
    pub fn set_ceiling(&mut self, ceiling: Ceiling) {
        self.ceiling = ceiling;
    }

    /// Set the managed ceiling, builder style.
    #[must_use]
    pub fn with_ceiling(mut self, ceiling: Ceiling) -> Self {
        self.ceiling = ceiling;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effects_order_by_strictness() {
        assert!(Effect::Allow < Effect::Ask);
        assert!(Effect::Ask < Effect::Deny);
        assert_eq!(
            [Effect::Ask, Effect::Deny, Effect::Allow].into_iter().max(),
            Some(Effect::Deny)
        );
    }

    #[test]
    fn rules_display_compactly() {
        let rule = Rule::deny(ToolSelector::name("Bash")).with_arg(ArgPattern::command("rm *"));
        assert_eq!(rule.to_string(), r#"deny Bash(command "rm *")"#);

        let rule = Rule::allow(ToolSelector::name("Edit"))
            .with_arg(ArgPattern::workspace_path("./src/**"))
            .with_arg(ArgPattern::field("mode", "append"));
        assert_eq!(
            rule.to_string(),
            r#"allow Edit(path <workspace>/src/**, mode "append")"#
        );

        let rule = Rule::ask(ToolSelector::glob("mcp__github__*"));
        assert_eq!(rule.to_string(), "ask mcp__github__*");

        let rule =
            Rule::deny(ToolSelector::name("Read")).with_arg(ArgPattern::home_path(".ssh/**"));
        assert_eq!(rule.to_string(), "deny Read(path ~/.ssh/**)");
        let rule =
            Rule::deny(ToolSelector::name("Read")).with_arg(ArgPattern::home_path("~/.ssh/**"));
        assert_eq!(rule.to_string(), "deny Read(path ~/.ssh/**)");
        let rule = Rule::deny(ToolSelector::name("Read"))
            .with_arg(ArgPattern::absolute_path("/etc/**"))
            .with_arg(ArgPattern::workspace_path("/.env"));
        assert_eq!(
            rule.to_string(),
            "deny Read(path /etc/**, path <workspace>/.env)"
        );
    }

    #[test]
    fn rule_sets_iterate_in_citation_order() {
        let set = RuleSet::new()
            .with(Layer::User, Rule::allow(ToolSelector::name("a")))
            .with(Layer::Managed, Rule::deny(ToolSelector::name("b")))
            .with(Layer::User, Rule::ask(ToolSelector::name("c")))
            .with(Layer::Session, Rule::allow(ToolSelector::name("d")));
        let order: Vec<_> = set
            .iter()
            .map(|(layer, index, rule)| (layer, index, rule.tool.to_string()))
            .collect();
        assert_eq!(
            order,
            [
                (Layer::Managed, 0, "b".to_owned()),
                (Layer::Session, 0, "d".to_owned()),
                (Layer::User, 0, "a".to_owned()),
                (Layer::User, 1, "c".to_owned()),
            ]
        );
        assert_eq!(set.len(), 4);
        assert_eq!(set.layer(Layer::User).len(), 2);
        assert_eq!(set.layer(Layer::Project), []);
        assert_eq!(Layer::ALL.to_vec(), {
            let mut sorted = Layer::ALL.to_vec();
            sorted.sort();
            sorted
        });
    }

    #[test]
    fn replacing_a_layer_drops_its_old_rules() {
        let mut set = RuleSet::new().with(Layer::Project, Rule::allow(ToolSelector::name("a")));
        set.replace_layer(Layer::Project, vec![Rule::deny(ToolSelector::name("b"))]);
        assert_eq!(
            set.layer(Layer::Project),
            [Rule::deny(ToolSelector::name("b"))]
        );
        set.replace_layer(Layer::Project, Vec::new());
        assert!(set.is_empty());
    }

    #[test]
    fn rule_sets_round_trip_through_json() {
        let set = RuleSet::new()
            .with(
                Layer::Project,
                Rule::allow(ToolSelector::name("Bash")).with_arg(ArgPattern::command("git *")),
            )
            .with(
                Layer::Managed,
                Rule::deny(ToolSelector::glob("mcp__*"))
                    .with_arg(ArgPattern::absolute_path("/etc/**"))
                    .with_arg(ArgPattern::field("method", "DELETE")),
            )
            .with_ceiling(Ceiling {
                disable_bypass: true,
                managed_allow_only: false,
            });
        let json = serde_json::to_value(&set).unwrap();
        assert_eq!(
            json["layers"]["project"][0],
            serde_json::json!({
                "effect": "allow",
                "tool": { "name": "Bash" },
                "args": [{ "command": "git *" }],
            })
        );
        assert_eq!(
            json["layers"]["managed"][0]["args"][0],
            serde_json::json!({ "path": { "anchor": "absolute", "glob": "/etc/**" } })
        );
        let back: RuleSet = serde_json::from_value(json).unwrap();
        assert_eq!(back, set);
    }

    /// A remembered MCP grant as a session's journal holds it, in the JSON
    /// that the code before #761 wrote.
    const STORED_GRANT: &str = r#"{"effect":"allow","tool":{"name":"mcp__notes__archive"},"mcp_description_id":"1ff28929422717d74e648482a67b31b423e83858609e2ae1aef3ab9f77066c5b"}"#;

    #[test]
    fn a_stored_mcp_grant_reads_and_writes_the_same_json() {
        let rule: Rule = serde_json::from_str(STORED_GRANT).unwrap();
        let id = rule
            .mcp_description_id
            .expect("the grant names a description");
        assert_eq!(id, McpDescriptionId::of(b"archive"));
        assert_eq!(serde_json::to_string(&rule).unwrap(), STORED_GRANT);
        assert_eq!(
            rule.to_string(),
            format!("allow mcp__notes__archive for MCP description {id}")
        );
    }

    #[test]
    fn a_malformed_mcp_description_id_fails_when_the_rule_is_read() {
        let hex = McpDescriptionId::of(b"archive").to_string();
        for bad in [
            hex[..63].to_owned(),
            format!("{hex}0"),
            hex.to_uppercase(),
            format!("{}g", &hex[..63]),
            format!("blake3:{hex}"),
        ] {
            let json = STORED_GRANT.replace(&hex, &bad);
            let error = serde_json::from_str::<Rule>(&json).unwrap_err();
            assert!(
                error.to_string().starts_with(&format!(
                    "not an MCP description id: invalid digest {bad:?}"
                )),
                "{error}"
            );
        }
    }

    #[test]
    fn an_unknown_field_in_a_rule_or_a_part_of_one_is_an_error() {
        let read = |text: &str| serde_json::from_str::<Rule>(text);
        // Each case is a whole rule once its unknown field is taken out.
        for (field, rest, text) in [
            (
                "arg",
                r#","arg":[{"command":"git status"}]"#,
                r#"{"effect":"allow","tool":{"name":"shell"},"arg":[{"command":"git status"}]}"#,
            ),
            (
                "exact",
                r#","exact":true"#,
                r#"{"effect":"allow","tool":{"name":"edit"},"args":[{"path":{"anchor":"home","glob":"notes/**","exact":true}}]}"#,
            ),
            (
                "exact",
                r#","exact":true"#,
                r#"{"effect":"allow","tool":{"name":"edit"},"args":[{"field":{"name":"mode","pattern":"append","exact":true}}]}"#,
            ),
            (
                "not_match",
                r#","not_match":[]"#,
                r#"{"effect":"allow","tool":{"name":"shell"},"examples":{"matches":[],"not_match":[]}}"#,
            ),
            (
                "command",
                r#","command":"command""#,
                r#"{"effect":"allow","tool":{"name":"shell"},"examples":{"not_matches":[{"tool":"shell","args":{},"command":"command"}]}}"#,
            ),
        ] {
            let error = read(text).unwrap_err().to_string();
            assert!(
                error.starts_with(&format!("unknown field `{field}`")),
                "{text}: {error}"
            );
            assert_eq!(text.matches(rest).count(), 1, "{text}");
            read(&text.replace(rest, "")).unwrap();
        }
        // A selector and an argument pattern name exactly one kind.
        for text in [
            r#"{"effect":"allow","tool":{"names":"shell"}}"#,
            r#"{"effect":"allow","tool":{"name":"shell","glob":"*"}}"#,
            r#"{"effect":"allow","tool":{"name":"shell"},"args":[{"cmd":"git status"}]}"#,
            r#"{"effect":"allow","tool":{"name":"shell"},"args":[{"command":"*","domain":"example.org"}]}"#,
        ] {
            read(text).unwrap_err();
        }
    }

    #[test]
    fn missing_fields_take_defaults() {
        let rule: Rule =
            serde_json::from_str(r#"{ "effect": "ask", "tool": { "glob": "*" } }"#).unwrap();
        assert_eq!(rule, Rule::ask(ToolSelector::glob("*")));
        let set: RuleSet = serde_json::from_str("{}").unwrap();
        assert_eq!(set, RuleSet::new());
        assert_eq!(set.ceiling(), Ceiling::default());
    }
}
