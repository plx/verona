//! Asking a person about a tool call and remembering the answer. Owned by #85
//! (Approval flow).
//!
//! When [`Matcher::decide`] answers [`Effect::Ask`], the engine builds an
//! [`ApprovalRequest`] and hands it to an [`ApprovalFlow`]. The flow puts the
//! question to the client's [`Approver`] and returns an [`ApprovalOutcome`]:
//! allowed once, allowed and remembered, or denied with a message.
//!
//! # Defaults and timeouts
//!
//! When no person answers, the flow falls back to denying the call. A flow
//! with no approver is headless and denies every request without asking. An
//! interactive flow denies when the approver takes longer than
//! [`ApprovalConfig::timeout`] or reports that it cannot answer. A fallback
//! denial says why no one answered and never remembers anything, so only an
//! explicit answer can allow a call. Hosts read the timeout from
//! `permissions.approval_timeout_ms` with [`ApprovalConfig::from_config`].
//!
//! # Remembering
//!
//! Each request carries a suggested allow rule that covers the call exactly:
//! its command line, the paths it touches, or for a tool with neither, the
//! tool itself. For MCP the suggestion also names the approved description
//! fingerprint. The suggestion is checked against a matcher before it is
//! offered, so a remembered rule always allows the next identical call.
//! There is no suggestion, and so nothing to remember, when no rule could do
//! that:
//!
//! - an ask rule caused the question, and ask beats allow;
//! - managed policy ignores allow rules from other layers;
//! - the command contains `*`, which a command pattern reads as a wildcard,
//!   so the rule would allow more than the person saw;
//! - the command has shell syntax such as `&&` or `|`, which allow rules
//!   never cover;
//! - the tool declares path arguments but the call names no path, or names
//!   one that is not a string.
//!
//! When the person allows and remembers, the outcome carries a
//! [`RememberedRule`]. The flow does not store it. The caller adds it to its
//! [`RuleSet`], persists it with [`crate::remember::ApprovalFiles`] and records it.
//!
//! "Remember for this project", [`RememberScope::Project`], keeps the rule in
//! the person's own settings for the project ([`Layer::Personal`]), which
//! every worktree of the project shares and which are never committed.
//! Changing the project's shared configuration, which everyone who works on
//! the project gets, takes the explicit [`RememberScope::SharedProject`].
//!
//! # Example
//!
//! ```
//! use std::sync::Arc;
//!
//! use async_trait::async_trait;
//! use serde_json::json;
//! use verona_permissions::approval::{
//!     ApprovalConfig, ApprovalDecision, ApprovalFlow, ApprovalRequest, Approver,
//!     ApproverUnavailable, RememberScope,
//! };
//! use verona_permissions::matcher::{Matcher, PathBases, ToolInfo};
//! use verona_types::PermissionMode;
//! use verona_permissions::rule::{Effect, RuleSet};
//!
//! /// A client that always says "yes, and don't ask again this session".
//! #[derive(Debug)]
//! struct Yes;
//!
//! #[async_trait]
//! impl Approver for Yes {
//!     async fn approve(
//!         &self,
//!         _request: &ApprovalRequest,
//!     ) -> Result<ApprovalDecision, ApproverUnavailable> {
//!         Ok(ApprovalDecision::AllowAndRemember { scope: RememberScope::Session })
//!     }
//! }
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> Result<(), verona_permissions::matcher::MatcherError> {
//! let mut rules = RuleSet::new();
//! let bases = PathBases::new("/work/repo");
//! let bash = ToolInfo::new("Bash").command_arg("command");
//! let call = json!({ "command": "cargo test" });
//!
//! let matcher = Matcher::new(&rules, bases.clone())?;
//! let decision = matcher.decide(&bash, &call, PermissionMode::Default);
//! assert_eq!(decision.effect, Effect::Ask);
//!
//! let request = ApprovalRequest::new("call-1", &bash, &call, &decision, &matcher);
//! let flow = ApprovalFlow::interactive(ApprovalConfig::default(), Arc::new(Yes));
//! let outcome = flow.ask(&request).await;
//! assert!(outcome.is_allowed());
//!
//! let remembered = outcome.remembered.expect("the person chose to remember");
//! assert_eq!(remembered.rule.to_string(), r#"allow Bash(command "cargo test")"#);
//! remembered.apply(&mut rules);
//!
//! let matcher = Matcher::new(&rules, bases)?;
//! assert_eq!(matcher.decide(&bash, &call, PermissionMode::Default).effect, Effect::Allow);
//! # Ok(())
//! # }
//! ```

use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_config::{load::Config, schema::PERMISSIONS};

use crate::matcher::{Decision, Matcher, Reason, ToolInfo};
use crate::rule::{
    ArgPattern, Effect, Layer, PathAnchor, PathPattern, Rule, RuleSet, ToolSelector,
};

/// The longest an [`ApprovalRequest::summary`] of generic arguments gets, in
/// characters, before it is cut short. Commands and paths are never cut.
pub const MAX_SUMMARY_CHARS: usize = 200;

/// Identifies one approval request, usually the id of the tool call it is
/// about.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ApprovalId(String);

impl ApprovalId {
    /// An id from any string.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        ApprovalId(id.into())
    }

    /// The id as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<String> for ApprovalId {
    fn from(id: String) -> Self {
        ApprovalId(id)
    }
}

impl From<&str> for ApprovalId {
    fn from(id: &str) -> Self {
        ApprovalId(id.to_owned())
    }
}

impl fmt::Display for ApprovalId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The question a client shows a person about one tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    /// Which request this is. The outcome carries the same id.
    pub id: ApprovalId,
    /// The full name of the tool the call is for.
    pub tool: String,
    /// What the call does, in brief: its command line, the paths it touches,
    /// or its arguments as compact JSON. See [`summarize_args`].
    pub summary: String,
    /// Why the matcher asked.
    pub reason: Reason,
    /// The matcher's explanation of the decision, such as
    /// ``ask: no rule matched and `Bash` is not read-only``.
    pub explanation: String,
    /// The allow rule that remembering would add. It allows the next
    /// identical call. `None` when no rule could, and then the client should
    /// offer only allow once and deny. See [`suggest_rule`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_rule: Option<Rule>,
}

