//! Forward per-operation progress as live previews, never journal entries (#226).

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use verona_model::id::OperationId;
use verona_protocol::event::Ephemeral;
use verona_telemetry::init::{Redact, SecretList};
use verona_tools::context::{Progress, ProgressSink};
use verona_tools::registry::ToolRegistry;

use super::{Pending, SchedulerConfig};

struct Updates {
    operation: OperationId,
    secrets: Arc<SecretList>,
    send: mpsc::Sender<Ephemeral>,
}

impl ProgressSink for Updates {
    fn report(&self, progress: Progress) {
        // A slow observer must never hold up tool completion or cancellation.
        // Keep amounts when an optional message is too large for a preview.
        let Ok(permit) = self.send.try_reserve() else {
            return;
        };
        let message = progress
            .message
            .filter(|m| m.len() <= 1024)
            .map(|m| self.secrets.redact(&m).into_owned());
        permit.send(Ephemeral::ToolCallProgress {
            operation: self.operation,
            progress: progress.progress,
            total: progress.total,
            message,
        });
    }
}

pub(super) fn listen(
    pending: &mut [Pending<'_>],
    secrets: &Arc<SecretList>,
) -> mpsc::Receiver<Ephemeral> {
    let (send, receive) = mpsc::channel(128);
    for op in pending.iter_mut().filter(|op| op.denied.is_none()) {
        op.context = op.context.clone().with_progress(Arc::new(Updates {
            operation: op.id,
            secrets: Arc::clone(secrets),
            send: send.clone(),
        }));
    }
    receive
}

impl SchedulerConfig {
    pub(super) fn execution_timeout(&self, tools: &ToolRegistry, op: &Pending<'_>) -> Duration {
        let Some(limits) = self.tool_timeouts.get(op.call.name.as_str()) else {
            return self.timeout;
        };
        // Do not interpret undeclared arguments as a request for extra time.
        let requested = tools
            .get(op.call.name.as_str())
            .filter(|entry| {
                entry
                    .definition()
                    .input_schema
                    .pointer("/properties/timeout_ms")
                    .is_some()
            })
            .and_then(|_| op.call.arguments.get("timeout_ms")?.as_u64())
            .map(Duration::from_millis);
        limits.resolve(requested, self.timeout)
    }
}
