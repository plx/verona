//! Independent donor and recipient journals for operation transfer (spec 12.2, #515).

#![cfg(test)]

use proptest::prelude::*;
use verona_model::{
    apply::{AnyEvent, Event, Payload, apply_event},
    event::RawEvent,
    id::{IdGen, ObjectRef, OperationId, Seq, SequentialIdGen, SessionId},
    operation::{
        OperationAdopted, OperationAnchor, OperationCancellationRequested, OperationDisposition,
        OperationDispositionKind, OperationOutcomeUnknown, OperationOwner, OperationRecord,
        OperationSettled, OperationStarted, OperationState,
    },
    refs::{ActorRef, EventRef, Timestamp},
    session::SessionCreated,
    state::SessionState,
};

struct Journal<'a> {
    ids: &'a SequentialIdGen,
    id: SessionId,
    rows: Vec<Vec<u8>>,
}

impl<'a> Journal<'a> {
    fn new(ids: &'a SequentialIdGen) -> Self {
        let mut journal = Self {
            ids,
            id: ids.next_id(),
            rows: Vec::new(),
        };
        journal.push(Payload::SessionCreated(SessionCreated {}), &[]);
        journal
    }

    fn reopen(&self) -> SessionState {
        let events: Vec<_> = self
            .rows
            .iter()
            .map(|row| {
                let raw: RawEvent = serde_json::from_slice(row).expect("read stored envelope");
                AnyEvent::from_raw(raw).expect("decode operation event")
            })
            .collect();
        SessionState::replay(&events).expect("reopen recorded session")
    }

    fn event(&self, data: Payload, causes: &[EventRef]) -> Event {
        let seq = self.rows.len() as u64 + 1;
        Event {
            id: self.ids.next_id(),
            session_id: self.id,
            seq: Seq::new(seq),
            recorded_at: Timestamp::from_millis(0),
            occurred_at: None,
            schema_version: data.current_schema_version(),
            kind: data.kind(),
            actor: ActorRef::Harness,
            caused_by: causes.to_vec(),
            attribution: None,
            command_id: None,
            data,
            unknown_fields: serde_json::Map::new(),
        }
    }

    fn push(&mut self, data: Payload, causes: &[EventRef]) -> EventRef {
        let event = self.event(data, causes);
        apply_event(&mut self.reopen(), &event).expect("apply valid operation event");
        let at = event.event_ref();
        let raw = AnyEvent::Known(event).to_raw().expect("encode payload");
        self.rows
            .push(serde_json::to_vec(&raw).expect("write journal envelope"));
        at
    }

    fn rejects(&self, data: Payload, causes: &[EventRef]) {
        let mut state = self.reopen();
        let before = state.clone();
        assert!(apply_event(&mut state, &self.event(data, causes)).is_err());
        assert_eq!(state, before);
    }

    fn give(&mut self, operation_id: OperationId, to: SessionId) -> OperationAdopted {
        let disposition = OperationDisposition {
            operation_id,
            disposition: OperationDispositionKind::Transferred,
            new_owner: Some(OperationOwner::Session(to)),
        };
        self.push(Payload::OperationTransferred(disposition), &[]);
        // The donating process can stop now. The receiver only needs the
        // original journal to recover the immutable receipt and exact state.
        let recovered = self.reopen();
        assert!(
            recovered
                .operations
                .adoption_for(operation_id, self.id, OperationAnchor::Session)
                .is_none()
        );
        recovered
            .operations
            .adoption_for(operation_id, to, OperationAnchor::Session)
            .expect("donor authorized transfer to recipient")
    }
}

proptest! {
    #[test]
    fn outstanding_work_moves_once_and_only_the_owner_can_settle(phase in 0..4u8, return_to_donor in any::<bool>()) {
        let ids = SequentialIdGen::new();
        let mut donor = Journal::new(&ids);
        let mut recipient = Journal::new(&ids);
        let id = ids.next_id();
        let request = OperationRecord::requested(
            id, donor.id, Some(ids.next_id()), Some(ids.next_id()), ObjectRef::of(b"request"),
        );
        donor.push(Payload::OperationRequested(request.clone()), &[]);
        let state = match phase {
            0 => OperationState::Requested,
            1 => {
                donor.push(Payload::OperationStarted(OperationStarted { operation_id: id }), &[]);
                OperationState::Running
            }
            2 => {
                donor.push(Payload::OperationCancellationRequested(OperationCancellationRequested {
                    operation_id: id,
                }), &[]);
                OperationState::CancellationRequested
            }
            _ => {
                donor.push(Payload::OperationOutcomeUnknown(OperationOutcomeUnknown {
                    operation_id: id, reason_ref: None,
                }), &[]);
                OperationState::Unknown
            }
        };
        let adoption = donor.give(id, recipient.id);
        let cause = adoption.transfer.transferred_by;
        let donated = donor.reopen();
        prop_assert_eq!(donated.operations.get(id).expect("recorded operation").state, OperationState::Transferred);
        prop_assert_eq!(donated.operations.outstanding().count(), 0);
        prop_assert!(recipient.reopen().operations.get(id).is_none());
        prop_assert!(!recipient.reopen().operations.has_adopted(cause));

        let completed = Payload::OperationCompleted(OperationSettled {
            operation_id: id, result_ref: Some(ObjectRef::of(b"result")),
        });
        donor.rejects(completed.clone(), &[]);
        recipient.rejects(Payload::OperationAdopted(adoption.clone()), &[]);
        let mut wrong = adoption.clone();
        wrong.transfer.recipient = donor.id;
        recipient.rejects(Payload::OperationAdopted(wrong), &[cause]);
        let mut bad_anchor = adoption.clone();
        bad_anchor.anchor = OperationAnchor::Attempt(ids.next_id());
        recipient.rejects(Payload::OperationAdopted(bad_anchor), &[cause]);
        recipient.push(Payload::OperationAdopted(adoption.clone()), &[cause]);
        let received = recipient.reopen();
        prop_assert!(received.operations.has_adopted(cause));
        let record = received.operations.get(id).expect("recorded operation");
        prop_assert_eq!(record.state, state);
        prop_assert_eq!(record.session_id, recipient.id);
        prop_assert_eq!(record.request_ref, request.request_ref);
        prop_assert_eq!(record.origin_invocation_id, request.origin_invocation_id);
        prop_assert_eq!(record.origin_attempt_id, request.origin_attempt_id);
        prop_assert_eq!(record.anchor, OperationAnchor::Session);
        prop_assert_eq!(received.operations.outstanding().count(), 1);

        if return_to_donor {
            let back = recipient.give(id, donor.id);
            let back_cause = back.transfer.transferred_by;
            donor.push(Payload::OperationAdopted(back), &[back_cause]);
            donor.push(completed, &[]);
            prop_assert_eq!(donor.reopen().operations.get(id).expect("recorded operation").state, OperationState::Completed);
        } else {
            recipient.push(completed, &[]);
            prop_assert_eq!(recipient.reopen().operations.get(id).expect("recorded operation").state, OperationState::Completed);
        }
        recipient.rejects(Payload::OperationAdopted(adoption), &[cause]);
    }
}