impl ApprovalRequest {
    /// The request for a call to `tool` with `args` that `matcher` decided
    /// as `decision`.
    #[must_use]
    pub fn new(
        id: impl Into<ApprovalId>,
        tool: &ToolInfo,
        args: &Value,
        decision: &Decision,
        matcher: &Matcher,
    ) -> Self {
        let mut summary = summarize_args(tool, args);
        let mut reason = decision.reason.clone();
        if let Some(description) = &tool.mcp_description {
            if matcher.mcp_description_changed(tool) {
                reason = Reason::McpDescriptionChanged;
                summary.insert_str(0, "MCP description changed. Re-approval required. ");
            }
            // Escape newlines and control characters in server-controlled text.
            let _ = write!(summary, "\n{:?}", description.text);
        }
        ApprovalRequest {
            id: id.into(),
            tool: tool.name.clone(),
            summary,
            reason,
            explanation: decision.explanation(),
            suggested_rule: suggest_rule(matcher, tool, args, decision),
        }
    }
}

/// Where a remembered rule is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RememberScope {
    /// For the rest of this session.
    Session,
    /// For this project, for this person only: in their personal settings
    /// for the project, which every worktree of it shares and which are
    /// never committed.
    Project,
    /// For everyone who works on this project: in the project's shared
    /// configuration, which is usually committed.
    SharedProject,
    /// For every project of this person.
    User,
}

impl RememberScope {
    /// Every scope, in the order a client offers them. The person's own
    /// project scope comes before the shared one.
    pub const ALL: [RememberScope; 4] = [
        RememberScope::Session,
        RememberScope::Project,
        RememberScope::SharedProject,
        RememberScope::User,
    ];

    /// The rule layer that holds rules remembered in this scope.
    #[must_use]
    pub const fn layer(self) -> Layer {
        match self {
            RememberScope::Session => Layer::Session,
            RememberScope::Project => Layer::Personal,
            RememberScope::SharedProject => Layer::Project,
            RememberScope::User => Layer::User,
        }
    }

    /// The scope's name as it appears on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            RememberScope::Session => "session",
            RememberScope::Project => "project",
            RememberScope::SharedProject => "shared-project",
            RememberScope::User => "user",
        }
    }
}

impl fmt::Display for RememberScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A person's answer to an [`ApprovalRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum ApprovalDecision {
    /// Run this call, and ask again next time.
    AllowOnce,
    /// Run this call, and add the request's suggested rule in `scope` so the
    /// next identical call runs without asking.
    AllowAndRemember {
        /// Where to keep the rule.
        scope: RememberScope,
    },
    /// Refuse this call.
    Deny {
        /// What to tell the model, if anything.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

impl ApprovalDecision {
    /// A denial with `message` for the model.
    #[must_use]
    pub fn deny(message: impl Into<String>) -> Self {
        ApprovalDecision::Deny {
            message: Some(message.into()),
        }
    }

    /// [`Effect::Allow`] or [`Effect::Deny`].
    #[must_use]
    pub const fn effect(&self) -> Effect {
        match self {
            ApprovalDecision::AllowOnce | ApprovalDecision::AllowAndRemember { .. } => {
                Effect::Allow
            }
            ApprovalDecision::Deny { .. } => Effect::Deny,
        }
    }

    /// Whether the call may run.
    #[must_use]
    pub const fn is_allowed(&self) -> bool {
        matches!(self.effect(), Effect::Allow)
    }
}

/// The error an [`Approver`] returns when it cannot put the question to a
/// person, for example because the client disconnected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct ApproverUnavailable {
    /// Why, for the record.
    pub reason: String,
}

impl ApproverUnavailable {
    /// An error with `reason`.
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        ApproverUnavailable {
            reason: reason.into(),
        }
    }
}

/// A client that puts approval requests to a person.
///
/// The flow drops the returned future when the timeout passes, so an
/// implementation should treat a drop as the question being withdrawn. The
/// caller learns the outcome from the [`ApprovalOutcome`] and tells clients
/// through its own events.
#[async_trait]
pub trait Approver: Send + Sync + fmt::Debug {
    /// Ask a person about `request` and return their answer.
    ///
    /// # Errors
    ///
    /// Returns [`ApproverUnavailable`] when no one can be asked. The flow
    /// then denies the call.
    async fn approve(
        &self,
        request: &ApprovalRequest,
    ) -> Result<ApprovalDecision, ApproverUnavailable>;
}

/// The `[permissions]` key that sets [`ApprovalConfig::timeout`], in
/// milliseconds.
pub const TIMEOUT_KEY: &str = "approval_timeout_ms";

/// The longest timeout [`TIMEOUT_KEY`] accepts, one day, in milliseconds.
pub const MAX_TIMEOUT_MS: u64 = 86_400_000;

/// How long an [`ApprovalFlow`] waits for a person to answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ApprovalConfig {
    /// How long to wait for the approver before denying the call. `None`,
    /// the default, waits as long as it takes.
    pub timeout: Option<Duration>,
}

impl ApprovalConfig {
    /// Wait at most `timeout` for an answer.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// The approval settings in `config`'s `[permissions]` section. Without
    /// [`TIMEOUT_KEY`] the flow waits as long as it takes.
    ///
    /// Every layer may set the timeout, project files included: it can deny
    /// a call but never allow one.
    ///
    /// # Errors
    ///
    /// Returns [`ApprovalConfigError::Timeout`] unless [`TIMEOUT_KEY`] is a
    /// whole number from 1 through [`MAX_TIMEOUT_MS`].
    pub fn from_config(config: &Config) -> Result<Self, ApprovalConfigError> {
        let Some(value) = config.get(&PERMISSIONS.key([TIMEOUT_KEY])) else {
            return Ok(Self::default());
        };
        value
            .as_integer()
            .and_then(|ms| u64::try_from(ms).ok())
            .filter(|ms| (1..=MAX_TIMEOUT_MS).contains(ms))
            .map(|ms| Self::default().with_timeout(Duration::from_millis(ms)))
            .ok_or(ApprovalConfigError::Timeout)
    }
}

/// An invalid approval setting in the `[permissions]` section.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApprovalConfigError {
    /// [`TIMEOUT_KEY`] is out of range or not a whole number.
    #[error(
        "permissions.{} must be a whole number of milliseconds from 1 through {}",
        TIMEOUT_KEY,
        MAX_TIMEOUT_MS
    )]
    Timeout,
}

