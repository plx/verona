//! Read decisions at their original positions through the public engine (#675).

use super::{commands::approve_lifecycle, *};
use verona_core::{scheduler::SchedulerConfig, session::SessionEnv};
use verona_model::{
    control::ApprovalMode,
    id::OperationId,
    operation::OperationState,
    proposal::{Decision, ProposalKind, ResolutionVerdict},
    refs::ActorRef,
};
use verona_permissions::rule::{Layer, Rule, ToolSelector};
use verona_store::{
    journal::SqliteJournal,
    layout::{OBJECTS_DIR, session_file},
    objects::FsObjectStore,
    schema::StoreOptions,
};
use verona_types::ApprovalId;

fn check_history(reader: &SessionReader, end: Seq) {
    let rows = reader.events(Seq::ZERO, end).expect("recorded history");
    let position = |event| {
        rows.iter()
            .find(|row| row.event_ref() == event)
            .expect("referenced event")
            .seq
    };
    let state = reader.state_at(end).expect("final state");
    let mut decisions = Vec::new();
    assert_eq!(state.context.proposals().len(), 4);
    for record in state.context.proposals() {
        let proposal = &record.proposal;
        assert!(matches!(
            proposal.proposed_by,
            ActorRef::Model {
                invocation_id: Some(_)
            }
        ));
        let proposed_at = position(proposal.defined_by);
        let proposed = reader.state_at(proposed_at).expect("proposal position");
        let pending = proposed
            .context
            .proposals()
            .find(|r| r.proposal.id == proposal.id)
            .expect("discoverable before verdict");
        assert_eq!(pending.proposal, *proposal);
        assert!(pending.verdict.is_none() && pending.committed_by.is_none());

        let verdict = record.verdict.as_ref().expect("final verdict");
        let decided_at = position(verdict.defined_by);
        assert!(proposed_at < decided_at);
        assert_eq!(verdict.mode, ApprovalMode::Manual);
        assert_eq!(verdict.policy_id.name(), "scope.approval");
        let decided = reader.state_at(decided_at).expect("verdict position");
        let reviewed = decided
            .context
            .proposal(proposal.id)
            .expect("reviewed proposal");
        assert_eq!(reviewed.verdict.as_ref(), Some(verdict));
        assert!(reviewed.committed_by.is_none());
        if let Some(at) = record.committed_by {
            assert!(decided_at < position(at));
            assert_eq!(state.context.proposal_committed_at(at), Some(proposal));
            assert_eq!(verdict.decision, Decision::Accept);
            assert_eq!(verdict.decided_by, ActorRef::User);
        } else {
            assert_eq!(verdict.decision, Decision::Reject);
            assert_eq!(verdict.decided_by, ActorRef::Harness);
            let reason = reader
                .object(verdict.reason_ref.expect("refusal reason"))
                .expect("read reason");
            let text: String = serde_json::from_slice(&reason.bytes).expect("text reason");
            assert!(text.contains("requires a structured outcome"));
        }
        decisions.push((proposed_at, proposal.kind, verdict.decision));
    }
    decisions.sort_by_key(|d| d.0);
    assert_eq!(
        decisions
            .into_iter()
            .map(|(_, kind, decision)| (kind, decision))
            .collect::<Vec<_>>(),
        [
            (ProposalKind::Enter, Decision::Accept),
            (ProposalKind::Enter, Decision::Accept),
            (ProposalKind::Finish, Decision::Reject),
            (ProposalKind::Finish, Decision::Accept)
        ]
    );

    // A successful raise has a signal and resolution of its own.
    assert_eq!(state.signals.len(), 1);
    let raised = state.signals.iter().next().expect("raised signal");
    let resolution = raised.resolution.as_ref().expect("resolution");
    assert_eq!(resolution.signal_id, raised.signal.id);
    assert!(matches!(
        resolution.verdict,
        ResolutionVerdict::UnwindTo { .. }
    ));
    assert!(position(resolution.defined_by) < position(raised.carried_out_by.expect("unwind")));
    assert_eq!(reader.head().expect("unchanged head"), end);
}

