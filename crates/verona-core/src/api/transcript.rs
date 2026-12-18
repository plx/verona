//! Translate committed session facts into the client's durable transcript.
//! Owned by #396 under #116. Replay reads only immutable objects and journal envelopes.

use serde::de::DeserializeOwned;
use verona_content::{
    block::{ContentBlock, MediaSource, ToolCallBlock},
    item::{Item, Role},
};
use verona_model::{
    apply::{AnyEvent, Payload},
    control::ConfigLayer,
    event::{JournalEvent, RawEvent},
    id::{AttemptId, ObjectRef, OperationId},
    invocation::{InvocationInput, InvocationProgress, InvocationProgressed},
    operation::{OperationOutcomeUnknown, OperationSettled, OperationState},
    outcome::{Outcome, Projection, Rung},
    refs::{ActorRef, SourceRef},
    state::SessionState,
    transition::ContextTransition,
};
use verona_protocol::{
    command::{CommandId, InputPart},
    event::{
        ClientEvent, Disposition, Durable, DurableEvent, FileDiff, Rendering, ToolCallStatus,
        ToolContent, ToolOutput,
    },
};
use verona_provider::event::DecodedResponse;
use verona_store::objects::{Digest, ObjectStore};
use verona_tools::result::{ClientRendering, ToolContent as ResultContent, ToolResult};
use verona_types::{ProviderId, RoleId};

