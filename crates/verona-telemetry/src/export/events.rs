//! Select only lifecycle fields, before the writer consumes the drafts (#263).

use verona_model::{
    apply::Payload,
    event::Attribution,
    id::{AttemptId, InvocationId, ObjectRef, OperationId, ScopeId},
    invocation::InvocationProgress,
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
    Settled(OperationId, &'static str),
}

impl Batch {
    /// Project the lifecycle of a proposed event in journal order. A
    /// cancellation request alone never marks its target as cancelled.
    pub fn push(&mut self, payload: &Payload, attribution: Option<&Attribution>) {
        let change = match payload {
            Payload::ContextTransitionCommitted(tx) => {
                self.0
                    .extend(tx.closed.iter().map(|a| Change::Close(a.attempt_id)));
                self.0.extend(
                    tx.opened
                        .iter()
                        .map(|a| Change::Open(a.id, a.scope_id, a.parent_attempt_id)),
                );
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
            Payload::OperationCompleted(op) => Change::Settled(op.operation_id, "ok"),
            Payload::OperationFailed(op) => Change::Settled(op.operation_id, "error"),
            Payload::OperationCancelled(op) => Change::Settled(op.operation_id, "cancelled"),
            Payload::OperationOutcomeUnknown(op) => Change::Settled(op.operation_id, "unknown"),
            _ => return,
        };
        self.0.push(change);
    }
}
