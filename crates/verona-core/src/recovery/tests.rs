//! Recovery is idempotent at every durable dispatch or operation boundary.

use super::*;
use crate::prepare::RequestPreamble;
use crate::session::SessionEnv;
use proptest::prelude::*;
use std::sync::Arc;
use verona_content::item::Role;
use verona_model::invocation::InvocationInput;
use verona_model::operation::{OperationCancellationRequested, OperationStarted};
use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};

fn fixture() -> Session {
    let env = SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().expect("journal")),
        Arc::new(MemoryObjectStore::new()),
    );
    let mut s = Session::create(env).expect("session");
    s.start_epoch(&RequestPreamble::default()).expect("epoch");
    s.receive_user_message(&Item::text(Role::User, "test"))
        .expect("user input");
    s
}

fn record(s: &mut Session, payload: Payload) {
    s.commit(vec![EventDraft::new(
        s.next_id(),
        ActorRef::Harness,
        payload,
    )])
    .expect("commit test event");
}

fn invocation(s: &mut Session, last: usize) -> InvocationId {
    let epoch = s.epoch().expect("epoch");
    let id = s.next_id();
    let object = s.put_json(&"fixture").expect("object");
    let input = InvocationInput {
        invocation_id: id,
        context_revision_id: s.state().head_revision_id.expect("selected"),
        epoch_id: epoch.id,
        preamble_ref: epoch.preamble_ref,
        observed_through_seq: s.head(),
        included_source_refs: vec![],
        control_revision_ref: s.state().session.created_by.expect("session creation"),
        adapter_id: "scripted".into(),
        adapter_version: "1".into(),
        model_config_ref: object,
        request_ref: object,
        source_map_ref: None,
        omitted_bound_content: vec![],
        cache_marks: None,
        reported_transformations_ref: None,
    };
    record(s, Payload::InvocationPrepared(input));
    for progress in [
        InvocationProgress::DispatchIntended,
        InvocationProgress::DispatchAttempted { attempt_ref: None },
        InvocationProgress::Acknowledged,
        InvocationProgress::OutputReceived { output_ref: object },
    ]
    .into_iter()
    .take(last)
    {
        let completed = matches!(progress, InvocationProgress::OutputReceived { .. });
        let step = InvocationProgressed {
            invocation_id: id,
            progress,
        };
        record(
            s,
            if completed {
                Payload::InvocationCompleted(step)
            } else {
                Payload::InvocationDispatched(step)
            },
        );
    }
    id
}

fn operation(s: &mut Session, phase: u8) -> OperationId {
    let id = s.next_id();
    let reference = s
        .put_json(&ToolResult::text("outcome"))
        .expect("retained result");
    record(
        s,
        Payload::OperationRequested(OperationRecord::requested(
            id,
            s.id(),
            None,
            None,
            reference,
        )),
    );
    if phase > 0 {
        record(
            s,
            Payload::OperationStarted(OperationStarted { operation_id: id }),
        );
    }
    let settled = OperationSettled {
        operation_id: id,
        result_ref: Some(reference),
    };
    let end = match phase {
        0 | 1 => return id,
        2 => Payload::OperationCancellationRequested(OperationCancellationRequested {
            operation_id: id,
        }),
        3 => Payload::OperationOutcomeUnknown(OperationOutcomeUnknown {
            operation_id: id,
            reason_ref: Some(reference),
        }),
        4 => Payload::OperationCompleted(settled),
        5 => Payload::OperationFailed(settled),
        _ => Payload::OperationCancelled(settled),
    };
    record(s, end);
    id
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]
    #[test]
    fn replay_recovers_each_crash_boundary_once(phase in 0usize..5, phases in proptest::collection::vec(0u8..7,0..7)) {
        let mut s = fixture();
        let id = invocation(&mut s, phase);
        let ops: Vec<_> = phases.iter().map(|p| operation(&mut s, *p)).collect();
        let mut opened = Session::open(s.env().clone(), s.id()).unwrap();
        reconcile(&mut opened).unwrap();
        let recovered = opened.state().invocations.get(id).unwrap();
        let expected_dispatch = match phase {
            0 => DispatchStatus::Failed,
            4 => DispatchStatus::Responded,
            _ => DispatchStatus::Unknown,
        };
        prop_assert_eq!(&recovered.input, &s.state().invocations.get(id).unwrap().input);
        prop_assert_eq!(recovered.model_received(), phase >= 3);
        prop_assert_eq!(recovered.status, expected_dispatch);
        for (phase, id) in phases.into_iter().zip(ops) {
            let op = opened.state().operations.get(id).unwrap();
            let original = s.state().operations.get(id).unwrap();
            let expected = match phase {
                0 | 6 => OperationState::Cancelled,
                1..=3 => OperationState::Unknown,
                4 => OperationState::Completed,
                _ => OperationState::Failed,
            };
            prop_assert_eq!(op.request_ref, original.request_ref);
            prop_assert_eq!(op.state, expected);
            if phase >= 4 {
                prop_assert_eq!(op.result_ref, original.result_ref);
            }
        }
        let head = opened.head();
        let mut again = Session::open(opened.env().clone(), opened.id()).unwrap();
        reconcile(&mut again).unwrap();
        prop_assert_eq!(again.head(), head);
        prop_assert_eq!(again.state(), opened.state());
    }
}