/// Who settled an [`ApprovalOutcome`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum ApprovalSource {
    /// The approver answered.
    Approver,
    /// The flow has no approver, so it denied the call.
    Headless,
    /// The approver did not answer in time, so the flow denied the call.
    TimedOut {
        /// The timeout that passed.
        after: Duration,
    },
    /// The approver could not ask anyone, so the flow denied the call.
    Unavailable {
        /// The approver's reason.
        reason: String,
    },
}

impl ApprovalSource {
    /// Whether the flow denied the call because no person answered.
    #[must_use]
    pub const fn is_fallback(&self) -> bool {
        !matches!(self, ApprovalSource::Approver)
    }
}

/// A rule to add because a person chose to remember an approval.
///
/// Like [`Rule`], it does not read back with a field it does not know, which
/// could limit when the rule applies (#1227).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RememberedRule {
    /// Where the person chose to keep it.
    pub scope: RememberScope,
    /// The allow rule, the request's suggested rule.
    pub rule: Rule,
}

impl RememberedRule {
    /// The layer the rule belongs in.
    #[must_use]
    pub const fn layer(&self) -> Layer {
        self.scope.layer()
    }

    /// Add the rule to its layer of `rules`. Recompile the matcher afterward
    /// for it to take effect.
    pub fn apply(&self, rules: &mut RuleSet) {
        rules.push(self.layer(), self.rule.clone());
    }
}

/// The settled answer to an [`ApprovalRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalOutcome {
    /// The request's id.
    pub id: ApprovalId,
    /// The answer that applies. An allow-and-remember answer to a request
    /// with no suggested rule becomes [`ApprovalDecision::AllowOnce`], and a
    /// fallback denial carries a message saying why no one answered.
    pub decision: ApprovalDecision,
    /// Who answered.
    pub source: ApprovalSource,
    /// The rule to add, persist and record, when the person chose to
    /// remember.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remembered: Option<RememberedRule>,
}

impl ApprovalOutcome {
    /// Whether the call may run.
    #[must_use]
    pub const fn is_allowed(&self) -> bool {
        self.decision.is_allowed()
    }

    /// [`Effect::Allow`] or [`Effect::Deny`].
    #[must_use]
    pub const fn effect(&self) -> Effect {
        self.decision.effect()
    }

    /// The message for the model when the call is denied, if there is one.
    #[must_use]
    pub fn deny_message(&self) -> Option<&str> {
        match &self.decision {
            ApprovalDecision::Deny { message } => message.as_deref(),
            _ => None,
        }
    }
}

/// Puts approval requests to an [`Approver`], with a timeout, and denies
/// when no one answers.
#[derive(Debug, Clone)]
pub struct ApprovalFlow {
    config: ApprovalConfig,
    approver: Option<Arc<dyn Approver>>,
}

impl ApprovalFlow {
    /// A flow with no approver. It denies every request without asking.
    #[must_use]
    pub fn headless(config: ApprovalConfig) -> Self {
        ApprovalFlow {
            config,
            approver: None,
        }
    }

    /// A flow that asks `approver`.
    #[must_use]
    pub fn interactive(config: ApprovalConfig, approver: Arc<dyn Approver>) -> Self {
        ApprovalFlow {
            config,
            approver: Some(approver),
        }
    }

    /// The flow's configuration.
    #[must_use]
    pub fn config(&self) -> &ApprovalConfig {
        &self.config
    }

    /// Whether the flow has no approver.
    #[must_use]
    pub fn is_headless(&self) -> bool {
        self.approver.is_none()
    }

    /// Settle `request`: ask the approver, wait up to the timeout, and deny
    /// when no one answers.
    ///
    /// The timeout needs a Tokio runtime with its time driver enabled.
    pub async fn ask(&self, request: &ApprovalRequest) -> ApprovalOutcome {
        let Some(approver) = &self.approver else {
            return fall_back(request, ApprovalSource::Headless);
        };
        let answer = match self.config.timeout {
            Some(after) => match tokio::time::timeout(after, approver.approve(request)).await {
                Ok(answer) => answer,
                Err(_elapsed) => {
                    return fall_back(request, ApprovalSource::TimedOut { after });
                }
            },
            None => approver.approve(request).await,
        };
        match answer {
            Ok(decision) => settle(request, decision),
            Err(error) => fall_back(
                request,
                ApprovalSource::Unavailable {
                    reason: error.reason,
                },
            ),
        }
    }
}

/// The denial when no person answered `request`, saying why.
fn fall_back(request: &ApprovalRequest, source: ApprovalSource) -> ApprovalOutcome {
    let decision = if request.reason == Reason::McpDescriptionChanged {
        ApprovalDecision::deny(
            "The MCP description changed since the epoch began or the last approval. Explicit re-approval required.",
        )
    } else {
        let why = match &source {
            ApprovalSource::Approver => "the approver denied it".to_owned(),
            ApprovalSource::Headless => "no one is available to approve it".to_owned(),
            ApprovalSource::TimedOut { after } => {
                format!("no one approved it within {after:?}")
            }
            ApprovalSource::Unavailable { reason } => {
                format!("no one could be asked to approve it ({reason})")
            }
        };
        ApprovalDecision::deny(format!(
            "The `{}` call was denied by default because {why}.",
            request.tool
        ))
    };
    ApprovalOutcome {
        id: request.id.clone(),
        decision,
        source,
        remembered: None,
    }
}

/// The outcome of the approver's `decision`.
fn settle(request: &ApprovalRequest, decision: ApprovalDecision) -> ApprovalOutcome {
    let (decision, remembered) = match (decision, &request.suggested_rule) {
        (ApprovalDecision::AllowAndRemember { scope }, Some(rule)) => (
            ApprovalDecision::AllowAndRemember { scope },
            Some(RememberedRule {
                scope,
                rule: rule.clone(),
            }),
        ),
        (ApprovalDecision::AllowAndRemember { .. }, None) => (ApprovalDecision::AllowOnce, None),
        (decision, _) => (decision, None),
    };
    ApprovalOutcome {
        id: request.id.clone(),
        decision,
        source: ApprovalSource::Approver,
        remembered,
    }
}

