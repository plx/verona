//! Immutable notes, exports and first-hand outcome projections (#113, #664).

use super::{
    Command,
    lifecycle::{DraftError, ScopeAction, ScopeCall},
};
use crate::r#loop::LoopError;
use crate::session::{EventDraft, Session, SessionError};
use serde_json::Value;
use verona_content::item::{Item, Role};
use verona_model::apply::{AnyEvent, Payload};
use verona_model::event::EventKind;
use verona_model::id::{AttemptId, ProjectionId, Seq};
use verona_model::operation::OperationAnchor;
use verona_model::outcome::{Elided, Note, Outcome, Projection, Rung};
use verona_model::refs::{ActorRef, EventRef, ExportRef, NoteRef, SourceRef};
use verona_model::state::SessionState;
use verona_store::objects::ObjectStore;
use verona_tools::result::ToolResult;
use verona_tools::tool::Tool;
use verona_tools::validate::CompiledSchema;

impl ScopeCall<'_> {
    pub(super) fn record_or_offer(
        &self,
        s: &Session,
        refusal: Option<&str>,
    ) -> Result<ScopeAction, LoopError> {
        #[expect(
            clippy::unwrap_in_result,
            clippy::expect_used,
            reason = "the built-in scope tool schemas are fixed and valid"
        )]
        let schema = CompiledSchema::compile(&self.command.input_schema())
            .expect("built-in scope tool schema");
        let error = refusal.map(ToOwned::to_owned).or_else(|| {
            schema
                .validate(&self.call.arguments)
                .err()
                .map(|e| e.to_string())
        });
        let mut events = Vec::new();
        let args = &self.call.arguments;
        let result = if let Some(error) = error {
            ToolResult::error(error)
        } else {
            match self.command {
                Command::Rewind | Command::Fold => self.offer_cuts(s)?,
                Command::Succeed => match self.read_goal(s) {
                    Ok(goal) => goal,
                    Err(DraftError::Refuse(message)) => ToolResult::error(message),
                    Err(DraftError::Engine(e)) => return Err(*e),
                },
                Command::Note | Command::Export => {
                    let at = s.event_ref(s.next_id());
                    let (payload, message) = if self.command == Command::Note {
                        let note = Note {
                            id: s.next_id(),
                            text_ref: s.put_json(&args["text"])?,
                            source_refs: vec![SourceRef::Invocation {
                                invocation_id: self.invocation,
                            }],
                            metadata: args.get("metadata").and_then(Value::as_object).cloned(),
                            defined_by: at,
                        };
                        let message = format!("Recorded note {}.", note.id);
                        (Payload::NoteRecorded(note), message)
                    } else {
                        #[expect(
                            clippy::expect_used,
                            reason = "the arguments passed the schema above, which requires a string kind"
                        )]
                        let export = ExportRef {
                            id: s.next_id(),
                            kind: args["kind"].as_str().expect("validated kind").into(),
                            descriptor_ref: s.put_json(&args["descriptor"])?,
                        };
                        let message = format!("Recorded export {}.", export.id);
                        (Payload::ExportRecorded(export), message)
                    };
                    events.push(EventDraft::new(
                        at.event_id,
                        ActorRef::Model {
                            invocation_id: Some(self.invocation),
                        },
                        payload,
                    ));
                    ToolResult::text(message)
                }
                _ => unreachable!("lifecycle changes have their own decision"),
            }
        };
        Ok(ScopeAction {
            result,
            events,
            replaces_result: false,
        })
    }

    pub(super) fn outcome(
        &self,
        s: &Session,
        attempt_id: AttemptId,
        at: EventRef,
        narrative: Option<&str>,
        structured: Option<&Value>,
    ) -> Result<(Outcome, ProjectionId), DraftError> {
        let headline = self.call.arguments.get("headline").and_then(Value::as_str);
        if let Some(text) = headline
            && (text.trim().is_empty()
                || text.contains([
                    '\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}',
                ]))
        {
            return Err(DraftError::Refuse(
                "The headline must be one nonblank line.".into(),
            ));
        }
        let rendered = narrative
            .map(ToOwned::to_owned)
            .into_iter()
            .chain(structured.map(Value::to_string))
            .collect::<Vec<_>>();
        let projection = |rung, content_ref| Projection {
            id: s.next_id(),
            rung,
            content_ref,
            selected_entries: vec![],
            stated_facts: vec![],
            elided: Elided::default(),
            authored_by: ActorRef::Model {
                invocation_id: Some(self.invocation),
            },
            first_hand: true,
            defined_by: at,
        };
        let result = if rendered.is_empty() {
            None
        } else {
            Some(s.put_json(&Item::text(Role::User, rendered.join("\n")))?)
        };
        let selected = projection(Rung::RESULT, result);
        let id = selected.id;
        let mut projections = vec![selected];
        if let Some(text) = headline {
            let content = s.put_json(&Item::text(Role::User, text))?;
            projections.push(projection(Rung::HEADLINE, Some(content)));
        }
        let (notes, exports) = artifacts(s, attempt_id)?;
        let outcome = Outcome {
            id: s.next_id(),
            attempt_id,
            narrative_ref: narrative.map(|text| s.put_json(&text)).transpose()?,
            structured_ref: structured.map(|v| s.put_json(v)).transpose()?,
            projections,
            notes,
            exports,
            source_refs: vec![SourceRef::Invocation {
                invocation_id: self.invocation,
            }],
            signal_id: None,
            contract_check: None,
            template_ref: None,
            defined_by: at,
        };
        Ok((outcome, id))
    }
}

