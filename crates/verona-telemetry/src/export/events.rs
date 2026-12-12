//! Select only lifecycle fields before the writer consumes the drafts (#263, #631).

use crate::span::Outcome;

use verona_model::{
    apply::Payload,
    event::Attribution,
    id::{AttemptId, InvocationId, ObjectRef, OperationId, ScopeId, SessionId},
    invocation::InvocationProgress,
    operation::{OperationAnchor, OperationOwner},
};

/// Span changes pending one journal append. Drop the batch on a failed commit.
/// Context entries and provider or tool content never enter this buffer.
#[derive(Debug, Default)]
pub struct Batch(pub(super) Vec<Change>);

#[derive(Debug)]
pub(super) enum Change {
    Open(AttemptId, ScopeId, Option<AttemptId>),
    Close(AttemptId),
    Infer {
        id: InvocationId,
        config: ObjectRef,
        attempt: Option<AttemptId>,
        operation: Option<OperationId>,
    },
    Received(InvocationId, Option<ObjectRef>),
    Requested {
        id: OperationId,
        request: ObjectRef,
        attempt: Option<AttemptId>,
        invocation: Option<InvocationId>,
    },
    Settled(OperationId, Outcome),
    Transfer(OperationId, SessionId),
}

impl Batch {
    /// Project the lifecycle of a proposed event in journal order. A
    /// cancellation request or unknown outcome leaves an operation open
    /// until reconciliation records the result or ownership moves away.
    pub fn push(&mut self, payload: &Payload, attribution: Option<&Attribution>) {
        let change = match payload {
            Payload::ContextTransitionCommitted(tx) => {
                // A retroactive fold can open and close one attempt together.
                self.0.extend(
                    tx.opened
                        .iter()
                        .map(|a| Change::Open(a.id, a.scope_id, a.parent_attempt_id)),
                );
                self.0
                    .extend(tx.closed.iter().map(|a| Change::Close(a.attempt_id)));
                return;
            }
            Payload::InvocationPrepared(input) => Change::Infer {
                id: input.invocation_id,
                config: input.model_config_ref,
                attempt: attribution.and_then(|a| a.attempt_id),
                operation: attribution.and_then(|a| a.operation_id),
            },
            Payload::InvocationCompleted(progress) | Payload::InvocationFailed(progress) => {
                let output = match progress.progress {
                    InvocationProgress::OutputReceived { output_ref } => Some(output_ref),
                    _ => None,
                };
                Change::Received(progress.invocation_id, output)
            }
            Payload::OperationRequested(op) => Change::Requested {
                id: op.id,
                request: op.request_ref,
                attempt: op.origin_attempt_id,
                invocation: op.origin_invocation_id,
            },
            Payload::OperationTransferred(op) => {
                let Some(OperationOwner::Session(recipient)) = op.new_owner else {
                    return;
                };
                Change::Transfer(op.operation_id, recipient)
            }
            Payload::OperationAdopted(adoption) => {
                let op = &adoption.transfer.operation;
                Change::Requested {
                    id: op.id,
                    request: op.request_ref,
                    attempt: match adoption.anchor {
                        OperationAnchor::Attempt(id) => Some(id),
                        OperationAnchor::Session => None,
                    },
                    invocation: op.origin_invocation_id,
                }
            }
            Payload::OperationCompleted(op) => Change::Settled(op.operation_id, Outcome::Ok),
            Payload::OperationFailed(op) => Change::Settled(op.operation_id, Outcome::Error),
            Payload::OperationCancelled(op) => Change::Settled(op.operation_id, Outcome::Cancelled),
            _ => return,
        };
        self.0.push(change);
    }
}