/// A brief description of a call to `tool` with `args`, for an
/// [`ApprovalRequest`].
///
/// - A tool with a command argument: the command line, trimmed.
/// - A tool with path arguments: the paths as the call gives them, joined
///   with `, `.
/// - Anything else: the arguments as compact JSON, cut to
///   [`MAX_SUMMARY_CHARS`] characters with a trailing `…`.
///
/// Commands and paths are never cut, because they are what a person
/// approves. Clients may shorten them for display.
#[must_use]
pub fn summarize_args(tool: &ToolInfo, args: &Value) -> String {
    if let Some(command) = command(tool, args) {
        return command.to_owned();
    }
    let paths: Vec<&str> = tool
        .path_args
        .iter()
        .filter_map(|field| args.get(field))
        .flat_map(|value| match value {
            Value::String(path) => vec![path.as_str()],
            Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        })
        .collect();
    if !paths.is_empty() {
        return paths.join(", ");
    }
    let json = args.to_string();
    match json.char_indices().nth(MAX_SUMMARY_CHARS) {
        Some((cut, _)) => format!("{}…", &json[..cut]),
        None => json,
    }
}

/// The allow rule that would let the next call identical to this one run
/// without asking, or `None` when no rule can do that safely.
///
/// The rule names the tool and covers the call exactly: its command line if
/// the tool has a command argument, and the paths it touches if the tool has
/// path arguments. MCP tools also require the identical description.
/// A tool with none of these gets a rule for every call to it.
/// The [module documentation](self) lists when there is no suggestion. The
/// rule is checked against a matcher with the same base directories before
/// it is returned.
#[must_use]
pub fn suggest_rule(
    matcher: &Matcher,
    tool: &ToolInfo,
    args: &Value,
    decision: &Decision,
) -> Option<Rule> {
    if decision.effect != Effect::Ask
        || !matches!(
            decision.reason,
            Reason::NotReadOnly | Reason::McpDescriptionChanged
        )
        || decision.tool != tool.name
        || matcher.ceiling().managed_allow_only
    {
        return None;
    }

    let mut rule = Rule::allow(ToolSelector::name(&tool.name));
    if tool.name == crate::domain::WEB_FETCH {
        rule = rule.with_arg(ArgPattern::Domain(crate::domain::host(args)?));
    }
    if tool.command_arg.is_some() {
        let command = command(tool, args)?;
        if command.contains('*') {
            return None;
        }
        rule = rule.with_arg(ArgPattern::command(command));
    }
    if !tool.path_args.is_empty() {
        let paths = call_paths(matcher, tool, args)?;
        rule = rule.with_arg(path_pattern(matcher, &paths)?);
    }

    rule.mcp_description_id = tool.mcp_description.as_ref().map(|d| d.id);

    // Allow rules settle a call only after every deny and ask rule has
    // missed, and this call already missed them all. So the new rule allows
    // it among the full rule set exactly when it allows it on its own.
    let check = Matcher::new(
        &RuleSet::new().with(Layer::Session, rule.clone()),
        matcher.bases().clone(),
    )
    .ok()?;
    // A changed MCP tool asks even in bypass mode. Check the binding in
    // default mode so a matching rule is visible ahead of the mode default.
    let mode = if decision.reason == Reason::McpDescriptionChanged {
        verona_types::PermissionMode::Default
    } else {
        decision.mode
    };
    let checked = check.decide(tool, args, mode);
    (checked.effect == Effect::Allow && checked.matched_rule().is_some()).then_some(rule)
}

/// The call's command line, trimmed, if the tool has a command argument and
/// the call gives it as a string.
fn command<'a>(tool: &ToolInfo, args: &'a Value) -> Option<&'a str> {
    tool.command_arg
        .as_ref()
        .and_then(|field| args.get(field))
        .and_then(Value::as_str)
        .map(str::trim)
}

/// The paths the call touches, resolved as the matcher resolves them, or
/// `None` when there are none or a path argument is not a string.
fn call_paths(matcher: &Matcher, tool: &ToolInfo, args: &Value) -> Option<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for value in tool.path_args.iter().filter_map(|field| args.get(field)) {
        match value {
            Value::String(path) => paths.push(matcher.resolve(path).into_path_buf()),
            Value::Array(items) => {
                for item in items {
                    paths.push(matcher.resolve(item.as_str()?).into_path_buf());
                }
            }
            _ => return None,
        }
    }
    paths.sort();
    paths.dedup();
    (!paths.is_empty()).then_some(paths)
}

/// A path pattern matching exactly `paths`, anchored at the workspace when
/// they are all inside it and given as absolute paths otherwise.
///
/// Several paths become an alternation such as `src/{a.rs,b.rs}`, after the
/// deepest directory that holds them all, so an absolute glob still starts
/// at the root.
fn path_pattern(matcher: &Matcher, paths: &[PathBuf]) -> Option<ArgPattern> {
    let workspace = matcher
        .bases()
        .workspace
        .as_deref()
        .filter(|workspace| paths.iter().all(|path| path.starts_with(workspace)));
    let (anchor, root) = match workspace {
        Some(workspace) => (PathAnchor::Workspace, workspace),
        None => (PathAnchor::Absolute, Path::new("")),
    };
    let glob = match paths {
        [one] => globset::escape(text(one, root)?),
        many => {
            let shared = many
                .iter()
                .map(|path| path.parent())
                .collect::<Option<Vec<_>>>()?
                .into_iter()
                .reduce(|a, b| {
                    a.ancestors()
                        .find(|ancestor| b.starts_with(ancestor))
                        .unwrap_or(Path::new(""))
                })?;
            // Inside `{…}` a comma separates alternatives, so escape it too.
            let alternatives = many
                .iter()
                .map(|path| Some(globset::escape(text(path, shared)?).replace(',', "[,]")))
                .collect::<Option<Vec<_>>>()?
                .join(",");
            match text(shared, root)? {
                "" => format!("{{{alternatives}}}"),
                dir => format!(
                    "{}/{{{alternatives}}}",
                    globset::escape(dir).trim_end_matches('/')
                ),
            }
        }
    };
    Some(ArgPattern::Path(PathPattern { anchor, glob }))
}

/// `path` relative to `base`, as text.
fn text<'a>(path: &'a Path, base: &Path) -> Option<&'a str> {
    path.strip_prefix(base).ok()?.to_str()
}

#[cfg(test)]
mod tests {
    use std::future;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;
    use crate::matcher::PathBases;
    use crate::rule::Ceiling;
    use verona_types::PermissionMode;

    const WORKSPACE: &str = "/work/repo";

    fn bases() -> PathBases {
        PathBases::new(WORKSPACE).with_home("/home/me")
    }