use super::ApiError;
use crate::{r#loop::FailureRecord, prepare::FrozenModelConfig, roles::RecordedResolution, stream};

pub(super) fn read_object<T: DeserializeOwned>(
    store: &dyn ObjectStore,
    reference: ObjectRef,
) -> Result<T, ApiError> {
    let object = store.get(&Digest::from_bytes(*reference.digest()))?;
    Ok(serde_json::from_slice(&object.bytes)?)
}

pub(super) fn client_id(row: &RawEvent) -> Option<CommandId> {
    row.unknown_fields
        .get("client_command_id")?
        .as_str()
        .map(Into::into)
}

fn received(
    store: &dyn ObjectStore,
    reference: ObjectRef,
) -> Result<Option<Vec<InputPart>>, ApiError> {
    #[derive(serde::Deserialize)]
    struct Recorded {
        #[serde(flatten)]
        item: Item,
        #[serde(default)]
        submitted_parts: Option<Vec<InputPart>>,
    }
    let record: Recorded = read_object(store, reference)?;
    if let Some(parts) = record.submitted_parts {
        return Ok(Some(parts));
    }
    Ok(record
        .item
        .content
        .into_iter()
        .map(|block| match block {
            ContentBlock::Text(part) => Some(InputPart::text(part.text)),
            ContentBlock::Image(part) => match part.source {
                MediaSource::Base64 { media_type, data } => {
                    Some(InputPart::Image { media_type, data })
                }
                _ => None,
            },
            _ => None,
        })
        .collect())
}

fn message_event(
    store: &dyn ObjectStore,
    recv: &verona_model::message::MessageReceived,
) -> Result<Option<Durable>, ApiError> {
    match recv.from {
        ActorRef::User => {
            Ok(
                received(store, recv.content_ref)?.map(|content| Durable::MessageReceived {
                    message: recv.message_id,
                    content,
                }),
            )
        }
        ActorRef::Session { session_id } => {
            Ok(
                received(store, recv.content_ref)?.map(|content| Durable::PeerMessageReceived {
                    message: recv.message_id,
                    sender: session_id,
                    origin: recv.origin.map(|e| e.event_id),
                    in_reply_to: recv.in_reply_to,
                    content,
                }),
            )
        }
        ActorRef::Harness => {
            let metadata: crate::inputs::InputMetadata = read_object(store, recv.content_ref)?;
            Ok(metadata.budget_notice.map(|report| {
                Durable::Notice(verona_protocol::event::Notice::warning(
                    report.notice_text(),
                ))
            }))
        }
        _ => Ok(None),
    }
}

// Both matches are exhaustive over the tool layer's enums, so a variant added
// there fails to compile here until the protocol mirror can carry it.
fn output(result: ToolResult) -> ToolOutput {
    let content = result
        .content
        .into_iter()
        .map(|block| match block {
            ResultContent::Text { text } => ToolContent::Text { text },
            ResultContent::Image { media_type, data } => ToolContent::Image { media_type, data },
            ResultContent::Document {
                media_type,
                data,
                title,
            } => ToolContent::Document {
                media_type,
                data,
                title,
            },
        })
        .collect();
    let rendering = result.rendering.map(|rendering| match rendering {
        ClientRendering::Text { text } => Rendering::Text { text },
        ClientRendering::Markdown { text } => Rendering::Markdown { text },
        ClientRendering::Diff { files } => Rendering::Diff {
            files: files
                .into_iter()
                .map(|file| FileDiff {
                    path: file.path,
                    unified: file.unified,
                })
                .collect(),
        },
    });
    ToolOutput {
        content,
        structured: result.structured,
        rendering,
    }
}

/// Inspect full journal facts that are needed to project events after a cursor.
pub(super) fn project(
    store: &dyn ObjectStore,
    state: &mut SessionState,
    row: RawEvent,
    visible: bool,
) -> Result<Option<ClientEvent>, ApiError> {
    let command = client_id(&row);
    let at = row.event_ref();
    let seq = row.seq;
    let time = row.recorded_at;
    let attribution = row.attribution.clone().unwrap_or_default();
    let event = AnyEvent::from_raw(row)?;
    state.apply(&event)?;
    if !visible {
        return Ok(None);
    }
    let JournalEvent::Known(event) = event else {
        return Ok(None);
    };
    let durable = match event.data {
        Payload::SessionCreated(_) => Durable::SessionStarted {},
        Payload::SessionResumed(_) => Durable::SessionResumed {},
        Payload::ConfigApplied(config) if config.layer == ConfigLayer::UserAction => {
            let snapshot: serde_json::Value = read_object(store, config.values_ref)?;
            if snapshot.get("verona_settings").and_then(|v| v.as_str()) != Some("user") {
                return Ok(None);
            }
            let control = serde_json::from_value(snapshot["control"].clone())?;
            Durable::ControlChanged { control }
        }
        Payload::MessageReceived(recv) => {
            let Some(event) = message_event(store, &recv)? else {
                return Ok(None);
            };
            event
        }
        Payload::InvocationPrepared(input) => {
            invocation_started(store, &input, attribution.attempt_id)?
        }
        Payload::InvocationCompleted(step) => {
            let InvocationProgress::OutputReceived { output_ref } = step.progress else {
                return Ok(None);
            };
            let response: DecodedResponse = read_object(store, output_ref)?;
            let Some(reason) = &response.stop else {
                return Ok(None);
            };
            stream::finished(
                step.invocation_id,
                attribution.operation_id,
                stream::completed(reason),
                Some(&response),
            )
        }
        Payload::InvocationFailed(step) => {
            let Some(event) = failed_invocation(store, &step, attribution.operation_id)? else {
                return Ok(None);
            };
            event
        }
        Payload::OperationRequested(op) => {
            let Some(invocation) = op.origin_invocation_id else {
                return Ok(None);
            };
            let call: ToolCallBlock = read_object(store, op.request_ref)?;
            Durable::ToolCallStarted {
                operation: op.id,
                invocation,
                call: call.id.into(),
                tool: call.name,
                arguments: call.arguments,
            }
        }
        Payload::OperationCompleted(settled)
        | Payload::OperationFailed(settled)
        | Payload::OperationCancelled(settled) => {
            let Some(event) = settled_tool(store, state, &settled)? else {
                return Ok(None);
            };
            event
        }
        Payload::OperationOutcomeUnknown(unknown) => {
            let Some(event) = unknown_tool(store, state, unknown)? else {
                return Ok(None);
            };
            event
        }
        Payload::ContextTransitionCommitted(t) => {
            let Some(event) = scope_change(store, state, &t)? else {
                return Ok(None);
            };
            event
        }
        _ => return Ok(None),
    };
    let mut out = DurableEvent::new(at.session_id, seq, at.event_id, time, durable);
    out.command = command;
    Ok(Some(out.into()))
}

fn settled_tool(
    store: &dyn ObjectStore,
    state: &SessionState,
    settled: &OperationSettled,
) -> Result<Option<Durable>, ApiError> {
    let Some(op) = state.operations.get(settled.operation_id) else {
        return Ok(None);
    };
    if op.origin_invocation_id.is_none() {
        return Ok(None);
    }
    let (result, denied) = if let Some(reference) = settled.result_ref {
        let value: serde_json::Value = read_object(store, reference)?;
        let denied = value.get("denial").is_some_and(|v| !v.is_null());
        (output(serde_json::from_value(value)?), denied)
    } else {
        (ToolOutput::default(), false)
    };
    let status = match op.state {
        OperationState::Cancelled => ToolCallStatus::Cancelled,
        _ if denied => ToolCallStatus::Denied,
        OperationState::Completed => ToolCallStatus::Succeeded,
        _ => ToolCallStatus::Failed,
    };
    Ok(Some(Durable::ToolCallFinished {
        operation: op.id,
        status,
        result,
    }))
}

fn failed_invocation(
    store: &dyn ObjectStore,
    step: &InvocationProgressed,
    operation: Option<OperationId>,
) -> Result<Option<Durable>, ApiError> {
    Ok(Some(match step.progress {
        InvocationProgress::Failed { error_ref } => {
            let failure: FailureRecord = read_object(store, error_ref)?;
            stream::finished(
                step.invocation_id,
                operation,
                failure.outcome(),
                failure.partial.as_ref(),
            )
        }
        InvocationProgress::OutcomeUnknown => stream::finished(
            step.invocation_id,
            operation,
            verona_protocol::event::InvocationOutcome::Failed {
                error: verona_protocol::event::ErrorInfo::new(
                    verona_protocol::event::ErrorKind::Internal,
                    crate::recovery::INVOCATION_UNKNOWN,
                ),
            },
            None,
        ),
        _ => return Ok(None),
    }))
}

fn unknown_tool(
    store: &dyn ObjectStore,
    state: &SessionState,
    unknown: OperationOutcomeUnknown,
) -> Result<Option<Durable>, ApiError> {
    let Some(op) = state.operations.get(unknown.operation_id) else {
        return Ok(None);
    };
    if op.origin_invocation_id.is_none() {
        return Ok(None);
    }
    let result = if let Some(reference) = unknown.reason_ref {
        let object = store.get(&Digest::from_bytes(*reference.digest()))?;
        if let Ok(result) = serde_json::from_slice::<ToolResult>(&object.bytes) {
            output(result)
        } else if object.meta.media_type == verona_store::objects::MediaType::TEXT_UTF8 {
            ToolOutput::text(String::from_utf8(object.bytes)?)
        } else {
            ToolOutput::text(format!(
                "The external outcome is unknown. Recorded reason: {reference}"
            ))
        }
    } else {
        ToolOutput::text("The external outcome is unknown.")
    };
    Ok(Some(Durable::ToolCallFinished {
        operation: op.id,
        status: ToolCallStatus::Unknown,
        result,
    }))
}

// The first put of identical bytes fixes their shared media type. Use the
// closure's recorded producer to recognize the model and repair-check item
// encodings instead (#664). An older literal can itself look like JSON.
fn item_headline(outcome: &Outcome, projection: &Projection, t: &ContextTransition) -> bool {
    projection.first_hand
        && projection.defined_by == outcome.defined_by
        && match (&projection.authored_by, outcome.source_refs.as_slice()) {
            (
                ActorRef::Model {
                    invocation_id: Some(author),
                },
                [SourceRef::Invocation { invocation_id }],
            ) => author == invocation_id,
            (ActorRef::Harness, [SourceRef::Operation { .. }]) => t
                .trigger
                .as_ref()
                .is_some_and(|trigger| trigger.kind.as_str() == crate::checks::CHECK_PASSED),
            _ => false,
        }
}

// Unwrap only one canonical text item. Keep richer records intact.
fn headline_text(raw: String, is_item: bool) -> Result<String, ApiError> {
    if is_item
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw)
        && let Some(text) = value["content"][0]["text"].as_str()
        && value == serde_json::to_value(Item::text(Role::User, text))?
    {
        return Ok(text.to_owned());
    }
    Ok(raw)
}

