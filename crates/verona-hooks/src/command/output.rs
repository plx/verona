//! Interpret command decisions without granting tool permissions (#276).

use serde::Deserialize;
use serde_json::{Map, Value};

use super::CommandEvent;
use crate::Outcome;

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
    fn parse(event: CommandEvent, stdout: &str) -> Result<Self, &'static str> {
        let reply: Self = serde_json::from_str(stdout).map_err(|_| "invalid command hook JSON")?;
        if let Some(specific) = &reply.hook_specific_output {
            if specific.hook_event_name != event {
                return Err("wrong event in command hook output");
            }
            if event != CommandEvent::PreToolUse
                && (specific.permission_decision.is_some() || specific.updated_input.is_some())
            {
                return Err("tool decision outside a pre-tool command hook");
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

pub(super) fn decode(
    event: CommandEvent,
    code: i32,
    stdout: &str,
    stderr: &str,
) -> Result<Outcome, &'static str> {
    let reply = if stdout.starts_with('{') && stdout.ends_with('}') {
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
    let refusal = reply.refusal();
    if event == CommandEvent::Stop && code != 2 && refusal.is_some_and(|s| s.trim().is_empty()) {
        return Err("a stop decision needs a continuation reason");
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
            _ => Err("command hook cannot block an observed event"),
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
