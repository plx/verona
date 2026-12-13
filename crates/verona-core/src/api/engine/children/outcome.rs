//! Stable, child-authored task outcomes delivered through the parent inbox (#283, #700).

use super::{
    ErrorInfo, EventRef, Item, MessageId, MessageSent, Role, SentMessage, Session, SessionId,
    invalid, publish, read_object, storage,
};
use crate::r#loop::{LoopStop, RunOutcome};
use serde::{Deserialize, Serialize};
use verona_content::block::ContentBlock;
use verona_model::{event::EventKind, id::PolicyId};
use verona_provider::event::{DecodedResponse, StopReason};

/// How a child task ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildStatus {
    /// The model returned a final answer.
    Completed,
    /// The child received an interruption.
    Interrupted,
    /// A provider stop, iteration guard or configured budget ended the turn.
    Stopped,
    /// The engine or provider failed.
    Failed,
    /// The writer restarted before the task reported its outcome.
    Unknown,
}

/// A child result, frozen before its delivery into the parent's inbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildResult {
    /// Stable message ID for this outcome in both journals.
    pub message: MessageId,
    /// The session that executed the task.
    pub child: SessionId,
    /// The original task message.
    pub task: MessageId,
    /// Its terminal status.
    pub status: ChildStatus,
    /// Public text from the last final model answer, when available.
    pub text: String,
    /// Additional detail for a stop or failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The accepted structured result when the child used an output contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize)]
struct Reply {
    #[serde(flatten)]
    item: Item,
    child_result: ChildResult,
}

fn status(run: &Result<Option<RunOutcome>, ErrorInfo>) -> (ChildStatus, Option<String>) {
    match run {
        Err(e) => (ChildStatus::Failed, Some(e.message.clone())),
        Ok(None) => (
            ChildStatus::Unknown,
            Some("Writer restarted before reporting its outcome.".into()),
        ),
        Ok(Some(run)) => match &run.stop {
            LoopStop::EndTurn | LoopStop::Stopped(StopReason::StopSequence { .. }) => {
                (ChildStatus::Completed, None)
            }
            LoopStop::Interrupted => (ChildStatus::Interrupted, None),
            LoopStop::IterationLimit => (
                ChildStatus::Stopped,
                Some("Iteration limit reached.".into()),
            ),
            LoopStop::BudgetLimit(limit) => (ChildStatus::Stopped, Some(limit.to_string())),
            LoopStop::Stopped(reason) => (
                ChildStatus::Stopped,
                Some(format!("Provider stopped ({reason:?}).")),
            ),
        },
    }
}

pub(super) fn recorded(
    s: &Session,
    task: MessageId,
) -> Result<Option<(SentMessage, ChildResult)>, ErrorInfo> {
    if let Some(prior) = s
        .state()
        .outbox
        .messages()
        .find(|m| m.sent.in_reply_to == Some(task))
    {
        let saved: Reply = read_object(s.store(), prior.sent.content_ref).map_err(storage)?;
        return Ok(Some((prior.clone(), saved.child_result)));
    }
    Ok(None)
}

// A budget stop can still have a real answer. The completion's recorded
// policy distinguishes an internal handoff from a child named "compaction".
fn public_text(output: DecodedResponse, policy: Option<&PolicyId>) -> String {
    if policy.is_some_and(|id| *id == verona_context::compaction::policy())
        || !matches!(
            output.stop,
            Some(StopReason::EndTurn | StopReason::StopSequence { .. })
        )
    {
        return String::new();
    }
    let mut text = String::new();
    for block in output.blocks {
        match block {
            // As in the loop, a local call requires another model turn even
            // when the provider signaled an end to this one.
            ContentBlock::ToolCall(_) => return String::new(),
            ContentBlock::Text(block) => text.push_str(&block.text),
            _ => {}
        }
    }
    text
}

pub(super) fn reply(
    s: &mut Session,
    target: SessionId,
    task: MessageId,
    run: &Result<Option<RunOutcome>, ErrorInfo>,
) -> Result<(SentMessage, ChildResult), ErrorInfo> {
    if let Some(saved) = recorded(s, task)? {
        return Ok(saved);
    }
    let initial = s
        .state()
        .inbox
        .get(task)
        .ok_or_else(|| invalid("missing initial child task"))?;
    let (status, reason) = status(run);
    let run = run.as_ref().ok().and_then(Option::as_ref);
    let mut result = ChildResult {
        message: s.next_id(),
        child: s.id(),
        task,
        text: String::new(),
        status,
        reason,
        structured_output: run.and_then(|r| r.structured_output.clone()),
    };
    let mut cause: EventRef = initial.received_by;
    let id = run
        .and_then(|r| r.invocations.last())
        .or_else(|| initial.presented_in.last());
    // Tool-owned invocations count toward the child's budget. If one was
    // last when the child stopped, there is no assistant reply to forward.
    if let Some(record) = id.and_then(|id| s.state().invocations.get(*id))
        && let Some(reference) = record.output_ref
        && let Some(at) =
            s.env()
                .journal
                .read_events(&s.id(), record.input.observed_through_seq)
                .map_err(storage)?
                .into_iter()
                .rev()
                .find(|row| {
                    row.kind == EventKind::InvocationCompleted
                        && row.attribution.as_ref().is_some_and(|a| {
                            a.invocation_id == id.copied() && a.operation_id.is_none()
                        })
                })
    {
        cause = at.event_ref();
        let policy = at.attribution.as_ref().and_then(|a| a.policy_id.as_ref());
        result.text = public_text(read_object(s.store(), reference).map_err(storage)?, policy);
    }
    let label = match status {
        ChildStatus::Completed => "completed",
        ChildStatus::Failed => "failed",
        ChildStatus::Interrupted => "was interrupted",
        ChildStatus::Stopped => "stopped",
        ChildStatus::Unknown => "has an unknown outcome",
    };
    let mut text = format!("Child session {} {label}.", s.id());
    for piece in result
        .reason
        .iter()
        .chain(std::iter::once(&result.text))
        .filter(|s| !s.is_empty())
    {
        text.push('\n');
        text.push_str(piece);
    }
    let content_ref = s
        .put_json(&Reply {
            item: Item::text(Role::User, text),
            child_result: result.clone(),
        })
        .map_err(storage)?;
    let message = MessageSent {
        message_id: result.message,
        target_session_id: target,
        target_attempt_id: None,
        in_reply_to: Some(task),
        content_ref,
    };
    let saved = publish(s, message, Some(cause))?;
    Ok((saved, result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use verona_content::block::ToolCallBlock;

    proptest! {
        #[test]
        fn a_local_call_anywhere_excludes_the_whole_turn(
            pieces in prop::collection::vec(".{1,12}", 1..8),
            position in 0usize..8,
            sequence in any::<bool>(),
        ) {
            let mut response = DecodedResponse {
                blocks: pieces.iter().map(ContentBlock::text).collect(),
                stop: Some(if sequence {
                    StopReason::StopSequence { sequence: None }
                } else {
                    StopReason::EndTurn
                }),
                ..Default::default()
            };
            prop_assert_eq!(public_text(response.clone(), None), pieces.concat());
            let policy = verona_context::compaction::policy();
            prop_assert!(public_text(response.clone(), Some(&policy)).is_empty());
            let call = ToolCallBlock::new("read-1", "read", serde_json::json!({"path":"notes"}));
            response.blocks.insert(position.min(pieces.len()), call.into());
            prop_assert!(public_text(response, None).is_empty());
        }
    }
}
