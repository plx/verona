//! Live invocation events and their journal-backed boundaries (#110).
//!
//! The stream publishes validated provider updates immediately. Only the
//! start and finish of an invocation carry a journal sequence number.

use tokio::sync::broadcast;
use verona_content::block::ContentBlock;
use verona_model::event::RawEvent;
use verona_model::id::{AttemptId, InvocationId, OperationId};
use verona_protocol::command::Effort;
use verona_protocol::event::{
    ClientEvent, Durable, DurableEvent, Ephemeral, EphemeralEvent, ErrorInfo, ErrorKind,
    InvocationOutcome, OutputPart, StopReason, Usage,
};
use verona_provider::error::ProviderError;
use verona_provider::event::{self, DecodedResponse, Delta, ProviderEvent};
use verona_provider::request::ReasoningEffort;

use crate::r#loop::InvocationFailure;
use crate::prepare::PreparedInvocation;
use verona_types::error::ErrorChain;

/// The live channel for one loop. A slow subscriber can recover the complete
/// or partial output from the invocation record after a lag notification.
#[derive(Debug)]
pub(crate) struct InvocationEvents(broadcast::Sender<ClientEvent>);

impl InvocationEvents {
    pub(crate) fn new() -> Self {
        Self(broadcast::channel(256).0)
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<ClientEvent> {
        self.0.subscribe()
    }

    pub(crate) fn update(
        &self,
        session: &crate::session::Session,
        invocation: InvocationId,
        event: &ProviderEvent,
        counts: &event::Usage,
    ) {
        if (self.0.receiver_count() != 0 || session.notices.receiver_count() != 0)
            && let Some(update) = live_update(invocation, event, counts)
        {
            self.preview(session, update);
        }
    }

    pub(crate) fn preview(&self, session: &crate::session::Session, event: Ephemeral) {
        let preview: ClientEvent = EphemeralEvent::new(session.id(), event).into();
        if session.notices.receiver_count() != 0 {
            let _ = session.notices.send(crate::api::Notice::Preview {
                at: session.head(),
                event: std::sync::Arc::new(preview.clone()),
            });
        }
        let _ = self.0.send(preview);
    }

    pub(crate) fn role_error(
        &self,
        session: &crate::session::Session,
        error: &crate::roles::RoleError,
    ) {
        self.preview(
            session,
            Ephemeral::Error {
                error: ErrorInfo::new(
                    ErrorKind::RoleResolution,
                    ErrorChain::new(error).to_string(),
                ),
            },
        );
    }

    pub(crate) fn durable(&self, row: &RawEvent, build: impl FnOnce() -> Durable) {
        if self.0.receiver_count() != 0 {
            let event = DurableEvent::new(
                row.session_id,
                row.seq,
                row.id,
                row.recorded_at.as_millis(),
                build(),
            );
            let _ = self.0.send(event.into());
        }
    }
}

fn live_update(
    invocation: InvocationId,
    event: &ProviderEvent,
    counts: &event::Usage,
) -> Option<Ephemeral> {
    Some(match event {
        ProviderEvent::BlockStart { index, block } => Ephemeral::BlockStarted {
            invocation,
            index: (*index).try_into().ok()?,
            part: output_part(block),
        },
        ProviderEvent::BlockStop { index } => Ephemeral::BlockStopped {
            invocation,
            index: (*index).try_into().ok()?,
        },
        ProviderEvent::BlockDelta { index, delta } => {
            let index = (*index).try_into().ok()?;
            match delta {
                Delta::Text { text } => Ephemeral::TextDelta {
                    invocation,
                    index,
                    text: text.clone(),
                },
                Delta::Reasoning { text } => Ephemeral::ReasoningDelta {
                    invocation,
                    index,
                    text: text.clone(),
                },
                Delta::ReasoningSummary { part, text } => Ephemeral::ReasoningSummaryDelta {
                    invocation,
                    index,
                    part: *part,
                    text: text.clone(),
                },
                Delta::ToolArguments { json } => Ephemeral::ToolArgumentsDelta {
                    invocation,
                    index,
                    json: json.clone(),
                },
                Delta::Citation { .. } | Delta::Signature { .. } | Delta::Encrypted { .. } => {
                    return None;
                }
            }
        }
        ProviderEvent::Usage(_) => Ephemeral::UsageUpdated {
            invocation,
            usage: usage(counts),
        },
        ProviderEvent::ResponseStart { .. }
        | ProviderEvent::ReasoningMetadata { .. }
        | ProviderEvent::Stop { .. }
        | ProviderEvent::Passthrough(_) => return None,
    })
}

pub(crate) fn started(
    prepared: &PreparedInvocation,
    attempt: Option<AttemptId>,
    resolution: &verona_roles::resolve::Resolution,
) -> Durable {
    let effort = prepared
        .request
        .reasoning
        .as_ref()
        .and_then(|controls| controls.effort);
    Durable::InvocationStarted {
        invocation: prepared.input.invocation_id,
        attempt,
        role: resolution.role.to_string(),
        provider: resolution.provider.to_string(),
        model: prepared.lowered.model.to_string(),
        effort: effort.map(|effort| match effort {
            ReasoningEffort::None => Effort::None,
            ReasoningEffort::Minimal => Effort::Minimal,
            ReasoningEffort::Low => Effort::Low,
            ReasoningEffort::Medium => Effort::Medium,
            ReasoningEffort::High => Effort::High,
            ReasoningEffort::Xhigh => Effort::Xhigh,
            ReasoningEffort::Max => Effort::Max,
        }),
    }
}

pub(crate) fn finished(
    invocation: InvocationId,
    operation: Option<OperationId>,
    outcome: InvocationOutcome,
    response: Option<&DecodedResponse>,
) -> Durable {
    Durable::InvocationFinished {
        invocation,
        outcome,
        output: response
            // Both live and replay show tool-owned text only in its validated tool result.
            .filter(|_| operation.is_none())
            .map_or_default(|r| r.blocks.iter().map(output_part).collect()),
        usage: response.map_or_default(|r| usage(&r.usage)),
    }
}

pub(crate) fn completed(stop: &event::StopReason) -> InvocationOutcome {
    InvocationOutcome::Completed {
        stop: match stop {
            event::StopReason::EndTurn => StopReason::EndTurn,
            event::StopReason::ToolUse => StopReason::ToolUse,
            event::StopReason::MaxOutputTokens => StopReason::MaxOutputTokens,
            event::StopReason::StopSequence { sequence } => StopReason::StopSequence {
                sequence: sequence.clone(),
            },
            event::StopReason::Pause => StopReason::Pause,
            event::StopReason::Refusal { .. } => StopReason::Refusal,
            event::StopReason::ContentFilter => StopReason::ContentFilter,
            event::StopReason::ContextWindowExceeded => StopReason::ContextWindowExceeded,
            event::StopReason::Other(name) => StopReason::Other { name: name.clone() },
        },
    }
}

pub(crate) fn failure_info(failure: &InvocationFailure) -> ErrorInfo {
    if matches!(failure, InvocationFailure::ToolTimeout) {
        return ErrorInfo::new(ErrorKind::Internal, failure.to_string());
    }
    let mut info = ErrorInfo::new(ErrorKind::Provider, failure.to_string());
    if let InvocationFailure::Provider(provider) = failure {
        let mut cause = provider;
        while let ProviderError::StreamInterrupted { cause: inner, .. } = cause {
            cause = inner;
        }
        info.kind = match cause {
            ProviderError::Auth(_) => ErrorKind::Auth,
            ProviderError::Admission(_) | ProviderError::RateLimited { .. } => {
                ErrorKind::RateLimited
            }
            ProviderError::Overloaded { .. } => ErrorKind::Overloaded,
            ProviderError::InvalidRequest(_) => ErrorKind::InvalidRequest,
            ProviderError::ContextTooLong(_) => ErrorKind::ContextTooLong,
            ProviderError::Network(_) => ErrorKind::Network,
            ProviderError::Cancelled
            | ProviderError::Server(_)
            | ProviderError::StreamInterrupted { .. } => ErrorKind::Provider,
        };
        info.request_id = cause.detail().and_then(|detail| detail.request_id.clone());
    }
    info
}

fn usage(counts: &event::Usage) -> Usage {
    Usage {
        input_tokens: counts.input_tokens,
        output_tokens: counts.output_tokens,
        cache_read_tokens: counts.cache_read_tokens,
        cache_write_tokens: counts.cache_write_tokens,
        reasoning_tokens: counts.reasoning_tokens,
    }
}

fn output_part(block: &ContentBlock) -> OutputPart {
    match block {
        ContentBlock::Text(text) => OutputPart::Text {
            text: text.text.clone(),
        },
        ContentBlock::Reasoning(reasoning) => OutputPart::Reasoning {
            text: if reasoning.text.is_empty() {
                reasoning.summary.join("\n")
            } else {
                reasoning.text.clone()
            },
            redacted: reasoning.encrypted.is_some(),
        },
        ContentBlock::ToolCall(call) => OutputPart::ToolCall {
            call: call.id.clone().into(),
            tool: call.name.clone(),
            arguments: call.arguments.clone(),
        },
        other => OutputPart::Other {
            block_type: other.kind().into(),
        },
    }
}