fn scope_change(
    store: &dyn ObjectStore,
    state: &SessionState,
    t: &ContextTransition,
) -> Result<Option<Durable>, ApiError> {
    if let ([attempt], []) = (t.opened.as_slice(), t.closed.as_slice()) {
        let Some(scope) = state.scopes.get(attempt.scope_id) else {
            return Ok(None);
        };
        let object = store.get(&Digest::from_bytes(*scope.shown_goal_ref().digest()))?;
        let goal = if object.meta.media_type == verona_store::objects::MediaType::JSON {
            serde_json::from_slice(&object.bytes)?
        } else if super::model_scope_goal(state, scope)
            && let Ok(text) = serde_json::from_slice::<String>(&object.bytes)
        {
            text
        } else {
            String::from_utf8(object.bytes)?
        };
        Ok(Some(Durable::ScopeEntered {
            scope: scope.id(),
            attempt: attempt.id,
            parent_attempt: attempt.parent_attempt_id,
            retry_of: attempt.retry_of,
            goal,
        }))
    } else if let ([], [closure]) = (t.opened.as_slice(), t.closed.as_slice()) {
        let Some(attempt) = state.attempts.get(closure.attempt_id) else {
            return Ok(None);
        };
        let disposition: Disposition =
            serde_json::from_value(serde_json::to_value(closure.disposition)?)?;
        let headline = closure
            .outcome_id
            .and_then(|id| state.context.outcome(id))
            .and_then(|outcome| {
                let p = outcome.projection(&Rung::HEADLINE)?;
                Some((p.content_ref?, item_headline(outcome, p, t)))
            })
            .map(|(reference, is_item)| {
                let object = store.get(&Digest::from_bytes(*reference.digest()))?;
                headline_text(String::from_utf8(object.bytes)?, is_item)
            })
            .transpose()?;
        Ok(Some(Durable::ScopeClosed {
            scope: attempt.scope_id,
            attempt: attempt.id,
            disposition,
            outcome: closure.outcome_id,
            headline,
        }))
    } else {
        Ok(None)
    }
}