#[tokio::test]
async fn a_rejected_finish_is_still_discoverable_after_success_and_cold_replay() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().tool_call(
                "outer",
                "scope_enter",
                json!({"goal":"Check report", "outcome_contract":{"type":"boolean"}}),
            ))
            .turn(Turn::new().tool_call("inner", "scope_enter", json!({"goal":"Check rows"})))
            .turn(Turn::new().tool_call(
                "raise",
                "scope_raise",
                json!({"kind":"premise_invalid", "finding":"Duplicate row"}),
            ))
            .turn(Turn::new().tool_call(
                "missing",
                "scope_finish",
                json!({"narrative":"Needs correction"}),
            ))
            .turn(Turn::new().tool_call("valid", "scope_finish", json!({"structured":false})))
            .turn(Turn::new().text("Done.")),
    );
    let mut scheduler = SchedulerConfig::default();
    for name in ["scope_enter", "scope_raise", "scope_finish"] {
        scheduler
            .rules
            .push(Layer::Session, Rule::allow(ToolSelector::name(name)));
    }
    let engine = fixture
        .configured_builder(provider.clone(), true)
        .permissions(scheduler)
        .interactive_approvals()
        .build();
    let handle = engine.open(start()).await.unwrap();
    handle.submit(message(&handle)).await.unwrap();
    approve_lifecycle(
        &handle,
        &[
            "scope_enter",
            "scope_enter",
            "scope_raise",
            // Nobody is asked about the finish without a structured outcome.
            "scope_finish",
        ],
    )
    .await;
    handle.wait_idle().await.unwrap();
    provider.assert_finished();
    let end = handle.reader().head().unwrap();
    let id = handle.id();
    let reader = handle.reader();
    tokio::task::spawn_blocking(move || check_history(&reader, end))
        .await
        .unwrap();
    drop((handle, engine));

    let project = fixture.root.join("data");
    let db = project.join(session_file(&id));
    let env = SessionEnv::new(
        Arc::new(SqliteJournal::open_read_only(&db, &StoreOptions::default()).unwrap()),
        Arc::new(FsObjectStore::existing(project.join(OBJECTS_DIR))),
    );
    let reader = SessionReader::open(&env, id).unwrap();
    tokio::task::spawn_blocking(move || check_history(&reader, end))
        .await
        .unwrap();
}

// The default rules ask whether `scope_enter` may run, and the default
// controls ask about the change it makes (#1460).
#[tokio::test]
async fn an_answer_to_the_first_question_of_a_call_never_settles_the_second() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().tool_call("open", "scope_enter", json!({"goal":"Check report"})))
            .turn(Turn::new().text("Done.")),
    );
    let engine = fixture
        .configured_builder(provider.clone(), true)
        .interactive_approvals()
        .build();
    let handle = engine.open(start()).await.unwrap();
    let mut questions = handle.approvals();
    // The next question whose text differs from `seen`.
    let mut next = async |seen: &str| {
        tokio::time::timeout(
            Duration::from_secs(5),
            questions.wait_for(|open| open.iter().any(|request| request.explanation != seen)),
        )
        .await
        .expect("approval request before timeout")
        .expect("writer retained the approval stream")[0]
            .clone()
    };
    let answer = |command: &str, approval: &ApprovalId, answer| {
        handle.submit(ClientCommand::new(
            command,
            Command::AnswerApproval {
                session: handle.id(),
                approval: approval.clone(),
                answer,
            },
        ))
    };
    handle.submit(message(&handle)).await.unwrap();
    let permission = next("").await;
    answer("allow", &permission.id, ApprovalAnswer::AllowOnce)
        .await
        .unwrap();
    let change = next(&permission.explanation).await;
    assert_eq!(change.tool, permission.tool);
    let operation = OperationId::of_approval(&change.id).expect("the call's operation");
    let state = replayed(&handle).await;
    let asked = state.operations.get(operation).expect("recorded call");
    assert_eq!(asked.state, OperationState::Running);

    // Another client still shows the first question, or this one repeats its
    // answer under a new command id.
    let late = answer("late", &permission.id, ApprovalAnswer::AllowOnce)
        .await
        .unwrap_err();
    assert_eq!(late.error.kind, ErrorKind::UnknownApproval);
    assert_eq!(*handle.approvals().borrow(), std::slice::from_ref(&change));

    let message = Some("Not this scope.".into());
    answer("deny", &change.id, ApprovalAnswer::Deny { message })
        .await
        .unwrap();
    handle.wait_idle().await.unwrap();
    provider.assert_finished();
    let state = replayed(&handle).await;
    assert_eq!(state.context.proposals().len(), 1);
    assert_eq!(state.attempts.attempts().count(), 0);

    // The call ran, so a client sees it fail. It was not refused.
    let events = handle.reader().subscribe(Seq::ZERO).await.unwrap();
    drop(handle);
    let ends: Vec<_> = events
        .try_filter_map(async |event| {
            Ok(match event {
                ClientEvent::Durable(row) => match row.event {
                    Durable::ToolCallFinished {
                        operation, status, ..
                    } => Some((operation, status)),
                    _ => None,
                },
                _ => None,
            })
        })
        .try_collect()
        .await
        .unwrap();
    assert_eq!(ends, [(operation, ToolCallStatus::Failed)]);
}
