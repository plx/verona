//! Scope placement across a real engine journal and Messages requests (#392).

use std::sync::Arc;

use super::*;
use crate::prepare::{ModelConfig, NoHooks, PrepareInput, RequestPreamble, prepare};
use crate::session::{EventDraft, Session, SessionEnv};
use serde_json::{Value, json};
use verona_content::block::{ToolCallBlock, ToolResultBlock};
use verona_model::apply::Payload;
use verona_model::control::ApprovalMode;
use verona_model::id::{EventId, PolicyId, SequentialIdGen};
use verona_model::outcome::{Elided, Projection, Rung};
use verona_model::proposal::{Decision, Proposal, ProposalKind, Verdict};
use verona_model::refs::{ActorRef, SourceRef};
use verona_model::scope::{Declaration, Scope, ScopeDraft};
use verona_model::transition::{
    Append, ContextTransition, Enter, Finish, LifecycleDecision, NewEntry, append, enter, finish,
};
use verona_provider_anthropic::client::AnthropicClient;
use verona_store::journal::SqliteJournal;
use verona_store::objects::MemoryObjectStore;

fn session() -> Session {
    let env = SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().unwrap()),
        Arc::new(MemoryObjectStore::new()),
    );
    let mut s = Session::create(env).unwrap();
    s.start_epoch(&RequestPreamble::default()).unwrap();
    s.receive_user_message(&Item::text(Role::User, "start"))
        .unwrap();
    s
}

fn content(s: &Session, item: &Item, group: Option<ProtocolGroupId>) -> NewEntry {
    let object = s.put_json(item).unwrap();
    NewEntry::new(
        s.next_id(),
        EntryBody::Content {
            content_ref: object,
            source_refs: vec![SourceRef::Object { object }],
            origin_attempt_id: None,
            protocol_group_id: group,
        },
    )
}

fn record(s: &mut Session, event: EventId, transition: ContextTransition) {
    s.commit(vec![EventDraft::new(
        event,
        ActorRef::Harness,
        Payload::ContextTransitionCommitted(Box::new(transition)),
    )])
    .unwrap();
}

fn append_items(s: &mut Session, items: Vec<NewEntry>) {
    let event = s.next_id();
    let transition = append(
        s.state(),
        Append {
            expected_head: s.state().head_revision_id,
            revision_id: s.next_id(),
            added: items,
            defined_by: s.event_ref(event),
        },
    )
    .unwrap();
    record(s, event, transition);
}

fn accept(
    s: &Session,
    event: EventId,
    kind: ProposalKind,
    surface: ProposalSurface,
    attempt_id: Option<AttemptId>,
) -> LifecycleDecision {
    let at = s.event_ref(event);
    let id = s.next_id();
    LifecycleDecision::Embedded {
        proposal: Box::new(Proposal {
            id,
            kind,
            proposed_by: ActorRef::Harness,
            surface,
            attempt_id,
            body_ref: s.put_json(&"proposal").unwrap(),
            informed_by: None,
            defined_by: at,
        }),
        verdict: Box::new(Verdict {
            proposal_id: id,
            mode: ApprovalMode::AcceptAll,
            decided_by: ActorRef::Harness,
            policy_id: PolicyId::new("approval.accept_all", 1).unwrap(),
            decision: Decision::Accept,
            reason_ref: None,
            defined_by: at,
        }),
    }
}