pub(super) fn frozen_identity(
    store: &dyn ObjectStore,
    input: &InvocationInput,
) -> Result<(FrozenModelConfig, RoleId, ProviderId), ApiError> {
    let frozen: FrozenModelConfig = read_object(store, input.model_config_ref)?;
    let (role, provider) = if let Some(reference) = frozen.role_resolution_ref {
        let resolution: RecordedResolution = read_object(store, reference)?;
        (resolution.role, resolution.provider)
    } else {
        (
            RoleId::new("main"),
            crate::roles::primary_provider(&input.adapter_id),
        )
    };
    Ok((frozen, role, provider))
}

fn invocation_started(
    store: &dyn ObjectStore,
    input: &InvocationInput,
    attempt: Option<AttemptId>,
) -> Result<Durable, ApiError> {
    let (frozen, role, provider) = frozen_identity(store, input)?;
    let effort = frozen
        .config
        .reasoning
        .and_then(|r| r.effort)
        .map(|e| serde_json::from_value(serde_json::to_value(e)?))
        .transpose()?;
    Ok(Durable::InvocationStarted {
        invocation: input.invocation_id,
        attempt,
        role,
        provider,
        model: frozen.config.model,
        effort,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn canonical_headlines_unwrap_once_and_legacy_text_remains_literal(text: String) {
            let raw = serde_json::to_string(&Item::text(Role::User, &text)).unwrap();
            prop_assert_eq!(headline_text(raw.clone(), true).unwrap(), text);
            prop_assert_eq!(headline_text(raw.clone(), false).unwrap(), raw);
        }
    }

    #[test]
    fn recorded_attachment_references_still_replay_beside_literal_paths() {
        use serde_json::json;
        use verona_model::{
            id::{IdGen, SequentialIdGen},
            message::MessageReceived,
        };
        use verona_store::objects::{MediaType, MemoryObjectStore};

        let store = MemoryObjectStore::new();
        let ids = SequentialIdGen::new();
        let target = ids.next_id();
        let receipt = ObjectRef::of(b"attachment receipt").to_string();
        // An earlier engine wrote `attachment` parts; newer ones also write `attachment_path`.
        for (parts, expected) in [
            (
                json!([{"kind":"text","text":"Compare."},{"kind":"attachment","reference":"notes#L1"}]),
                vec![
                    InputPart::text("Compare."),
                    InputPart::Attachment {
                        reference: "notes#L1".into(),
                    },
                ],
            ),
            (
                json!([{"kind":"attachment_path","path":"/w/notes#L12"}]),
                vec![InputPart::AttachmentPath {
                    path: "/w/notes#L12".into(),
                    lines: None,
                }],
            ),
            (
                json!([{"kind":"attachment_path","path":"/w/a.rs","lines":{"start":10,"end":20}}]),
                vec![InputPart::AttachmentPath {
                    path: "/w/a.rs".into(),
                    lines: verona_protocol::command::LineRange::new(10, 20),
                }],
            ),
        ] {
            let record = json!({
                "role": "user",
                "content": [{"type": "text", "text": "User attachment from \"notes\"."}],
                "input_sources": [receipt],
                "submitted_parts": parts,
            });
            let bytes = serde_json::to_vec(&record).unwrap();
            store.put(&MediaType::JSON, &bytes).unwrap();
            let recv = MessageReceived {
                message_id: ids.next_id(),
                from: ActorRef::User,
                target_session_id: target,
                target_attempt_id: None,
                origin: None,
                in_reply_to: None,
                content_ref: ObjectRef::of(&bytes),
            };
            let Some(Durable::MessageReceived { content, .. }) =
                message_event(&store, &recv).unwrap()
            else {
                panic!("a user message receipt for {parts}");
            };
            assert_eq!(content, expected);
            assert_eq!(serde_json::to_value(&content).unwrap(), parts);
        }
    }

    #[test]
    fn headline_reading_leaves_other_records_intact() {
        for original in [
            r#"{"role":"user","content":[{"type":"text","text":"x","unknown":1}]}"#,
            r#"{"role":"assistant","content":[{"type":"text","text":"x"}]}"#,
            r#"{"role":"user","content":[{"type":"text","text":"x"},{"type":"text","text":"y"}]}"#,
            "Already plain",
        ] {
            assert_eq!(headline_text(original.into(), true).unwrap(), original);
        }
    }

    #[test]
    fn tool_output_mirrors_every_content_and_rendering_variant() {
        use crate::r#loop::{FIXTURE_SECRET, every_tool_output};
        use base64::prelude::{BASE64_STANDARD, Engine as _};

        let content = vec![
            ToolContent::Text {
                text: format!("text {FIXTURE_SECRET}"),
            },
            ToolContent::Image {
                media_type: "image/png".into(),
                data: BASE64_STANDARD.encode(format!("image {FIXTURE_SECRET}")),
            },
            ToolContent::Document {
                media_type: "text/plain".into(),
                data: BASE64_STANDARD.encode("plain document"),
                title: format!("{FIXTURE_SECRET}.txt"),
            },
        ];
        let renderings = [
            Rendering::Text {
                text: format!("text {FIXTURE_SECRET}"),
            },
            Rendering::Markdown {
                text: format!("*{FIXTURE_SECRET}*"),
            },
            Rendering::Diff {
                files: vec![FileDiff {
                    path: format!("{FIXTURE_SECRET}.rs"),
                    unified: format!("+{FIXTURE_SECRET}\n"),
                }],
            },
        ];
        let results = every_tool_output();
        assert_eq!(results.len(), renderings.len());
        for (result, rendering) in results.into_iter().zip(renderings) {
            // The serde round trip this conversion replaced produced the same
            // wire form.
            let sent = serde_json::to_value(&result.rendering).unwrap();
            let output = output(result);
            assert_eq!(output.content, content);
            assert_eq!(serde_json::to_value(&output.rendering).unwrap(), sent);
            assert_eq!(output.rendering, Some(rendering));
        }
    }
}
