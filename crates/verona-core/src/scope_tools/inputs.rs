//! The exact pressure and outstanding work shown before a finishing decision (#113, #621).

use verona_content::item::{Item, Role};
use verona_model::apply::Payload;
use verona_model::entry::EntryBody;
use verona_model::id::{AttemptId, InvocationId, ObjectRef};
use verona_model::invocation::InvocationInput;
use verona_model::pressure::{PressureMeasured, PressureTier};
use verona_model::proposal::InformedBy;
use verona_model::refs::{ActorRef, SourceRef};
use verona_model::transition::{Append, NewEntry, append};
use verona_model::tree::Path;

use super::Command;
use crate::controls::read_object;
use crate::r#loop::LoopError;
use crate::session::{EventDraft, Session};

const NOTICE_SOURCE: &[u8] = b"Verona scope finishing decision inputs v1";
const PRESSURE_SOURCE: &[u8] = b"Verona scope finishing pressure v1";

fn latest(path: &Path, attempt: AttemptId) -> Option<(ObjectRef, ObjectRef)> {
    let marker = ObjectRef::of(NOTICE_SOURCE);
    path.iter_rev().find_map(|entry| {
        let EntryBody::Content {
            content_ref,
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
            ] if *origin == attempt && *tag == marker => Some((*content_ref, *inputs)),
            _ => None,
        }
    })
}

/// Stage an entry only when the visible facts change. The request, including
/// this entry, must still be measured before publishing the notice.
pub(crate) fn notice(
    session: &Session,
    tier: Option<PressureTier>,
    refresh: bool,
) -> Result<Option<EventDraft>, LoopError> {
    let state = session.state();
    let Some(top) = state.context.stack()?.top().copied() else {
        return Ok(None);
    };
    let mut outstanding: Vec<_> = state
        .operations
        .outstanding_anchored_to(top.attempt_id)
        .map(|o| o.id)
        .collect();
    outstanding.sort();
    let inputs = InformedBy {
        pressure: None,
        outstanding_operations: outstanding,
    };
    let pressure = tier.map_or("unmeasured", PressureTier::as_str);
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
    let content_ref = session.put_json(&item)?;
    let path = state.context.head().ok_or(LoopError::NoEpoch)?;
    if !refresh && latest(path, top.attempt_id).is_some_and(|(content, _)| content == content_ref) {
        return Ok(None);
    }
    let reference = session.put_json(&inputs)?;
    let marker = session.put(&verona_store::objects::MediaType::TEXT_UTF8, NOTICE_SOURCE)?;
    let mut sources = vec![
        SourceRef::Object { object: marker },
        SourceRef::Object { object: reference },
    ];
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
                    content_ref,
                    source_refs: sources,
                    origin_attempt_id: Some(top.attempt_id),
                    protocol_group_id: None,
                },
            )],
            defined_by: session.event_ref(id),
        },
    )?;
    Ok(Some(EventDraft::new(
        id,
        ActorRef::Harness,
        Payload::ContextTransitionCommitted(Box::new(tx)),
    )))
}

/// A repeated tier needs no additional context entry. Keep its fresh
/// measurement on the frozen invocation, even across a model switch.
pub(crate) fn commit_inputs(
    session: &mut Session,
    input: &mut InvocationInput,
    notice: Option<EventDraft>,
    pressure: Option<PressureMeasured>,
) -> Result<(), LoopError> {
    let mut drafts = Vec::from_iter(notice);
    if let Some(measured) = pressure {
        let marker = session.put(
            &verona_store::objects::MediaType::TEXT_UTF8,
            PRESSURE_SOURCE,
        )?;
        let id = session.next_id();
        drafts.push(EventDraft::new(
            id,
            ActorRef::Harness,
            Payload::PressureMeasured(measured),
        ));
        input.included_source_refs.extend([
            SourceRef::Object { object: marker },
            SourceRef::Event {
                event: session.event_ref(id),
            },
        ]);
    }
    if !drafts.is_empty() {
        session.commit(drafts)?;
        input.observed_through_seq = session.head();
    }
    Ok(())
}

pub(crate) fn shown_inputs(
    s: &Session,
    invocation: InvocationId,
    command: Command,
) -> Result<Option<InformedBy>, LoopError> {
    if !matches!(command, Command::Finish | Command::Succeed) {
        return Ok(None);
    }
    let state = s.state();
    let Some(attempt) = state.context.stack()?.top().map(|f| f.attempt_id) else {
        return Ok(None);
    };
    let Some(record) = state.invocations.get(invocation) else {
        return Ok(None);
    };
    let snapshot = state
        .context
        .revision(record.input.context_revision_id)
        .and_then(|revision| state.context.tree()?.path_to(revision.head));
    let Some((_, object)) = snapshot.as_ref().and_then(|path| latest(path, attempt)) else {
        return Ok(None);
    };
    let mut facts: InformedBy = read_object(s, object)?;
    // Older inputs carried their evidence only on the context entry.
    if let [
        ..,
        SourceRef::Object { object: tag },
        SourceRef::Event { event },
    ] = record.input.included_source_refs.as_slice()
        && *tag == ObjectRef::of(PRESSURE_SOURCE)
    {
        facts.pressure = Some(*event);
    }
    Ok(Some(facts))
}
