//! Private, session-level evaluation datasets on the existing export schema (#255).

use serde::{Deserialize, Serialize};
use verona_model::{
    apply::{AnyEvent, Payload},
    event::{Attribution, EventKind},
    id::Seq,
    refs::{ActorRef, EventRef, ExportRef},
};

use super::{ConsultationError, Request, ResultRecord, Session, SessionError};
use crate::session::EventDraft;

/// A self-contained immutable decision dataset. Its lifetime is that of the
/// owning session. The input and result are linked by a same-journal event
/// reference, with no live dependencies on model handles or configuration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case", deny_unknown_fields)]
pub enum Record {
    /// Intent, with the exact question and retained state.
    Prepared {
        /// The policy, identities and input at the cutoff.
        request: Box<Request>,
    },
    /// Outcome including failures and escalations.
    Completed {
        /// A completion references exactly one preparation.
        result: Box<ResultRecord>,
    },
}

pub(super) fn prepare(
    session: &mut Session,
    request: &Request,
) -> Result<EventRef, ConsultationError> {
    write(
        session,
        request,
        &Record::Prepared {
            request: Box::new(request.clone()),
        },
        None,
    )
}

pub(super) fn complete(
    session: &mut Session,
    request: &Request,
    result: &ResultRecord,
) -> Result<EventRef, ConsultationError> {
    write(
        session,
        request,
        &Record::Completed {
            result: Box::new(result.clone()),
        },
        Some(result.prepared),
    )
}

fn write(
    session: &mut Session,
    request: &Request,
    record: &Record,
    cause: Option<EventRef>,
) -> Result<EventRef, ConsultationError> {
    let export = ExportRef {
        id: session.next_id(),
        kind: ExportRef::DECISION_DATASET.into(),
        descriptor_ref: session.put_json(record)?,
    };
    let at = session.event_ref(session.next_id());
    let mut draft = EventDraft::new(
        at.event_id,
        ActorRef::Harness,
        Payload::ExportRecorded(export),
    )
    .attributed(Attribution {
        // An attempt-attributed export would enter its outcome at closure.
        // Preserve the actual attempt only inside the private input.
        attempt_id: None,
        invocation_id: request.subject.invocation(),
        operation_id: request.subject.operation(),
        policy_id: Some(request.config.policy_id.clone()),
    });
    if let Some(cause) = cause {
        draft = draft.caused_by(cause);
    }
    session.commit(vec![draft])?;
    Ok(at)
}

/// Read harness-authored decision records through the writer's applied head.
/// Original decisions remain visible after context replacement. A tool that
/// chooses the same open export kind cannot impersonate a harness record.
///
/// # Errors
/// Returns the first journal, decoding or content-integrity failure.
pub fn records(session: &Session) -> Result<Vec<(EventRef, Record)>, ConsultationError> {
    let mut records = Vec::new();
    for raw in session
        .env()
        .journal
        .read_events(&session.id(), Seq::ZERO)
        .map_err(SessionError::Journal)?
    {
        let seq = raw.seq;
        if seq > session.head() {
            break;
        }
        if raw.kind != EventKind::ExportRecorded || raw.actor != ActorRef::Harness {
            continue;
        }
        if let AnyEvent::Known(event) =
            AnyEvent::from_raw(raw).map_err(|source| SessionError::Decode { seq, source })?
            && let Payload::ExportRecorded(export) = event.data
            && export.kind == ExportRef::DECISION_DATASET
        {
            let record = crate::controls::read_object(session, export.descriptor_ref)?;
            records.push((session.event_ref(event.id), record));
        }
    }
    Ok(records)
}
