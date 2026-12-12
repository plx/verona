//! Claude Code event names and JSON stdin for command hooks (#276).

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use verona_content::block::ContentBlock;
use verona_model::operation::OperationState;

use crate::{Event, Point, Request};

/// The subset of Claude Code hook names with corresponding engine events.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum CommandEvent {
    /// First session startup.
    SessionStart,
    /// Orderly session termination.
    SessionEnd,
    /// A user message was received.
    UserPromptSubmit,
    /// A proposed tool call before authorization.
    PreToolUse,
    /// A successful call.
    PostToolUse,
    /// A refused, failed, cancelled or uncertain call.
    PostToolUseFailure,
    /// A turn stopped.
    Stop,
}

impl CommandEvent {
    /// The point to subscribe to. Both post-tool names observe tool outcomes.
    #[must_use]
    pub const fn point(self) -> Point {
        match self {
            Self::SessionStart => Point::SessionStart,
            Self::SessionEnd => Point::SessionEnd,
            Self::UserPromptSubmit => Point::UserMessage,
            Self::PreToolUse => Point::BeforeTool,
            Self::PostToolUse | Self::PostToolUseFailure => Point::AfterTool,
            Self::Stop => Point::Stop,
        }
    }

    /// Classify a committed event. Verona scopes have no equivalent in this
    /// command protocol.
    #[must_use]
    pub fn from_event(event: &Event) -> Option<Self> {
        Some(match event {
            Event::SessionStart => Self::SessionStart,
            Event::SessionEnd => Self::SessionEnd,
            Event::UserMessage { .. } => Self::UserPromptSubmit,
            Event::BeforeTool { .. } => Self::PreToolUse,
            Event::AfterTool {
                state: OperationState::Completed,
                result: Some(result),
                ..
            } if !result.is_error => Self::PostToolUse,
            Event::AfterTool { .. } => Self::PostToolUseFailure,
            Event::Stop { .. } => Self::Stop,
            Event::ScopeEnter { .. } | Event::ScopeClose { .. } => return None,
        })
    }
}

pub(super) fn encode(
    request: &Request,
    cwd: Option<&Path>,
) -> Result<(CommandEvent, Vec<u8>), &'static str> {
    let event =
        CommandEvent::from_event(&request.event).ok_or("no command event for this scope")?;
    let mut input = json!({
        "hook_event_name": event,
        "session_id": request.session_id,
        "cwd": cwd.and_then(Path::to_str).ok_or("missing command hook working directory")?,
    });
    match &request.event {
        Event::SessionStart => input["source"] = json!("startup"),
        Event::SessionEnd => input["reason"] = json!("other"),
        Event::UserMessage { item, .. } => {
            input["prompt"] = Value::String(
                item.content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text(text) => Some(text.text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            );
        }
        Event::BeforeTool { call, .. } | Event::AfterTool { call, .. } => {
            input["tool_name"] = json!(call.name);
            input["tool_use_id"] = json!(call.id);
            input["tool_input"] = call.arguments.clone();
            if let Event::AfterTool { state, result, .. } = &request.event {
                if event == CommandEvent::PostToolUse {
                    if let Some(result) = result {
                        input["tool_response"] = result
                            .structured
                            .clone()
                            .unwrap_or_else(|| Value::String(result.joined_text()));
                    }
                } else {
                    let text = result
                        .as_ref()
                        .map(|r| r.joined_text())
                        .filter(|s| !s.is_empty());
                    input["error"] =
                        Value::String(text.unwrap_or_else(|| format!("Tool outcome: {state:?}")));
                    input["is_interrupt"] = json!(*state == OperationState::Cancelled);
                }
            }
        }
        Event::Stop { continuations, .. } => input["stop_hook_active"] = json!(*continuations > 0),
        Event::ScopeEnter { .. } | Event::ScopeClose { .. } => {
            return Err("no command event for this scope");
        }
    }
    let mut bytes = serde_json::to_vec(&input).map_err(|_| "cannot encode command hook input")?;
    bytes.push(b'\n');
    Ok((event, bytes))
}