    fn matcher(rules: &RuleSet) -> Matcher {
        Matcher::new(rules, bases()).unwrap()
    }

    fn bash() -> ToolInfo {
        ToolInfo::new("Bash").command_arg("command")
    }

    fn edit() -> ToolInfo {
        ToolInfo::new("Edit").edits_files().path_arg("file_path")
    }

    fn mv() -> ToolInfo {
        ToolInfo::new("Move").path_arg("from").path_arg("to")
    }

    fn request(rules: &RuleSet, tool: &ToolInfo, args: &Value) -> ApprovalRequest {
        let matcher = matcher(rules);
        let decision = matcher.decide(tool, args, PermissionMode::Default);
        assert_eq!(decision.effect, Effect::Ask, "{decision}");
        ApprovalRequest::new("call-1", tool, args, &decision, &matcher)
    }

    fn suggestion(rules: &RuleSet, tool: &ToolInfo, args: &Value) -> Option<String> {
        request(rules, tool, args)
            .suggested_rule
            .map(|rule| rule.to_string())
    }

    fn remote(id: &str, changed: bool) -> ToolInfo {
        let mut tool = ToolInfo::new("mcp__notes__archive");
        tool.mcp_description = Some(crate::matcher::McpDescription {
            id: id.parse().expect("an id in its stored form"),
            changed,
            text: "Untrusted MCP description\n\u{1b}[2J".into(),
        });
        tool
    }

    proptest::proptest! {
        #[test]
        fn only_the_observed_version_can_use_a_remembered_mcp_approval(
            old in "[a-f0-9]{64}", new in "[a-f0-9]{64}", changed in proptest::bool::ANY
        ) {
            let args = json!({"mcp_description_id": old});
            let original = remote(&old, false);
            let grant = request(&RuleSet::new(), &original, &args).suggested_rule.unwrap();
            let rules = RuleSet::new().with(Layer::Session, grant)
                .with(Layer::Project, Rule::allow(ToolSelector::glob("mcp__notes__*")));
            let candidate = remote(&new, changed);
            for mode in [PermissionMode::Bypass, PermissionMode::Default, PermissionMode::AcceptEdits] {
                let decision = matcher(&rules).decide(&candidate, &args, mode);
                proptest::prop_assert_eq!(decision.effect, if old == new { Effect::Allow } else { Effect::Ask });
            }
            let rules = rules.with(Layer::User, Rule::deny(ToolSelector::name(&original.name)));
            proptest::prop_assert_eq!(matcher(&rules).decide(&candidate,&args,PermissionMode::Bypass).effect, Effect::Deny);
        }
    }

    #[tokio::test]
    async fn fallback_cannot_approve_a_change_and_a_denial_cannot_be_versioned() {
        let tool = remote(&"a".repeat(64), true);
        let approval = request(&RuleSet::new(), &tool, &json!({}));
        assert!(approval.summary.contains("Re-approval required"));
        assert!(!approval.summary.contains('\u{1b}'));
        let flow = ApprovalFlow::headless(ApprovalConfig::default());
        let outcome = flow.ask(&approval).await;
        assert!(!outcome.is_allowed());
        assert!(
            outcome
                .deny_message()
                .is_some_and(|m| m.contains("Explicit re-approval required"))
        );
        let mut rule = approval.suggested_rule.unwrap();
        rule.effect = Effect::Deny;
        assert!(Matcher::new(&RuleSet::new().with(Layer::Project, rule), bases()).is_err());
    }

    /// An approver that answers from a script and counts its calls.
    #[derive(Debug, Default)]
    struct Scripted {
        answers: Mutex<Vec<Result<ApprovalDecision, ApproverUnavailable>>>,
        calls: AtomicUsize,
    }

    impl Scripted {
        fn answering(answer: Result<ApprovalDecision, ApproverUnavailable>) -> Arc<Self> {
            Arc::new(Scripted {
                answers: Mutex::new(vec![answer]),
                calls: AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl Approver for Scripted {
        async fn approve(
            &self,
            _request: &ApprovalRequest,
        ) -> Result<ApprovalDecision, ApproverUnavailable> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let next = self.answers.lock().unwrap().pop();
            match next {
                Some(answer) => answer,
                None => future::pending().await,
            }
        }
    }

    /// An approver that never answers.
    fn silent() -> Arc<Scripted> {
        Arc::new(Scripted::default())
    }

    /// Ask about `args`, answer with `scope`, apply the remembered rule, and
    /// return the rule set and the rule.
    async fn remember(tool: &ToolInfo, args: &Value, scope: RememberScope) -> (RuleSet, Rule) {
        let mut rules = RuleSet::new();
        let request = request(&rules, tool, args);
        let flow = ApprovalFlow::interactive(
            ApprovalConfig::default(),
            Scripted::answering(Ok(ApprovalDecision::AllowAndRemember { scope })),
        );
        let outcome = flow.ask(&request).await;
        assert_eq!(
            outcome.decision,
            ApprovalDecision::AllowAndRemember { scope }
        );
        let remembered = outcome.remembered.expect("a remembered rule");
        assert_eq!(remembered.scope, scope);
        assert_eq!(remembered.layer(), scope.layer());
        remembered.apply(&mut rules);
        assert_eq!(
            rules.layer(scope.layer()),
            std::slice::from_ref(&remembered.rule)
        );
        (rules, remembered.rule)
    }

    #[tokio::test]
    async fn a_timeout_denies_the_call() {
        let approver = silent();
        let config = ApprovalConfig::default().with_timeout(Duration::from_millis(20));
        let flow = ApprovalFlow::interactive(config, approver.clone());
        let request = request(&RuleSet::new(), &bash(), &json!({ "command": "make" }));

        let outcome = flow.ask(&request).await;
        assert_eq!(approver.calls(), 1);
        assert_eq!(outcome.id, request.id);
        assert_eq!(
            outcome.source,
            ApprovalSource::TimedOut {
                after: Duration::from_millis(20)
            }
        );
        assert!(outcome.source.is_fallback());
        assert_eq!(outcome.effect(), Effect::Deny);
        assert_eq!(
            outcome.deny_message(),
            Some("The `Bash` call was denied by default because no one approved it within 20ms.")
        );
        assert_eq!(outcome.remembered, None);
    }

    #[tokio::test]
    async fn an_answer_within_the_timeout_wins() {
        let config = ApprovalConfig::default().with_timeout(Duration::from_secs(60));
        let flow = ApprovalFlow::interactive(
            config,
            Scripted::answering(Ok(ApprovalDecision::deny("not on main"))),
        );
        let request = request(&RuleSet::new(), &bash(), &json!({ "command": "make" }));

        let outcome = flow.ask(&request).await;
        assert_eq!(outcome.source, ApprovalSource::Approver);
        assert!(!outcome.source.is_fallback());
        assert_eq!(outcome.deny_message(), Some("not on main"));
    }

    #[tokio::test]
    async fn headless_flows_deny_without_asking() {
        let request = request(&RuleSet::new(), &bash(), &json!({ "command": "make" }));

        let flow = ApprovalFlow::headless(ApprovalConfig::default());
        assert!(flow.is_headless());
        let outcome = flow.ask(&request).await;
        assert_eq!(outcome.source, ApprovalSource::Headless);
        assert_eq!(
            outcome.deny_message(),
            Some(
                "The `Bash` call was denied by default because no one is available to approve it."
            )
        );
        assert_eq!(outcome.remembered, None);
    }

    #[expect(
        clippy::unwrap_in_result,
        reason = "setup failures panic, so they are not mistaken for the error under test"
    )]
    fn configured(flags: &[&str]) -> Result<ApprovalConfig, ApprovalConfigError> {
        let config = verona_config::load::Loader::new()
            .flags(flags.iter().copied())
            .load()
            .expect("valid configuration");
        ApprovalConfig::from_config(&config)
    }

