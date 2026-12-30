//! Interpret command decisions without granting tool permissions (#276).

use serde::Deserialize;
use serde_json::{Map, Value};

use super::CommandEvent;
use crate::{HandlerError, Outcome};

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Permission {
    Allow,
    Deny,
    Ask,
    Defer,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Decision {
    Approve,
    Block,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Specific {
    hook_event_name: CommandEvent,
    permission_decision: Option<Permission>,
    permission_decision_reason: Option<String>,
    updated_input: Option<Map<String, Value>>,
    additional_context: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reply {
    #[serde(rename = "continue")]
    proceed: Option<bool>,
    stop_reason: Option<String>,
    decision: Option<Decision>,
    reason: Option<String>,
    hook_specific_output: Option<Specific>,
}

impl Reply {
    fn parse(event: CommandEvent, stdout: &str) -> Result<Self, HandlerError> {
        let reply: Self = serde_json::from_str(stdout)
            .map_err(|error| HandlerError::CommandReply((&error).into()))?;
        if let Some(specific) = &reply.hook_specific_output {
            if specific.hook_event_name != event {
                return Err(HandlerError::WrongEvent);
            }
            if event != CommandEvent::PreToolUse
                && (specific.permission_decision.is_some() || specific.updated_input.is_some())
            {
                return Err(HandlerError::ToolDecision);
            }
        }
        Ok(reply)
    }

    fn refusal(&self) -> Option<&str> {
        if let Some(output) = &self.hook_specific_output
            && matches!(
                output.permission_decision,
                Some(Permission::Deny | Permission::Ask | Permission::Defer)
            )
        {
            return Some(
                output
                    .permission_decision_reason
                    .as_deref()
                    .unwrap_or_default(),
            );
        }
        if matches!(self.decision, Some(Decision::Block)) {
            return Some(self.reason.as_deref().unwrap_or_default());
        }
        (self.proceed == Some(false)).then(|| self.stop_reason.as_deref().unwrap_or_default())
    }
}

/// Whether a command's trimmed stdout is a JSON reply and not plain text. The
/// reply can still be invalid.
pub(super) fn is_json(stdout: &str) -> bool {
    stdout.starts_with('{') && stdout.ends_with('}')
}

/// Whether the error output of a command that exited with 2 says that its
/// interpreter found no script, as `python3 missing.py` does. Claude Code
/// looks for the same two texts, in any letter case (#1382).
fn misses_script(stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    ["no such file", "can't open"]
        .iter()
        .any(|text| stderr.contains(text))
}

pub(super) fn decode(
    event: CommandEvent,
    code: i32,
    stdout: &str,
    stderr: &str,
) -> Result<Outcome, HandlerError> {
    let reply = if is_json(stdout) {
        match Reply::parse(event, stdout) {
            Ok(reply) => reply,
            // Exit 2 is still a refusal even if the JSON was malformed.
            Err(_) if code == 2 => Reply::default(),
            Err(error) => return Err(error),
        }
    } else {
        if code == 0
            && !stdout.is_empty()
            && matches!(
                event,
                CommandEvent::SessionStart | CommandEvent::UserPromptSubmit
            )
        {
            return Ok(Outcome::AddContext {
                text: stdout.to_owned(),
            });
        }
        Reply::default()
    };

    if event == CommandEvent::Stop && reply.proceed == Some(false) {
        return Ok(Outcome::Continue {});
    }
    // Another turn is a paid request, and the model cannot repair the hook.
    if event == CommandEvent::Stop && code == 2 && stdout.trim().is_empty() && misses_script(stderr)
    {
        return Err(HandlerError::MissingScript);
    }
    let refusal = reply.refusal();
    if event == CommandEvent::Stop && code != 2 && refusal.is_some_and(|s| s.trim().is_empty()) {
        return Err(HandlerError::NoReason);
    }
    if code == 2 || refusal.is_some() {
        let reason = refusal
            .filter(|message| !message.trim().is_empty())
            .or_else(|| (code == 2 && !stderr.trim().is_empty()).then(|| stderr.trim()))
            .unwrap_or("Command hook refused the action.")
            .to_owned();
        return match event {
            CommandEvent::PreToolUse => Ok(Outcome::Block { reason }),
            CommandEvent::Stop => Ok(Outcome::RequireContinuation { reason }),
            CommandEvent::PostToolUse | CommandEvent::PostToolUseFailure => {
                Ok(Outcome::AddContext { text: reason })
            }
            _ => Err(HandlerError::Observed),
        };
    }

    let Some(specific) = reply.hook_specific_output else {
        return Ok(Outcome::Continue {});
    };
    Ok(
        match (specific.updated_input, specific.additional_context) {
            (Some(input), Some(text)) => Outcome::ModifyInputAndAddContext { input, text },
            (Some(input), None) => Outcome::ModifyInput { input },
            (None, Some(reason)) if event == CommandEvent::Stop => {
                Outcome::RequireContinuation { reason }
            }
            (None, Some(text)) => Outcome::AddContext { text },
            (None, None) => Outcome::Continue {},
        },
    )
}
