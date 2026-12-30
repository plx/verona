//! Recovery is idempotent at every durable dispatch or operation boundary.

use super::*;
use crate::prepare::{FrozenModelConfig, ModelConfig, RequestPreamble};
use crate::session::SessionEnv;
use proptest::prelude::*;
use std::sync::Arc;
use verona_content::item::Role;
use verona_model::invocation::InvocationInput;
use verona_model::operation::{OperationCancellationRequested, OperationStarted};
use verona_store::{journal::SqliteJournal, objects::MemoryObjectStore};
use verona_types::BilledTokens;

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
        wire_dialect: None,
        model_config_ref: s
            .put_json(&FrozenModelConfig {
                config: ModelConfig::new("fixture"),
                tool_variants: BTreeMap::new(),
                edit_style: None,
                role_resolution_ref: None,
                headers: vec![],
            })
            .unwrap(),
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

#[test]
fn usage_survives_the_gap_between_observing_a_response_and_settling_it() {
    use crate::retry::{TransportAttempt, TransportOutcome};
    use verona_provider::event::{DecodedResponse, Usage};
    let mut s = fixture();
    let unsent = invocation(&mut s, 0);
    let sent = invocation(&mut s, 1);
    let counts = Usage {
        input_tokens: Some(BilledTokens::new(12)),
        output_tokens: Some(BilledTokens::new(3)),
        ..Usage::default()
    };
    let output_ref = s
        .put_json(&DecodedResponse {
            usage: counts.clone(),
            ..DecodedResponse::default()
        })
        .unwrap();
    let attempt_ref = s
        .put_json(&TransportAttempt {
            number: 1,
            max_attempts: 1,
            elapsed: std::time::Duration::ZERO,
            input_reconciliation: None,
            provider_health: None,
            outcome: TransportOutcome::Succeeded { output_ref },
        })
        .unwrap();
    record(
        &mut s,
        Payload::InvocationDispatched(InvocationProgressed {
            invocation_id: sent,
            progress: InvocationProgress::DispatchAttempted {
                attempt_ref: Some(attempt_ref),
            },
        }),
    );
    let reader = s.reader();
    let before = reader.usage().unwrap();
    assert!(!before.invocations.contains_key(&unsent));
    assert_eq!(before.invocations[&sent].usage, counts);
    assert_eq!(before.invocations[&sent].role.as_str(), "main");
    assert_eq!(before.invocations[&sent].model.as_str(), "fixture");
    reconcile(&mut s).unwrap();
    assert_eq!(reader.usage().unwrap(), before);
}