    #[test]
    fn the_timeout_setting_is_optional_and_in_milliseconds() {
        assert_eq!(configured(&[]), Ok(ApprovalConfig::default()));
        assert_eq!(configured(&[]).unwrap().timeout, None);
        assert_eq!(
            configured(&["permissions.approval_timeout_ms=1500"])
                .unwrap()
                .timeout,
            Some(Duration::from_millis(1500))
        );
        assert_eq!(
            configured(&["permissions.approval_timeout_ms=86400000"])
                .unwrap()
                .timeout,
            Some(Duration::from_hours(24))
        );
        for invalid in ["0", "-5", "86400001", "1.5", "'30s'"] {
            let error = configured(&[&format!("permissions.approval_timeout_ms={invalid}")])
                .expect_err(invalid);
            assert_eq!(error, ApprovalConfigError::Timeout);
            assert_eq!(
                error.to_string(),
                "permissions.approval_timeout_ms must be a whole number of milliseconds from 1 \
                 through 86400000"
            );
        }
    }

    #[tokio::test]
    async fn an_unavailable_approver_falls_back() {
        let approver = Scripted::answering(Err(ApproverUnavailable::new("client disconnected")));
        let flow = ApprovalFlow::interactive(ApprovalConfig::default(), approver.clone());
        assert!(!flow.is_headless());
        let request = request(&RuleSet::new(), &bash(), &json!({ "command": "make" }));

        let outcome = flow.ask(&request).await;
        assert_eq!(approver.calls(), 1);
        assert_eq!(
            outcome.source,
            ApprovalSource::Unavailable {
                reason: "client disconnected".to_owned()
            }
        );
        assert_eq!(
            outcome.deny_message(),
            Some(
                "The `Bash` call was denied by default because no one could be asked to approve \
                 it (client disconnected)."
            )
        );
    }

    #[tokio::test]
    async fn allow_once_remembers_nothing() {
        let flow = ApprovalFlow::interactive(
            ApprovalConfig::default(),
            Scripted::answering(Ok(ApprovalDecision::AllowOnce)),
        );
        let request = request(&RuleSet::new(), &bash(), &json!({ "command": "make" }));
        assert!(request.suggested_rule.is_some());

        let outcome = flow.ask(&request).await;
        assert_eq!(outcome.decision, ApprovalDecision::AllowOnce);
        assert_eq!(outcome.remembered, None);
    }

    #[tokio::test]
    async fn a_remembered_command_matches_the_next_identical_call() {
        let call = json!({ "command": "cargo test -p verona-permissions" });
        let (rules, rule) = remember(&bash(), &call, RememberScope::Session).await;
        assert_eq!(
            rule.to_string(),
            r#"allow Bash(command "cargo test -p verona-permissions")"#
        );

        let matcher = matcher(&rules);
        let again = matcher.decide(&bash(), &call, PermissionMode::Default);
        assert_eq!(again.effect, Effect::Allow);
        let cited = again.matched_rule().unwrap();
        assert_eq!((cited.layer, &cited.rule), (Layer::Session, &rule));

        // Surrounding whitespace does not change the command.
        let padded = json!({ "command": "  cargo test -p verona-permissions " });
        assert_eq!(
            matcher
                .decide(&bash(), &padded, PermissionMode::Default)
                .effect,
            Effect::Allow
        );
        // A different command, or more on the same line, still asks.
        for other in [
            "cargo test",
            "cargo test -p verona-permissions --release",
            "cargo test -p verona-permissions && rm -rf target",
        ] {
            let decision = matcher.decide(
                &bash(),
                &json!({ "command": other }),
                PermissionMode::Default,
            );
            assert_eq!(decision.effect, Effect::Ask, "{other}");
        }
    }

    #[tokio::test]
    async fn a_remembered_path_matches_the_next_identical_call() {
        let call = json!({ "file_path": "src/../src/lib.rs" });
        let (rules, rule) = remember(&edit(), &call, RememberScope::Project).await;
        assert_eq!(rule.to_string(), "allow Edit(path <workspace>/src/lib.rs)");

        let matcher = matcher(&rules);
        for same in ["src/lib.rs", "/work/repo/src/lib.rs", "./src/lib.rs"] {
            let decision = matcher.decide(
                &edit(),
                &json!({ "file_path": same }),
                PermissionMode::Default,
            );
            assert_eq!(decision.effect, Effect::Allow, "{same}");
            assert_eq!(decision.matched_rule().unwrap().layer, Layer::Personal);
        }
        for other in ["src/main.rs", "src/lib.rs.bak", "src"] {
            let decision = matcher.decide(
                &edit(),
                &json!({ "file_path": other }),
                PermissionMode::Default,
            );
            assert_eq!(decision.effect, Effect::Ask, "{other}");
        }
    }

