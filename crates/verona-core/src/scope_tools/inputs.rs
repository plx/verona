//! The exact pressure and outstanding work shown before a finishing decision (#113).

use verona_content::item::{Item, Role};
use verona_model::apply::Payload;
use verona_model::entry::EntryBody;
use verona_model::id::{AttemptId, InvocationId, ObjectRef};
use verona_model::proposal::InformedBy;
use verona_model::refs::{ActorRef, SourceRef};
use verona_model::transition::{Append, NewEntry, append};
use verona_model::tree::Path;

use super::Command;
use crate::controls::read_object;
use crate::r#loop::LoopError;
use crate::session::{EventDraft, Session};

const NOTICE_SOURCE: &[u8] = b"Verona scope finishing decision inputs v1";

fn latest(path: &Path, attempt: AttemptId) -> Option<ObjectRef> {
    let marker = ObjectRef::of(NOTICE_SOURCE);
    path.iter_rev().find_map(|entry| {
        let EntryBody::Content {
            source_refs,
            origin_attempt_id: Some(origin),
            ..
        } = &entry.body
        else {
            return None;
        };
        match source_refs.as_slice() {
            [
                SourceRef::Object { object: tag },
                SourceRef::Object { object: inputs },
                ..,
            ] if *origin == attempt && *tag == marker => Some(*inputs),
            _ => None,
        }
    })
}

pub(crate) fn show_inputs(session: &mut Session) -> Result<(), LoopError> {
    let state = session.state();
    let Some(top) = state.context.stack()?.top().copied() else {
        return Ok(());
    };
    let mut outstanding: Vec<_> = state
        .operations
        .outstanding_anchored_to(top.attempt_id)
        .map(|o| o.id)
        .collect();
    outstanding.sort();
    let inputs = InformedBy {
        pressure: state.pressure_event,
        outstanding_operations: outstanding,
    };
    let reference = session.put_json(&inputs)?;
    let path = state.context.head().ok_or(LoopError::NoEpoch)?;
    if latest(path, top.attempt_id) == Some(reference) {
        return Ok(());
    }
    let pressure = state
        .pressure
        .map_or("unmeasured".to_owned(), |p| p.tier.as_str().to_owned());
    let operations = if inputs.outstanding_operations.is_empty() {
        "none".to_owned()
    } else {
        inputs
            .outstanding_operations
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let item = Item::text(
        Role::User,
        format!(
            "Current scope status. Context pressure: {pressure}. Outstanding operations: {operations}."
        ),
    );
    let marker = session.put(&verona_store::objects::MediaType::TEXT_UTF8, NOTICE_SOURCE)?;
    let mut sources = vec![
        SourceRef::Object { object: marker },
        SourceRef::Object { object: reference },
    ];
    sources.extend(inputs.pressure.map(|event| SourceRef::Event { event }));
    sources.extend(
        inputs
            .outstanding_operations
            .into_iter()
            .map(|operation_id| SourceRef::Operation { operation_id }),
    );
    let id = session.next_id();
    let tx = append(
        state,
        Append {
            expected_head: state.head_revision_id,
            revision_id: session.next_id(),
            added: vec![NewEntry::new(
                session.next_id(),
                EntryBody::Content {
                    content_ref: session.put_json(&item)?,
                    source_refs: sources,
                    origin_attempt_id: Some(top.attempt_id),
                    protocol_group_id: None,
                },
            )],
            defined_by: session.event_ref(id),
        },
    )?;
    session.commit(vec![EventDraft::new(
        id,
        ActorRef::Harness,
        Payload::ContextTransitionCommitted(Box::new(tx)),
    )])?;
    Ok(())
}

pub(crate) fn shown_inputs(
    s: &Session,
    invocation: InvocationId,
    command: Command,
) -> Result<Option<InformedBy>, LoopError> {
    if command != Command::Finish {
        return Ok(None);
    }
    let state = s.state();
    let Some(attempt) = state.context.stack()?.top().map(|f| f.attempt_id) else {
        return Ok(None);
    };
    let snapshot = state
        .invocations
        .get(invocation)
        .and_then(|record| state.context.revision(record.input.context_revision_id))
        .and_then(|revision| state.context.tree()?.path_to(revision.head));
    snapshot
        .as_ref()
        .and_then(|path| latest(path, attempt))
        .map(|object| read_object(s, object).map_err(Into::into))
        .transpose()
}
