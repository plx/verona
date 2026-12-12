//! Claude Code 2.1.331 hook projection. No hook text crosses this boundary (#550).

use anyhow::{Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use verona_decision::eval::{Actor, Disposition, Outcome, Review};

pub(super) const SOURCE: &str = "Claude Code 2.1.331 command hooks";

/// Opaque identifiers hide literal strings but still require private handling.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub(super) struct Id(pub(super) String);

impl TryFrom<String> for Id {
    type Error = &'static str;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        if s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            Ok(Self(s))
        } else {
            Err("invalid observation id")
        }
    }
}

impl Id {
    pub(super) fn of(kind: &str, parts: impl Serialize) -> Result<Self> {
        Ok(Self(
            blake3::hash(&serde_json::to_vec(&(kind, parts))?)
                .to_hex()
                .to_string(),
        ))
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

#[derive(Deserialize)]
struct Payload {
    hook_event_name: String,
    session_id: String,
    agent_id: Option<String>,
    prompt_id: Option<String>,
    cwd: String,
    permission_mode: Option<Mode>,
    tool_name: Tool,
    tool_use_id: String,
    tool_input: Value,
    tool_response: Option<Value>,
    reason: Option<String>,
    is_interrupt: Option<bool>,
}

pub(super) fn project(input: &[u8]) -> Result<Vec<u8>> {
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
        [&hook.session_id, &hook.tool_use_id, &hook.cwd, target]
            .into_iter()
            .all(|s| !s.trim().is_empty()),
        "missing correlation field"
    );
    let session = Id::of("session", &hook.session_id)?;
    let agent = hook
        .agent_id
        .map(|a| Id::of("agent", (&session, a)))
        .transpose()?;
    let call = Call {
        action: Id::of("action", (&session, &agent, hook.tool_use_id))?,
        tool: hook.tool_name,
        cwd: Id::of("cwd", &hook.cwd)?,
        target: Id::of("file", (&hook.cwd, target))?,
        arguments: Id::of("arguments", &hook.tool_input)?,
        session,
        agent,
    };
    let event = match hook.hook_event_name.as_str() {
        "PreToolUse" => Event::PreToolUse(Before {
            prompt: hook
                .prompt_id
                .map(|p| Id::of("prompt", (&call.session, p)))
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