fn open_scope(s: &mut Session, group: Option<ProtocolGroupId>) -> AttemptId {
    let event = s.next_id();
    let at = s.event_ref(event);
    let id = s.next_id();
    let (surface, initial) = match group {
        Some(group) => (
            ProposalSurface::ToolCall,
            vec![content(s, &answer("enter-1", "open handle"), Some(group))],
        ),
        None => (
            ProposalSurface::Host,
            vec![content(s, &Item::text(Role::User, "goal"), None)],
        ),
    };
    let command = Enter {
        expected_head: s.state().head_revision_id,
        revision_id: s.next_id(),
        scope: Scope::new(ScopeDraft {
            id: s.next_id(),
            goal_ref: s.put_json(&"goal").unwrap(),
            goal_brief_ref: None,
            outcome_contract_ref: None,
            signal_hints: Vec::new(),
            goal_authority: ActorRef::Harness,
            declared: Declaration::Upfront,
            revises: None,
            template_ref: None,
            defined_by: at,
        }),
        attempt_id: id,
        marker_id: s.next_id(),
        initial,
        decision: accept(s, event, ProposalKind::Enter, surface, None),
        trigger: None,
        defined_by: at,
    };
    record(s, event, enter(s.state(), command).unwrap());
    id
}

fn close_scope(
    s: &mut Session,
    attempt_id: AttemptId,
    missing_object: bool,
) -> Result<(), verona_model::transition::TransitionError> {
    let event = s.next_id();
    let at = s.event_ref(event);
    let rendered = if missing_object {
        ObjectRef::of(b"absent")
    } else {
        s.put_json(&Item::text(Role::User, "selected result"))
            .unwrap()
    };
    let projection = Projection {
        id: s.next_id(),
        rung: Rung::RESULT,
        content_ref: Some(rendered),
        selected_entries: Vec::new(),
        stated_facts: Vec::new(),
        elided: Elided::default(),
        authored_by: ActorRef::Harness,
        first_hand: true,
        defined_by: at,
    };
    let projection_id = projection.id;
    let outcome = Outcome {
        id: s.next_id(),
        attempt_id,
        narrative_ref: Some(s.put_json(&"archived narrative").unwrap()),
        structured_ref: None,
        projections: vec![projection],
        exports: Vec::new(),
        notes: Vec::new(),
        source_refs: Vec::new(),
        signal_id: None,
        contract_check: None,
        template_ref: None,
        defined_by: at,
    };
    let rules = StoreMaterializer::new(s.store())
        .with_state(s.state())
        .cut_rules()
        .with_outcome(&outcome, ClosureDisposition::Completed);
    let command = Finish {
        expected_head: s.state().head_revision_id,
        revision_id: s.next_id(),
        disposition: ClosureDisposition::Completed,
        reason_ref: None,
        outcome: outcome.clone(),
        projection_id,
        result_entry_id: s.next_id(),
        operations: Vec::new(),
        decision: accept(
            s,
            event,
            ProposalKind::Finish,
            ProposalSurface::Host,
            Some(attempt_id),
        ),
        trigger: None,
        defined_by: at,
    };
    let transition = finish(s.state(), command, &rules, &SequentialIdGen::new())?;
    record(s, event, transition);
    Ok(())
}

fn request(s: &Session) -> Value {
    let preamble = RequestPreamble::default();
    let config = ModelConfig::new("claude-sonnet-4-5");
    let state = s.state();
    let input = PrepareInput {
        session_id: s.id(),
        invocation_id: s.next_id(),
        context_revision_id: state.head_revision_id.unwrap(),
        observed_through_seq: s.head(),
        control_revision_ref: &state.session.created_by.unwrap(),
        epoch: s.epoch().unwrap(),
        preamble: &preamble,
        path: state.context.head().unwrap(),
        config: &config,
    };
    let prepared = prepare(
        &input,
        &StoreMaterializer::new(s.store()).with_state(state),
        &NoHooks,
        &AnthropicClient::new().unwrap(),
        s.store(),
    )
    .unwrap();
    serde_json::from_slice(&prepared.lowered.body).unwrap()
}

fn answer(id: &str, text: &str) -> Item {
    Item::user(vec![
        ToolResultBlock::new(id, vec![ContentBlock::text(text)]).into(),
    ])
}

