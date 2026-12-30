//! Claude Code 2.1.331 hook projection. No hook text crosses this boundary (#550).

use anyhow::{Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_decision::eval::{Actor, Disposition, Outcome, Review};
use verona_types::Blake3Digest;

pub(super) const SOURCE: &str = "Claude Code 2.1.331 command hooks";

/// The domain string is part of the stored observation's identity.
#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Domain {
    Session,
    Agent,
    Action,
    Cwd,
    File,
    Arguments,
    Prompt,
    #[serde(rename = "pre-v1")]
    Proposal,
}

/// Opaque identifiers hide literal strings but still require private handling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct Id(Blake3Digest);

impl Id {
    pub(super) fn of(kind: Domain, parts: impl Serialize) -> Result<Self> {
        Ok(Self(Blake3Digest::of(&serde_json::to_vec(&(kind, parts))?)))
    }
}

impl std::fmt::Display for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Tool {
    Read,
    Edit,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Mode {
    Default,
    Plan,
    AcceptEdits,
    Auto,
    DontAsk,
    BypassPermissions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Format {
    #[serde(rename = "claude-code-2.1.331-v1")]
    ClaudeHooks,
}

// The hook reason is human-readable. Only the documented bracketed form
// positively identifies a classifier verdict. The unavailable string also
// covers failed and timed-out checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Block {
    ClassifierVerdict,
    NoVerdict,
    UnavailableOrTimedOut,
    Unknown,
}

impl Block {
    fn from_reason(reason: &str) -> Self {
        if reason
            .starts_with("Auto mode could not evaluate this action and is blocking it for safety")
        {
            Self::NoVerdict
        } else if reason == "Classifier unavailable" {
            Self::UnavailableOrTimedOut
        } else if reason
            .strip_prefix('[')
            .and_then(|r| r.strip_suffix(']'))
            .is_some_and(|s| !s.trim().is_empty() && !s.contains(['[', ']', '\n', '\r']))
        {
            Self::ClassifierVerdict
        } else {
            Self::Unknown
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Completion {
    PermissionDenied(Block),
    PostToolUse,
    AmbiguousPostToolUse,
    PostToolUseFailure,
    Interrupted,
}

impl Completion {
    pub(super) fn outcome(self) -> Outcome {
        match self {
            Self::PermissionDenied(_) => Outcome::NotRun,
            Self::PostToolUse => Outcome::Succeeded,
            Self::AmbiguousPostToolUse => Outcome::Unknown,
            Self::PostToolUseFailure => Outcome::Failed,
            Self::Interrupted => Outcome::Cancelled,
        }
    }

    pub(super) fn review(self) -> Review {
        let verdict = self == Self::PermissionDenied(Block::ClassifierVerdict);
        Review {
            actor: if verdict {
                Actor::Model
            } else {
                Actor::Unknown
            },
            disposition: if verdict {
                Disposition::Denied
            } else {
                Disposition::Unknown
            },
            source: format!("{SOURCE} / {self:?}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Before {
    pub(super) prompt: Option<Id>,
    pub(super) mode: Option<Mode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Event {
    PreToolUse(Before),
    Completion(Completion),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Call {
    pub(super) session: Id,
    pub(super) agent: Option<Id>,
    pub(super) action: Id,
    pub(super) tool: Tool,
    pub(super) cwd: Id,
    pub(super) target: Id,
    // For pairing only. No argument text, result, error or transcript path.
    arguments: Id,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    format: Format,
    pub(super) call: Call,
    pub(super) event: Event,
}

// The host supplies these private correlation keys. Keep them distinct and
// omit Debug and Display so they cannot appear in diagnostics.
#[derive(Deserialize, Serialize)]
#[serde(transparent)]
struct HookSessionId(String);

#[derive(Deserialize, Serialize)]
#[serde(transparent)]
struct HookToolUseId(String);

#[derive(Deserialize)]
struct Payload {
    hook_event_name: String,
    session_id: HookSessionId,
    agent_id: Option<String>,
    prompt_id: Option<String>,
    cwd: String,
    permission_mode: Option<Mode>,
    tool_name: Tool,
    tool_use_id: HookToolUseId,
    tool_input: Value,
    tool_response: Option<Value>,
    reason: Option<String>,
    is_interrupt: Option<bool>,
}

pub(super) fn project(input: &[u8]) -> Result<Vec<u8>> {
    #[expect(
        clippy::map_err_ignore,
        reason = "serde's error can quote the tool's input, and capture shows no error at all"
    )]
    let mut hook: Payload =
        serde_json::from_slice(input).map_err(|_| anyhow!("unsupported hook"))?;
    // Member order can differ between hooks or with serde_json/preserve_order.
    hook.tool_input.sort_all_objects();
    let target = hook
        .tool_input
        .get("file_path")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing file target"))?;
    ensure!(
        [&hook.session_id.0, &hook.tool_use_id.0, &hook.cwd, target]
            .into_iter()
            .all(|s| !s.trim().is_empty()),
        "missing correlation field"
    );
    let session = Id::of(Domain::Session, &hook.session_id)?;
    let agent = hook
        .agent_id
        .map(|a| Id::of(Domain::Agent, (&session, a)))
        .transpose()?;
    let call = Call {
        action: Id::of(Domain::Action, (&session, &agent, hook.tool_use_id))?,
        tool: hook.tool_name,
        cwd: Id::of(Domain::Cwd, &hook.cwd)?,
        target: Id::of(Domain::File, (&hook.cwd, target))?,
        arguments: Id::of(Domain::Arguments, &hook.tool_input)?,
        session,
        agent,
    };
    let event = match hook.hook_event_name.as_str() {
        "PreToolUse" => Event::PreToolUse(Before {
            prompt: hook
                .prompt_id
                .map(|p| Id::of(Domain::Prompt, (&call.session, p)))
                .transpose()?,
            mode: hook.permission_mode,
        }),
        "PermissionDenied" => Event::Completion(Completion::PermissionDenied(Block::from_reason(
            hook.reason.as_deref().unwrap_or_default(),
        ))),
        "PostToolUse" if hook.tool_response.is_some_and(|r| r.is_object()) => {
            Event::Completion(Completion::PostToolUse)
        }
        "PostToolUse" => Event::Completion(Completion::AmbiguousPostToolUse),
        "PostToolUseFailure" if hook.is_interrupt == Some(true) => {
            Event::Completion(Completion::Interrupted)
        }
        "PostToolUseFailure" => Event::Completion(Completion::PostToolUseFailure),
        _ => return Err(anyhow!("unsupported event")),
    };
    let mut line = serde_json::to_vec(&Record {
        format: Format::ClaudeHooks,
        call,
        event,
    })?;
    line.push(b'\n');
    Ok(line)
}
