//! Restart reconciliation after an engine has acquired the writer lease (#257).
//!
//! Replaying has no effects. The new writer then records what was definitely
//! never dispatched and what may have happened, in one additional commit.
//! No model or tool is called during this step.

use std::collections::{BTreeMap, BTreeSet};

use crate::controls::read_object;
use crate::r#loop::{FailureRecord, LoopError, is_active, result_blocks};
use crate::prepare::PrepareError;
use crate::scope_tools::materialize::StoreMaterializer;
use crate::session::{EventDraft, Session};
use verona_content::block::{ToolCallBlock, ToolResultBlock};
use verona_content::item::Item;
use verona_model::apply::Payload;
use verona_model::entry::EntryBody;
use verona_model::event::Attribution;
use verona_model::id::{AttemptId, InvocationId, OperationId, ProtocolGroupId};
use verona_model::invocation::{DispatchStatus, InvocationProgress, InvocationProgressed};
use verona_model::operation::{
    OperationOutcomeUnknown, OperationRecord, OperationSettled, OperationState,
};
use verona_model::refs::{ActorRef, EventRef, SourceRef};
use verona_model::transition::{Append, NewEntry, append};
use verona_protocol::event::ErrorKind;
use verona_tools::result::ToolResult;

pub(crate) const INVOCATION_UNKNOWN: &str =
    "The writer stopped after dispatch intent. The provider response is unknown.";
const NOT_DISPATCHED: &str =
    "The writer stopped before recording dispatch intent. The request was not sent.";
const OP_UNKNOWN: &str = "The writer stopped while this operation was in flight. Its external outcome is unknown. Check the effect before deciding whether to repeat it.";
const NOT_STARTED: &str =
    "The writer stopped before this call was started. It was cancelled without executing.";

pub(crate) fn reconcile(s: &mut Session) -> Result<(), LoopError> {
    let mut drafts = Vec::new();
    for record in s
        .state()
        .invocations
        .records()
        .filter(|i| is_active(i.status))
    {
        let id = record.invocation_id();
        let progress = if record.status == DispatchStatus::Prepared {
            let failure = FailureRecord {
                message: NOT_DISPATCHED.into(),
                kind: ErrorKind::Internal,
                request_id: None,
                interrupted: false,
                partial: None,
            };
            InvocationProgress::Failed {
                error_ref: s.put_json(&failure)?,
            }
        } else {
            // The reducer preserves any previously recorded acknowledgement.
            InvocationProgress::OutcomeUnknown
        };
        drafts.push(
            EventDraft::new(
                s.next_id(),
                ActorRef::Harness,
                Payload::InvocationFailed(InvocationProgressed {
                    invocation_id: id,
                    progress,
                }),
            )
            .attributed(Attribution {
                invocation_id: Some(id),
                ..Default::default()
            }),
        );
    }
    let mut causes = BTreeMap::new();
    for op in s.state().operations.outstanding() {
        if let Some(draft) = operation_outcome(s, op)? {
            causes.insert(op.id, s.event_ref(draft.id));
            drafts.push(draft);
        }
    }
    if let Some(round) = unfinished_round(s)? {
        round.complete(s, &mut drafts, &causes)?;
    }
    if !drafts.is_empty() {
        s.commit(drafts)?;
    }
    Ok(())
}

fn owner(op: &OperationRecord) -> Attribution {
    Attribution {
        attempt_id: op.origin_attempt_id,
        invocation_id: op.origin_invocation_id,
        operation_id: Some(op.id),
        policy_id: None,
    }
}

pub(crate) fn operation_outcome(
    s: &Session,
    op: &OperationRecord,
) -> Result<Option<EventDraft>, LoopError> {
    let payload = match op.state {
        OperationState::Requested => Payload::OperationCancelled(OperationSettled {
            operation_id: op.id,
            result_ref: Some(s.put_json(&ToolResult::error(NOT_STARTED))?),
        }),
        OperationState::Running | OperationState::CancellationRequested => {
            Payload::OperationOutcomeUnknown(OperationOutcomeUnknown {
                operation_id: op.id,
                reason_ref: Some(s.put_json(&ToolResult::error(OP_UNKNOWN))?),
            })
        }
        _ => return Ok(None),
    };
    Ok(Some(
        EventDraft::new(s.next_id(), ActorRef::Harness, payload).attributed(owner(op)),
    ))
}

struct Round {
    invocation: InvocationId,
    attempt: Option<AttemptId>,
    group: ProtocolGroupId,
    at: EventRef,
    missing: Vec<ToolCallBlock>,
}