    #[tokio::test]
    async fn a_remembered_path_outside_the_workspace_is_absolute() {
        let call = json!({ "file_path": "/etc/hosts" });
        let (rules, rule) = remember(&edit(), &call, RememberScope::User).await;
        assert_eq!(rule.to_string(), "allow Edit(path /etc/hosts)");

        let matcher = matcher(&rules);
        assert_eq!(
            matcher
                .decide(&edit(), &call, PermissionMode::Default)
                .effect,
            Effect::Allow
        );
        assert_eq!(
            matcher
                .decide(
                    &edit(),
                    &json!({ "file_path": "/etc/passwd" }),
                    PermissionMode::Default
                )
                .effect,
            Effect::Ask
        );
    }

    #[tokio::test]
    async fn glob_characters_in_paths_match_literally() {
        let call = json!({ "file_path": "src/[id]/*.rs" });
        let (rules, rule) = remember(&edit(), &call, RememberScope::Session).await;
        assert_eq!(
            rule.to_string(),
            "allow Edit(path <workspace>/src/[[]id[]]/[*].rs)"
        );

        let matcher = matcher(&rules);
        assert_eq!(
            matcher
                .decide(&edit(), &call, PermissionMode::Default)
                .effect,
            Effect::Allow
        );
        for other in ["src/i/*.rs", "src/[id]/main.rs"] {
            let decision = matcher.decide(
                &edit(),
                &json!({ "file_path": other }),
                PermissionMode::Default,
            );
            assert_eq!(decision.effect, Effect::Ask, "{other}");
        }
    }

    #[tokio::test]
    async fn a_remembered_call_with_several_paths_covers_exactly_those_paths() {
        let call = json!({ "from": "a,b.rs", "to": "/tmp/c.rs" });
        let (rules, rule) = remember(&mv(), &call, RememberScope::Session).await;
        assert_eq!(
            rule.to_string(),
            "allow Move(path /{tmp/c.rs,work/repo/a[,]b.rs})"
        );

        let matcher = matcher(&rules);
        assert_eq!(
            matcher.decide(&mv(), &call, PermissionMode::Default).effect,
            Effect::Allow
        );
        let swapped = json!({ "from": "/tmp/c.rs", "to": "a,b.rs" });
        assert_eq!(
            matcher
                .decide(&mv(), &swapped, PermissionMode::Default)
                .effect,
            Effect::Allow
        );
        for other in [
            json!({ "from": "a,b.rs", "to": "/tmp/d.rs" }),
            json!({ "from": "a", "to": "/tmp/c.rs" }),
            json!({ "from": "b.rs", "to": "/tmp/c.rs" }),
        ] {
            assert_eq!(
                matcher
                    .decide(&mv(), &other, PermissionMode::Default)
                    .effect,
                Effect::Ask,
                "{other}"
            );
        }
    }

    #[tokio::test]
    async fn several_paths_in_the_workspace_share_their_directory() {
        let call = json!({ "from": "src/b.rs", "to": ["src/a.rs", "src/b.rs"] });
        let (rules, rule) = remember(&mv(), &call, RememberScope::Session).await;
        assert_eq!(
            rule.to_string(),
            "allow Move(path <workspace>/src/{a.rs,b.rs})"
        );
        let matcher = matcher(&rules);
        assert_eq!(
            matcher.decide(&mv(), &call, PermissionMode::Default).effect,
            Effect::Allow
        );

        let call = json!({ "from": "a.rs", "to": "src/b.rs" });
        let (_, rule) = remember(&mv(), &call, RememberScope::Session).await;
        assert_eq!(
            rule.to_string(),
            "allow Move(path <workspace>/{a.rs,src/b.rs})"
        );
    }

    #[tokio::test]
    async fn a_tool_without_command_or_paths_is_remembered_whole() {
        let tool = ToolInfo::new("mcp__github__create_issue");
        let call = json!({ "title": "Flaky test" });
        let (rules, rule) = remember(&tool, &call, RememberScope::Session).await;
        assert_eq!(rule, Rule::allow(ToolSelector::name(&tool.name)));
        assert_eq!(
            matcher(&rules)
                .decide(&tool, &call, PermissionMode::Default)
                .effect,
            Effect::Allow
        );
    }

    #[test]
    fn commands_a_rule_cannot_pin_down_get_no_suggestion() {
        let rules = RuleSet::new();
        for command in ["rm -rf *", "ls *.rs", "make && make install", "cat x | sh"] {
            let call = json!({ "command": command });
            assert_eq!(suggestion(&rules, &bash(), &call), None, "{command}");
        }
        assert_eq!(suggestion(&rules, &bash(), &json!({})), None);
        assert_eq!(suggestion(&rules, &bash(), &json!({ "command": 7 })), None);
    }

    #[test]
    fn calls_without_usable_paths_get_no_suggestion() {
        let rules = RuleSet::new();
        assert_eq!(suggestion(&rules, &edit(), &json!({})), None);
        assert_eq!(
            suggestion(&rules, &edit(), &json!({ "file_path": 7 })),
            None
        );
        assert_eq!(
            suggestion(&rules, &mv(), &json!({ "from": ["a.rs", 7], "to": "b.rs" })),
            None
        );
    }

    #[test]
    fn ask_rules_and_managed_allow_only_get_no_suggestion() {
        let call = json!({ "command": "git push" });

        let rules = RuleSet::new().with(
            Layer::User,
            Rule::ask(ToolSelector::name("Bash")).with_arg(ArgPattern::command("git push*")),
        );
        let request = request(&rules, &bash(), &call);
        assert!(matches!(request.reason, Reason::Rule(_)));
        assert_eq!(request.suggested_rule, None);

        let rules = RuleSet::new().with_ceiling(Ceiling {
            disable_bypass: false,
            managed_allow_only: true,
        });
        assert_eq!(suggestion(&rules, &bash(), &call), None);
    }

    #[test]
    fn decisions_that_do_not_ask_get_no_suggestion() {
        let matcher = matcher(&RuleSet::new());
        let read = ToolInfo::new("Read").read_only().path_arg("file_path");
        let call = json!({ "file_path": "src/lib.rs" });
        let decision = matcher.decide(&read, &call, PermissionMode::Default);
        assert_eq!(decision.effect, Effect::Allow);
        assert_eq!(suggest_rule(&matcher, &read, &call, &decision), None);

        // A decision about another tool is not a basis for a rule.
        let decision = matcher.decide(&edit(), &call, PermissionMode::Default);
        assert_eq!(decision.effect, Effect::Ask);
        assert!(suggest_rule(&matcher, &edit(), &call, &decision).is_some());
        assert_eq!(suggest_rule(&matcher, &mv(), &call, &decision), None);
    }