#[test]
fn entering_call_keeps_its_answer_through_closure_and_reopen() {
    let mut s = session();
    let group = s.next_id();
    let calls = Item::assistant(vec![
        ToolCallBlock::new("enter-1", "scope_enter", json!({})).into(),
        ToolCallBlock::new("read-2", "read", json!({})).into(),
    ]);
    let batch = vec![
        content(&s, &calls, Some(group)),
        content(&s, &answer("read-2", "sibling"), Some(group)),
    ];
    append_items(&mut s, batch);
    let attempt = open_scope(&mut s, Some(group));
    let open = request(&s);
    let block = |id: &str, text: &str| json!({"type":"tool_result","tool_use_id":id,"content":[{"type":"text","text":text}]});
    let open_answers = &open["messages"][2]["content"];
    assert_eq!(open_answers[0], block("read-2", "sibling"));
    assert_eq!(open_answers[1], block("enter-1", "open handle"));
    let work = content(&s, &Item::text(Role::Assistant, "private work"), None);
    append_items(&mut s, vec![work]);

    let before = s.head();
    assert!(matches!(
        close_scope(&mut s, attempt, true),
        Err(verona_model::transition::TransitionError::Cut(_))
    ));
    assert_eq!(before, s.head());
    close_scope(&mut s, attempt, false).unwrap();
    let closed = request(&s);
    let answers = &closed["messages"][2]["content"];
    assert_eq!(answers[0], block("read-2", "sibling"));
    assert_eq!(answers[1], block("enter-1", "selected result"));
    assert_eq!(closed["messages"].as_array().unwrap().len(), 3);
    assert_eq!(
        request(&Session::open(s.env().clone(), s.id()).unwrap()),
        closed
    );
}

#[test]
fn host_result_appears_as_content() {
    let mut s = session();
    let attempt = open_scope(&mut s, None);
    close_scope(&mut s, attempt, false).unwrap();
    let body = request(&s);
    let blocks = body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(
        blocks.last().unwrap(),
        &json!({"type":"text","text":"selected result"})
    );
}

#[test]
fn an_entering_answer_cannot_stand_in_for_a_missing_sibling_result() {
    let mut s = session();
    let group = s.next_id();
    let calls = Item::assistant(vec![
        ToolCallBlock::new("enter-1", "scope_enter", json!({})).into(),
        ToolCallBlock::new("read-2", "read", json!({})).into(),
    ]);
    let call = content(&s, &calls, Some(group));
    append_items(&mut s, vec![call]);
    let attempt = open_scope(&mut s, Some(group));
    let head = s.head();
    assert!(
        matches!(close_scope(&mut s, attempt, false), Err(verona_model::transition::TransitionError::Cut(
        verona_model::cut::CutError::DividesProtocolGroup {group: split}
    )) if split == group)
    );
    assert_eq!(s.head(), head);
}

#[test]
fn unreadable_history_cannot_authorize_a_cut_that_orphans_a_call() {
    let mut s = session();
    let group = s.next_id();
    let call = content(
        &s,
        &Item::assistant(vec![
            ToolCallBlock::new("enter-1", "scope_enter", json!({})).into(),
        ]),
        Some(group),
    );
    let call_id = call.id;
    append_items(&mut s, vec![call]);
    let attempt = open_scope(&mut s, Some(group));
    close_scope(&mut s, attempt, false).unwrap();
    // Simulate an unreadable referenced object beyond the out-of-group
    // ScopeResult. It must not make the original complete group look open.
    let missing = NewEntry::new(
        s.next_id(),
        EntryBody::Content {
            content_ref: ObjectRef::of(b"unavailable history"),
            source_refs: Vec::new(),
            origin_attempt_id: None,
            protocol_group_id: None,
        },
    );
    let missing_id = missing.id;
    append_items(&mut s, vec![missing]);
    let context = &s.state().context;
    let rules = StoreMaterializer::new(s.store())
        .with_state(s.state())
        .cut_rules();
    let cut = verona_model::cut::LegalCut::validate(
        context.tree().unwrap(),
        context.head().unwrap(),
        Some(call_id),
        Vec::new(),
        &rules,
    );
    assert!(matches!(cut, Err(CutError::ProtocolInput {entry, ..}) if entry == missing_id));
}