/// The scheduler never starts a second invocation in the middle of a tool round.
/// Use its original call ids and group, including a scope result that answers its
/// entering call. Copied trace entries do not request more work.
fn unfinished_round(s: &Session) -> Result<Option<Round>, LoopError> {
    let state = s.state();
    let Some(path) = state.context.head() else {
        return Ok(None);
    };
    let entries = path.entries();
    let Some((index, entry, invocation, attempt, group, reference)) = entries
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, &entry)| {
            if entry.base.is_copy() {
                return None;
            }
            let EntryBody::Content {
                source_refs,
                origin_attempt_id,
                protocol_group_id,
                content_ref,
            } = &entry.body
            else {
                return None;
            };
            let [SourceRef::Invocation { invocation_id }] = source_refs.as_slice() else {
                return None;
            };
            Some((
                index,
                entry,
                *invocation_id,
                *origin_attempt_id,
                *protocol_group_id,
                *content_ref,
            ))
        })
    else {
        return Ok(None);
    };
    let Some(group) = group else { return Ok(None) };
    let item: Item = read_object(s, reference)?;
    let mut answered = BTreeSet::new();
    let materializer = StoreMaterializer::new(s.store()).with_state(state);
    for other in &entries[index + 1..] {
        match other.body {
            EntryBody::Content {
                protocol_group_id: Some(g),
                content_ref,
                ..
            } if g == group => {
                let item: Item = read_object(s, content_ref)?;
                answered.extend(item.tool_results().map(|r| r.call_id.clone()));
            }
            EntryBody::ScopeResult {
                represented_attempt_id,
                ..
            } => {
                if let Some((id, g)) = materializer
                    .opening_answer(represented_attempt_id)
                    .map_err(|error| PrepareError::Materialize {
                        entry: other.id(),
                        error,
                    })?
                    && g == group
                {
                    answered.insert(id);
                }
            }
            _ => {}
        }
    }
    let missing: Vec<_> = item
        .tool_calls()
        .filter(|c| !answered.contains(&c.id))
        .cloned()
        .collect();
    Ok((!missing.is_empty()).then_some(Round {
        invocation,
        attempt,
        group,
        at: entry.base.defined_by,
        missing,
    }))
}

impl Round {
    fn complete(
        &self,
        s: &Session,
        drafts: &mut Vec<EventDraft>,
        causes: &BTreeMap<OperationId, EventRef>,
    ) -> Result<(), LoopError> {
        let mut registered = BTreeMap::new();
        for op in s
            .state()
            .operations
            .records()
            .filter(|op| op.origin_invocation_id == Some(self.invocation))
        {
            let call: ToolCallBlock = read_object(s, op.request_ref)?;
            registered.insert(call.id, op);
        }
        let mut added = Vec::new();
        let mut evidence = vec![self.at];
        for call in &self.missing {
            let (id, result) = if let Some(op) = registered.get(&call.id) {
                if let Some(cause) = causes.get(&op.id) {
                    evidence.push(*cause);
                }
                let result = match op.state {
                    OperationState::Running
                    | OperationState::Unknown
                    | OperationState::CancellationRequested => ToolResult::error(OP_UNKNOWN),
                    OperationState::Requested => ToolResult::error(NOT_STARTED),
                    _ => {
                        if let Some(reference) = op.result_ref {
                            read_object(s, reference)?
                        } else {
                            ToolResult::error("This operation settled without a recorded result.")
                        }
                    }
                };
                (op.id, result)
            } else {
                // A crash can follow an assistant multi-call response before
                // the scheduler requests all its siblings.
                let id = s.next_id();
                let op = OperationRecord::requested(
                    id,
                    s.id(),
                    self.attempt,
                    Some(self.invocation),
                    s.put_json(call)?,
                );
                let requested = s.next_id();
                #[expect(
                    clippy::expect_used,
                    reason = "operation_outcome always drafts a cancellation for a requested operation"
                )]
                let cancel = operation_outcome(s, &op)?.expect("requested call is cancelled");
                evidence.push(s.event_ref(cancel.id));
                let attribution = owner(&op);
                drafts.push(
                    EventDraft::new(
                        requested,
                        ActorRef::Harness,
                        Payload::OperationRequested(op),
                    )
                    .caused_by(self.at)
                    .attributed(attribution),
                );
                drafts.push(cancel.caused_by(s.event_ref(requested)));
                (id, ToolResult::error(NOT_STARTED))
            };
            let mut block = ToolResultBlock::new(call.id.clone(), result_blocks(&result));
            block.is_error = result.is_error;
            added.push(NewEntry::new(
                s.next_id(),
                EntryBody::Content {
                    content_ref: s.put_json(&Item::user(vec![block.into()]))?,
                    source_refs: vec![SourceRef::Operation { operation_id: id }],
                    origin_attempt_id: self.attempt,
                    protocol_group_id: Some(self.group),
                },
            ));
        }
        let event = s.next_id();
        let tx = append(
            s.state(),
            Append {
                expected_head: s.state().head_revision_id,
                revision_id: s.next_id(),
                added,
                defined_by: s.event_ref(event),
            },
        )?;
        let mut draft = EventDraft::new(
            event,
            ActorRef::Harness,
            Payload::ContextTransitionCommitted(Box::new(tx)),
        )
        .attributed(Attribution {
            attempt_id: self.attempt,
            invocation_id: Some(self.invocation),
            ..Default::default()
        });
        draft.caused_by = evidence;
        drafts.push(draft);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