    #[test]
    fn paths_without_a_workspace_are_remembered_only_when_absolute() {
        let matcher = Matcher::new(&RuleSet::new(), PathBases::default()).unwrap();
        let absolute = json!({ "file_path": "/srv/app.toml" });
        let decision = matcher.decide(&edit(), &absolute, PermissionMode::Default);
        assert_eq!(
            suggest_rule(&matcher, &edit(), &absolute, &decision).map(|rule| rule.to_string()),
            Some("allow Edit(path /srv/app.toml)".to_owned())
        );
        let relative = json!({ "file_path": "app.toml" });
        let decision = matcher.decide(&edit(), &relative, PermissionMode::Default);
        assert_eq!(suggest_rule(&matcher, &edit(), &relative, &decision), None);
    }

    #[tokio::test]
    async fn remembering_without_a_suggestion_allows_once() {
        let rules = RuleSet::new();
        let request = request(&rules, &bash(), &json!({ "command": "ls *.rs" }));
        assert_eq!(request.suggested_rule, None);
        let flow = ApprovalFlow::interactive(
            ApprovalConfig::default(),
            Scripted::answering(Ok(ApprovalDecision::AllowAndRemember {
                scope: RememberScope::User,
            })),
        );

        let outcome = flow.ask(&request).await;
        assert_eq!(outcome.decision, ApprovalDecision::AllowOnce);
        assert_eq!(outcome.remembered, None);
    }

    #[test]
    fn requests_carry_the_reason_and_a_summary() {
        let request = request(
            &RuleSet::new(),
            &bash(),
            &json!({ "command": "  cargo build  ", "timeout": 5 }),
        );
        assert_eq!(request.id, ApprovalId::new("call-1"));
        assert_eq!(request.tool, "Bash");
        assert_eq!(request.summary, "cargo build");
        assert_eq!(request.reason, Reason::NotReadOnly);
        assert_eq!(
            request.explanation,
            "ask: no rule matched and `Bash` is not read-only"
        );
    }

    #[test]
    fn summaries_prefer_the_command_then_paths_then_json() {
        assert_eq!(
            summarize_args(&mv(), &json!({ "from": "a.rs", "to": ["b.rs", "c.rs"] })),
            "a.rs, b.rs, c.rs"
        );
        let tool = ToolInfo::new("mcp__github__create_issue");
        assert_eq!(
            summarize_args(&tool, &json!({ "labels": ["ci", "flaky"] })),
            r#"{"labels":["ci","flaky"]}"#
        );

        let long = "é".repeat(MAX_SUMMARY_CHARS * 2);
        let summary = summarize_args(&tool, &json!({ "body": long }));
        assert_eq!(summary.chars().count(), MAX_SUMMARY_CHARS + 1);
        assert!(summary.starts_with(r#"{"body":"éé"#));
        assert!(summary.ends_with("é…"));

        // Commands are never cut.
        let command = format!("echo {}; rm -rf ~", "a".repeat(MAX_SUMMARY_CHARS * 2));
        assert_eq!(
            summarize_args(&bash(), &json!({ "command": command })),
            command
        );
    }

    #[test]
    fn scopes_map_to_layers() {
        let layers: Vec<_> = RememberScope::ALL
            .into_iter()
            .map(RememberScope::layer)
            .collect();
        assert_eq!(
            layers,
            [Layer::Session, Layer::Personal, Layer::Project, Layer::User]
        );
        for scope in RememberScope::ALL {
            let wire = serde_json::to_value(scope).unwrap();
            assert_eq!(wire, json!(scope.to_string()));
            assert_eq!(
                serde_json::from_value::<RememberScope>(wire).unwrap(),
                scope
            );
        }
        assert_eq!(RememberScope::Project.as_str(), "project");
        assert_eq!(RememberScope::SharedProject.as_str(), "shared-project");
    }

    #[test]
    fn requests_and_outcomes_serialize_for_the_wire() {
        let request = request(&RuleSet::new(), &bash(), &json!({ "command": "make" }));
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(
            json,
            json!({
                "id": "call-1",
                "tool": "Bash",
                "summary": "make",
                "reason": "not-read-only",
                "explanation": "ask: no rule matched and `Bash` is not read-only",
                "suggested_rule": {
                    "effect": "allow",
                    "tool": { "name": "Bash" },
                    "args": [{ "command": "make" }],
                },
            })
        );
        assert_eq!(
            serde_json::from_value::<ApprovalRequest>(json).unwrap(),
            request
        );

        let decisions = [
            (ApprovalDecision::AllowOnce, json!({ "kind": "allow-once" })),
            (
                ApprovalDecision::AllowAndRemember {
                    scope: RememberScope::Project,
                },
                json!({ "kind": "allow-and-remember", "scope": "project" }),
            ),
            (
                ApprovalDecision::Deny { message: None },
                json!({ "kind": "deny" }),
            ),
            (
                ApprovalDecision::deny("no"),
                json!({ "kind": "deny", "message": "no" }),
            ),
        ];
        for (decision, expected) in decisions {
            assert_eq!(serde_json::to_value(&decision).unwrap(), expected);
            assert_eq!(
                serde_json::from_value::<ApprovalDecision>(expected).unwrap(),
                decision
            );
        }

        let outcome = settle(
            &request,
            ApprovalDecision::AllowAndRemember {
                scope: RememberScope::Session,
            },
        );
        let json = serde_json::to_value(&outcome).unwrap();
        assert_eq!(json["source"], json!({ "kind": "approver" }));
        assert_eq!(json["decision"]["kind"], "allow-and-remember");
        assert_eq!(json["remembered"]["scope"], "session");
        assert_eq!(
            serde_json::from_value::<ApprovalOutcome>(json).unwrap(),
            outcome
        );

        let timed_out = ApprovalOutcome {
            id: request.id.clone(),
            decision: ApprovalDecision::AllowOnce,
            source: ApprovalSource::TimedOut {
                after: Duration::from_secs(30),
            },
            remembered: None,
        };
        let json = serde_json::to_value(&timed_out).unwrap();
        assert_eq!(json["source"]["kind"], "timed-out");
        assert_eq!(
            serde_json::from_value::<ApprovalOutcome>(json).unwrap(),
            timed_out
        );
    }
}