/// Object metadata describes the first put of these bytes. Replay can decode
/// a JSON string only when the defining model event links this note to its
/// own scope tool request. Other writers can store JSON-looking literal text.
pub(super) fn note_text(
    store: &dyn ObjectStore,
    state: &SessionState,
    note: &Note,
) -> Result<String, crate::api::ApiError> {
    let bytes = store.get(note.text_ref.as_digest())?.bytes;
    if let Some(op) = state.operations.for_note(note.id)
        // The scheduler anchors every scope tool to the session.
        && op.anchor == OperationAnchor::Session
        && let [SourceRef::Invocation { invocation_id }] = note.source_refs.as_slice()
        && op.origin_invocation_id == Some(*invocation_id)
        && let Ok(call) = serde_json::from_slice::<Value>(&store.get(op.request_ref.as_digest())?.bytes)
        && call["id"].is_string()
        && call["name"] == Command::Note.name()
        && call["authorization"]["decision"]["tool"] == Command::Note.name()
        && call["authorization"]["denial"].is_null()
        && let Some(text) = call["arguments"]["text"].as_str()
    {
        let decoded: String = serde_json::from_slice(&bytes)?;
        if decoded == text {
            return Ok(decoded);
        }
    }
    Ok(String::from_utf8(bytes)?)
}

/// Read the original records once at closure. The journal envelope preserves
/// ownership across cuts without copying a descendant's notes into its parent.
pub(crate) fn artifacts(
    s: &Session,
    attempt: AttemptId,
) -> Result<(Vec<NoteRef>, Vec<ExportRef>), SessionError> {
    let mut notes = Vec::new();
    let mut exports = Vec::new();
    if s.state().attempts.get(attempt).is_none() {
        return Ok((notes, exports));
    }
    for row in s
        .env()
        .journal
        .read_events(&s.id(), Seq::ZERO)
        .map_err(SessionError::Journal)?
    {
        if !matches!(
            row.kind,
            EventKind::NoteRecorded | EventKind::ExportRecorded
        ) || row.attribution.as_ref().and_then(|a| a.attempt_id) != Some(attempt)
        {
            continue;
        }
        let seq = row.seq;
        if let AnyEvent::Known(event) =
            AnyEvent::from_raw(row).map_err(|source| SessionError::Decode { seq, source })?
        {
            match event.data {
                Payload::NoteRecorded(note) => notes.push(NoteRef {
                    session_id: s.id(),
                    note_id: note.id,
                }),
                Payload::ExportRecorded(export) => exports.push(export),
                _ => {}
            }
        }
    }
    Ok((notes, exports))
}
