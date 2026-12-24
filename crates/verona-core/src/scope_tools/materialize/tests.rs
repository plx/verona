//! Scope placement across a real engine journal and Messages requests (#392).

mod costs;
mod dialect;
mod errors;

use std::sync::Arc;

use super::*;
use crate::prepare::{ModelConfig, NoHooks, PrepareInput, RequestPreamble, prepare};
use crate::session::{EventDraft, Session, SessionEnv};
use serde_json::{Value, json};
use verona_content::block::{ToolCallBlock, ToolResultBlock};
use verona_model::apply::Payload;
use verona_model::control::ApprovalMode;
use verona_model::id::{EventId, PolicyId, SequentialIdGen};
use verona_model::outcome::{Elided, Projection};
use verona_model::proposal::{Decision, Proposal, ProposalKind, Verdict};
use verona_model::refs::{ActorRef, SourceRef};
use verona_model::scope::{Declaration, Scope, ScopeDraft};
use verona_model::transition::{
    Append, ContextTransition, Enter, Finish, LifecycleDecision, NewEntry, append, enter, finish,
};
use verona_provider_anthropic::client::AnthropicClient;
use verona_store::journal::SqliteJournal;
use verona_store::objects::MemoryObjectStore;
use verona_types::error::ErrorChain;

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

#[expect(
    clippy::unwrap_in_result,
    reason = "setup failures panic, so they are not mistaken for the error under test"
)]
fn close_scope(
    s: &mut Session,
    attempt_id: AttemptId,
    missing_object: bool,
) -> Result<(), verona_model::transition::TransitionError> {
    let event = s.next_id();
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
        defined_by: s.event_ref(event),
    };
    close_projection(s, attempt_id, event, projection)
}

fn make_outcome(
    s: &Session,
    attempt_id: AttemptId,
    at: verona_model::refs::EventRef,
    projection: Projection,
) -> Outcome {
    Outcome {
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
    }
}

fn close_projection(
    s: &mut Session,
    attempt_id: AttemptId,
    event: EventId,
    projection: Projection,
) -> Result<(), verona_model::transition::TransitionError> {
    let at = s.event_ref(event);
    let projection_id = projection.id;
    let outcome = make_outcome(s, attempt_id, at, projection);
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

fn with_input<T>(
    s: &Session,
    run: impl FnOnce(&PrepareInput<'_>, &StoreMaterializer<'_>) -> T,
) -> T {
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
    run(&input, &StoreMaterializer::new(s.store()).with_state(state))
}

fn frozen(s: &Session) -> crate::prepare::PreparedInvocation {
    with_input(s, |input, materializer| {
        prepare(
            input,
            materializer,
            &NoHooks,
            &AnthropicClient::new().unwrap(),
            s.store(),
        )
        .unwrap()
    })
}

fn request(s: &Session) -> Value {
    serde_json::from_slice(&frozen(s).lowered.body).unwrap()
}

fn answer(id: &str, text: &str) -> Item {
    Item::user(vec![
        ToolResultBlock::new(id, vec![ContentBlock::text(text)]).into(),
    ])
}

#[test]
fn archived_excerpts_classify_the_selected_blocks_or_keep_the_restriction() {
    use verona_content::block::{DocumentBlock, MediaSource};
    use verona_model::refs::EntryRef;
    use verona_permissions::provenance::Observations;

    let mut s = session();
    let text = content(&s, &Item::text(Role::User, "sample"), None);
    let doc = Item::user(vec![ContentBlock::Document(DocumentBlock {
        source: MediaSource::Text {
            media_type: verona_types::MediaType::TEXT_PLAIN,
            text: "sample".into(),
        },
        title: None,
        context: None,
        enable_citations: false,
    })]);
    let document = content(&s, &doc, None);
    let (plain, evidence) = (text.id, document.id);
    append_items(&mut s, vec![text, document]);
    let reopened = Session::open(s.env().clone(), s.id()).unwrap();
    let excerpt = |entry_id| {
        let entry = EntryRef {
            session_id: reopened.id(),
            entry_id,
        };
        crate::prepare::selected_observations(&reopened, &[SourceRef::Entry { entry }], None)
    };
    assert_eq!(excerpt(plain), Observations::Absent);
    assert_eq!(excerpt(evidence), Observations::Present);
    assert_eq!(excerpt(s.next_id()), Observations::Present);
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
    let block = |id: &str, text: &str| {
        json!({"type":"tool_result","tool_use_id":id,"content":[
            {"type":"text","text":verona_permissions::provenance::TOOL_NOTICE},
            {"type":"text","text":text}
        ]})
    };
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
    {
        let entries = s.state().context.head().unwrap().entries();
        let marker = entries
            .iter()
            .position(|e| e.body.is_scope_marker())
            .unwrap();
        let mut misplaced = entries.clone();
        misplaced.swap(marker, marker + 1);
        let rules = StoreMaterializer::new(s.store())
            .with_state(s.state())
            .cut_rules();
        assert!(rules.check_rebuild(&misplaced).is_err());
        let missing: Vec<_> = entries
            .into_iter()
            .filter(|e| protocol_group(e) != Some(group))
            .collect();
        assert!(rules.check_rebuild(&missing).is_err());
    }
    crate::session::rebuild_tests::copy_layout(&mut s, &RequestPreamble::default(), vec![]);
    close_scope(&mut s, attempt, false).unwrap();
    let closed = request(&s);
    let answers = &closed["messages"][2]["content"];
    assert_eq!(answers[0], block("read-2", "sibling"));
    assert_eq!(answers[1], block("enter-1", "selected result"));
    assert_eq!(closed["messages"].as_array().unwrap().len(), 3);
    let prospective = s
        .reader()
        .preview(
            &ModelConfig::new("claude-sonnet-4-5"),
            &AnthropicClient::new().unwrap(),
        )
        .unwrap();
    let rendered: Value = serde_json::from_slice(&prospective.lowered.body).unwrap();
    assert_eq!(rendered["messages"].as_array().unwrap().len(), 3);
    assert_eq!(
        rendered["messages"][2]["content"][1]["tool_use_id"],
        "enter-1"
    );
    assert!(!rendered.to_string().contains("private work"));
    assert_eq!(
        request(&Session::open(s.env().clone(), s.id()).unwrap()),
        closed
    );
}

fn tool_proposed_handoff(s: &mut Session, old: AttemptId) -> AttemptId {
    use verona_model::{
        epoch::EpochReason,
        policy::TransitionCost,
        rebuild::{Method, Rebuild, Style, rebuild},
        refs::EntryRef,
        revision::{Trigger, TriggerKind},
        scope::{AttemptClosure, Execution, ScopeAttempt},
    };
    let event = s.next_id();
    let at = s.event_ref(event);
    let id = s.next_id();
    let marker = s.next_id();
    let revision_id = s.next_id();
    let source = |entry_id| EntryRef {
        session_id: s.id(),
        entry_id,
    };
    let layout = s
        .state()
        .context
        .head()
        .unwrap()
        .entries()
        .into_iter()
        .map(|e| {
            let (mut item, how) = if e.body.is_scope_marker() {
                (
                    NewEntry::new(marker, EntryBody::ScopeOpen { attempt_id: id }),
                    Method::Copy,
                )
            } else if e.base.retention.anchor().is_some() {
                (
                    NewEntry::new(s.next_id(), e.body.clone()).with_retention(e.base.retention),
                    Method::Copy,
                )
            } else {
                (
                    content(s, &Item::text(Role::User, "authored handoff"), None),
                    Method::Authored,
                )
            };
            item.derived_from.push(source(e.id()));
            (item, how)
        })
        .collect();
    let cmd = Rebuild {
        from_revision: s.state().head_revision_id.unwrap(),
        to_epoch: s.next_id(),
        revision_id,
        preamble_ref: s.epoch().unwrap().preamble_ref,
        reason: EpochReason::Rebuild,
        style: Style::Handoff,
        layout,
        dropped: vec![],
        opened: vec![ScopeAttempt {
            id,
            scope_id: s.state().attempts.get(old).unwrap().scope_id,
            parent_attempt_id: None,
            retry_of: None,
            continues: Some(old),
            execution: Execution::Inline,
            opened_by: Some(source(marker)),
            covers: None,
            child_session_id: None,
            started_revision_id: revision_id,
            defined_by: at,
        }],
        closed: vec![AttemptClosure {
            attempt_id: old,
            disposition: ClosureDisposition::Continued,
            reason_ref: None,
            outcome_id: None,
            operations: vec![],
            defined_by: at,
        }],
        decision: Some(accept(
            s,
            event,
            ProposalKind::Finish,
            ProposalSurface::ToolCall,
            Some(old),
        )),
        trigger: Trigger {
            kind: TriggerKind::Pressure,
            evidence: vec![],
        },
        focus_ref: None,
        cost: TransitionCost::default(),
        defined_by: at,
    };
    let rules = StoreMaterializer::new(s.store())
        .with_state(s.state())
        .cut_rules();
    let transition = rebuild(s.state(), cmd, &rules).unwrap();
    record(s, event, transition);
    id
}

#[test]
fn tool_proposed_handoff_successor_can_rebuild_and_finish_without_an_entering_call() {
    let mut s = session();
    let old = open_scope(&mut s, None);
    let id = tool_proposed_handoff(&mut s, old);
    let mut reopened = Session::open(s.env().clone(), s.id()).unwrap();
    crate::session::rebuild_tests::copy_layout(&mut reopened, &RequestPreamble::default(), vec![]);
    close_scope(&mut reopened, id, false).unwrap();
    let body = request(&reopened).to_string();
    assert!(body.contains("selected result"));
    assert!(!body.contains("tool_result"));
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
    assert!(matches!(
        s.reader().preview(
            &ModelConfig::new("claude-sonnet-4-5"),
            &AnthropicClient::new().unwrap(),
        ),
        Err(crate::api::PreviewError::Prepare(_))
    ));
    assert!(
        matches!(close_scope(&mut s, attempt, false), Err(verona_model::transition::TransitionError::Cut(
        CutError::DividesProtocolGroup {group: split}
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

fn trace(s: &Session, event: EventId, entries: &[EntryId], elided: u64, cache: bool) -> Projection {
    Projection {
        id: s.next_id(),
        rung: Rung::TRACE,
        content_ref: cache.then(|| {
            s.put_json(&Item::text(Role::User, "cached account"))
                .unwrap()
        }),
        selected_entries: entries
            .iter()
            .map(|id| verona_model::refs::EntryRef {
                session_id: s.id(),
                entry_id: *id,
            })
            .collect(),
        stated_facts: Vec::new(),
        elided: Elided {
            entries: elided,
            failed_operations: 0,
        },
        authored_by: ActorRef::Harness,
        first_hand: true,
        defined_by: s.event_ref(event),
    }
}

fn round(s: &mut Session, name: &str) -> [EntryId; 2] {
    let group = s.next_id();
    let call = content(
        s,
        &Item::assistant(vec![
            verona_content::block::ReasoningBlock {
                text: "private archived thinking".into(),
                signature: Some("sig".into()),
                binding: Some(verona_content::block::ProviderBinding::provider(
                    "anthropic",
                )),
                ..Default::default()
            }
            .into(),
            ToolCallBlock::new(name, "read", json!({"path":"a.rs"})).into(),
        ]),
        Some(group),
    );
    let result = content(s, &answer(name, "observed!"), Some(group));
    let ids = [call.id, result.id];
    append_items(s, vec![call, result]);
    ids
}

fn fold_trace(
    s: &mut Session,
    after: EntryId,
    event: EventId,
    projection: Projection,
) -> Result<(), verona_model::transition::TransitionError> {
    let transition = fold_transition(s, after, None, event, projection)?;
    record(s, event, transition);
    Ok(())
}

/// The fold `fold_trace` records, judged by the Messages rules.
#[expect(
    clippy::unwrap_in_result,
    reason = "setup failures panic, so they are not mistaken for the error under test"
)]
fn fold_transition(
    s: &Session,
    after: EntryId,
    through: Option<EntryId>,
    event: EventId,
    projection: Projection,
) -> Result<ContextTransition, verona_model::transition::TransitionError> {
    use verona_model::fold::{Fold, fold};
    use verona_model::revision::{Trigger, TriggerKind};
    let at = s.event_ref(event);
    let attempt_id = s.next_id();
    let projection_id = projection.id;
    let outcome = make_outcome(s, attempt_id, at, projection);
    let rules = StoreMaterializer::new(s.store())
        .with_state(s.state())
        .cut_rules()
        .with_outcome(&outcome, ClosureDisposition::Completed);
    let command = Fold {
        expected_head: s.state().head_revision_id,
        revision_id: s.next_id(),
        after,
        through,
        checkpoint: None,
        scope: Scope::new(ScopeDraft {
            id: s.next_id(),
            goal_ref: s.put_json(&"preserve what worked").unwrap(),
            goal_brief_ref: None,
            outcome_contract_ref: None,
            signal_hints: vec![],
            goal_authority: ActorRef::Harness,
            declared: Declaration::Retroactive,
            revises: None,
            template_ref: None,
            defined_by: at,
        }),
        attempt_id,
        disposition: ClosureDisposition::Completed,
        reason_ref: None,
        outcome: outcome.clone(),
        projection_id,
        result_entry_id: s.next_id(),
        decision: accept(s, event, ProposalKind::Fold, ProposalSurface::Host, None),
        trigger: Trigger {
            kind: TriggerKind::CorrectedCall,
            evidence: Vec::new(),
        },
        cost: None,
        defined_by: at,
    };
    fold(s.state(), command, &rules, &SequentialIdGen::new())
}

#[test]
fn a_committed_middle_fold_accepts_only_ordered_local_entries_before_its_copied_tail() {
    let mut s = session();
    let after = s.state().context.head().unwrap().head_id().unwrap();
    let [call, answer] = round(&mut s, "inside");
    let tail = content(&s, &Item::text(Role::User, "tail"), None);
    let tail_id = tail.id;
    append_items(&mut s, vec![tail]);
    let event = s.next_id();
    let projection = trace(&s, event, &[call, answer], 0, false);
    let change = fold_transition(&s, after, Some(answer), event, projection).unwrap();
    let result = change.entries[0].id();
    let copy = change.entries[1].id();
    let outcome = change.outcomes[0].clone();
    record(&mut s, event, change);
    let reopened = Session::open(s.env().clone(), s.id()).unwrap();
    assert_eq!(request(&s), request(&reopened));
    let state = reopened.state();
    let entry = state.context.tree().unwrap().get(result).unwrap();
    let materializer = StoreMaterializer::new(reopened.store()).with_state(state);
    let render = |projection: &Projection| {
        materializer.trace(
            entry,
            &outcome,
            projection,
            None,
            ClosureDisposition::Completed,
        )
    };
    assert!(render(&outcome.projections[0]).is_ok());
    for (ids, outside) in [
        (vec![answer, call], call),
        (vec![call, call], call),
        (vec![after], after),
        (vec![tail_id], tail_id),
        (vec![copy], copy),
    ] {
        let bad = trace(&s, event, &ids, 0, true);
        assert_eq!(
            render(&bad).unwrap_err().to_string(),
            format!(
                "entry {outside} is outside the ordered trace region for {}",
                outcome.attempt_id
            )
        );
    }
    let mut foreign = outcome.projections[0].clone();
    foreign.selected_entries[1].session_id = s.next_id();
    assert_eq!(
        render(&foreign).unwrap_err().to_string(),
        format!(
            "entry {answer} is outside the ordered trace region for {}",
            outcome.attempt_id
        )
    );
}

const LITERAL: &str = r#""Use the staging host.""#;

fn legacy_note(s: &mut Session) -> verona_model::refs::NoteRef {
    use verona_model::outcome::Note;
    use verona_model::refs::NoteRef;
    let event = s.next_id();
    // The same bytes previously stored as JSON are a literal here, quotes included.
    let existing = s.put_json(&"Use the staging host.").unwrap();
    let text_ref = s
        .put(&verona_types::MediaType::TEXT_PLAIN, LITERAL.as_bytes())
        .unwrap();
    assert_eq!(existing, text_ref);
    let note = Note {
        id: s.next_id(),
        text_ref,
        source_refs: vec![],
        metadata: None,
        defined_by: s.event_ref(event),
    };
    s.commit(vec![EventDraft::new(
        event,
        ActorRef::Harness,
        Payload::NoteRecorded(note.clone()),
    )])
    .unwrap();
    NoteRef {
        session_id: s.id(),
        note_id: note.id,
    }
}

#[test]
fn retroactive_trace_freezes_native_sources_facts_and_elision_on_replay() {
    let mut s = session();
    let before = s.state().context.head().unwrap().head_id().unwrap();
    let unused = content(&s, &Item::text(Role::User, "discarded detour"), None);
    append_items(&mut s, vec![unused]);
    let chosen = round(&mut s, "read-a");
    let reference = legacy_note(&mut s);
    let event = s.next_id();
    let mut projection = trace(&s, event, &chosen, 1, true);
    projection.stated_facts.push(reference);
    fold_trace(&mut s, before, event, projection).unwrap();
    let reopened = Session::open(s.env().clone(), s.id()).unwrap();
    let call = frozen(&reopened);
    let body: Value = serde_json::from_slice(&call.lowered.body).unwrap();
    let text = body.to_string();
    assert_eq!(
        text.matches(verona_permissions::provenance::TOOL_NOTICE)
            .count(),
        1
    );
    assert_eq!(
        call.observations(&reopened),
        verona_permissions::provenance::Observations::Present
    );
    assert!(text.contains("Elided 1 entries"));
    assert_eq!(
        call.request.items.last().unwrap().item,
        Item::text(Role::User, LITERAL)
    );
    assert!(
        !text.contains("discarded detour")
            && !text.contains("cached account")
            && !text.contains("private archived thinking")
    );
    for (entry, kind) in chosen.into_iter().zip(["tool_use", "tool_result"]) {
        let source = crate::prepare::entry_source(entry);
        let matches: Vec<_> = call
            .lowered
            .source_map
            .locate(&source)
            .filter_map(|m| body.pointer(&m.pointer))
            .collect();
        assert!(matches.iter().any(|b| b["type"] == kind), "{matches:?}");
        assert!(call.input.included_source_refs.contains(&SourceRef::Entry {
            entry: verona_model::refs::EntryRef {
                session_id: s.id(),
                entry_id: entry
            }
        }));
    }
    let note = &s.state().notes[&reference.note_id];
    assert!(
        call.input
            .included_source_refs
            .contains(&SourceRef::Object {
                object: note.text_ref
            })
    );
    assert!(call.input.included_source_refs.contains(&SourceRef::Event {
        event: note.defined_by
    }));
    assert_eq!(frozen(&s).lowered, call.lowered);
}

#[test]
fn incomplete_round_only_reuses_a_complete_footer_at_a_line_boundary() {
    let fact = format!("Stated fact: {LITERAL}");
    let omitted = "Trace omitted 1 entries and 0 failed operations.";
    for (cached, complete) in [
        (format!("{fact}\n{omitted}"), true),
        (format!("account\n{fact}\n{omitted}"), true),
        (format!("account {fact}\n{omitted}"), false),
        (format!("account\n{fact}"), false),
        (format!("account\n{omitted}"), false),
        (
            format!("{fact}\nTrace omitted 2 entries and 0 failed operations."),
            false,
        ),
    ] {
        let mut s = session();
        let before = s.state().context.head().unwrap().head_id().unwrap();
        let chosen = round(&mut s, "read-a");
        let reference = legacy_note(&mut s);
        let event = s.next_id();
        let mut projection = trace(&s, event, &chosen[..1], 1, false);
        projection.stated_facts.push(reference);
        projection.content_ref = Some(s.put_json(&Item::text(Role::User, &cached)).unwrap());
        fold_trace(&mut s, before, event, projection).unwrap();
        let reopened = Session::open(s.env().clone(), s.id()).unwrap();
        let call = frozen(&reopened);
        let last = &call.request.items.last().unwrap().item;
        assert_eq!(
            *last,
            Item::text(Role::User, if complete { &cached } else { LITERAL })
        );
        assert_eq!(
            request(&s).to_string().contains("Elided 1 entries"),
            !complete
        );
    }
}

#[test]
fn nested_closed_trace_answers_its_entering_call_once() {
    let mut s = session();
    let outer = open_scope(&mut s, None);
    let group = s.next_id();
    let entering = content(
        &s,
        &Item::assistant(vec![
            ToolCallBlock::new("enter-1", "scope_enter", json!({})).into(),
        ]),
        Some(group),
    );
    let entering_id = entering.id;
    append_items(&mut s, vec![entering]);
    let child = open_scope(&mut s, Some(group));
    let chosen = round(&mut s, "read-nested");
    let event = s.next_id();
    let projection = trace(&s, event, &chosen, 1, false);
    close_projection(&mut s, child, event, projection).unwrap();
    let child_result = s.state().context.head().unwrap().head_id().unwrap();
    let event = s.next_id();
    let projection = trace(&s, event, &[entering_id, child_result], 1, false);
    close_projection(&mut s, outer, event, projection).unwrap();
    let body = request(&s);
    let blocks: Vec<_> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().unwrap())
        .collect();
    for id in ["enter-1", "read-nested"] {
        assert_eq!(
            blocks
                .iter()
                .filter(|b| b["type"] == "tool_use" && b["id"] == id)
                .count(),
            1
        );
        assert_eq!(
            blocks
                .iter()
                .filter(|b| b["type"] == "tool_result" && b["tool_use_id"] == id)
                .count(),
            1
        );
    }
}

/// A nested trace is placed twice: once inside the trace that selects it,
/// where its items get their first occurrence numbers, and once in the request.
#[test]
fn a_note_that_nested_traces_repeat_counts_every_placement_from_its_own_source() {
    let mut s = session();
    let before = s.state().context.head().unwrap().head_id().unwrap();
    let chosen = round(&mut s, "read-a");
    let note = legacy_note(&mut s);
    let event = s.next_id();
    let mut projection = trace(&s, event, &chosen, 0, false);
    projection.stated_facts = vec![note, note];
    fold_trace(&mut s, before, event, projection).unwrap();
    let nested = s.state().context.head().unwrap().head_id().unwrap();
    let event = s.next_id();
    let mut projection = trace(&s, event, &[nested], 0, false);
    projection.stated_facts.push(note);
    fold_trace(&mut s, before, event, projection).unwrap();

    let call = frozen(&s);
    let base = format!("note/{}", note.note_id);
    let placed: Vec<_> = call
        .request
        .items
        .iter()
        .map(|item| item.source.as_str())
        .filter(|source| source.starts_with(&base))
        .collect();
    assert_eq!(
        placed,
        [base.clone(), format!("{base}#1"), format!("{base}#2")]
    );
}

#[test]
fn invalid_sources_are_atomic_and_incomplete_rounds_use_only_the_cached_rendering() {
    let mut s = session();
    let before = s.state().context.head().unwrap().head_id().unwrap();
    let chosen = round(&mut s, "partial");
    let head = s.head();
    for selected in [
        vec![chosen[1], chosen[0]],
        vec![s.next_id()],
        vec![chosen[0], chosen[0]],
    ] {
        let event = s.next_id();
        let projection = trace(&s, event, &selected, 0, true);
        assert!(fold_trace(&mut s, before, event, projection).is_err());
        assert_eq!(s.head(), head);
    }
    let event = s.next_id();
    let mut unknown_note = trace(&s, event, &chosen, 0, true);
    unknown_note.stated_facts.push(verona_model::refs::NoteRef {
        session_id: s.id(),
        note_id: s.next_id(),
    });
    assert!(fold_trace(&mut s, before, event, unknown_note).is_err());
    assert_eq!(s.head(), head);

    let event = s.next_id();
    let projection = trace(&s, event, &chosen[..1], 1, false);
    assert!(fold_trace(&mut s, before, event, projection).is_err());
    assert_eq!(s.head(), head);
    let event = s.next_id();
    let projection = trace(&s, event, &chosen[..1], 1, true);
    fold_trace(&mut s, before, event, projection).unwrap();
    let body = request(&s).to_string();
    assert!(body.contains("cached account") && body.contains("Elided 1 entries"));
    assert!(!body.contains("tool_use"));
    assert_eq!(
        frozen(&s).observations(&s),
        verona_permissions::provenance::Observations::Present
    );
}

#[test]
fn a_rebuilt_trace_resolves_its_archived_opening_marker_and_selected_entries() {
    let mut s = session();
    let attempt = open_scope(&mut s, None);
    let sources = round(&mut s, "archived-round");
    let event = s.next_id();
    let projection = trace(&s, event, &sources, 1, false);
    close_projection(&mut s, attempt, event, projection).unwrap();
    let before = request(&s);
    crate::session::rebuild_tests::copy_layout(&mut s, &RequestPreamble::default(), vec![]);
    let after = request(&s);
    assert_eq!(after["messages"], before["messages"]);
    assert!(after["messages"].to_string().contains("archived-round"));

    // A reference into the new epoch does not lead to the pre-closure path.
    let state = s.state();
    let entry = state.context.head().unwrap().head().unwrap();
    let closure = state.context.closure(attempt).unwrap();
    let outcome = state.context.outcome(closure.outcome_id.unwrap()).unwrap();
    let mut wrong_epoch = outcome.projections[0].clone();
    wrong_epoch.selected_entries[0].entry_id = entry.id();
    let error = StoreMaterializer::new(s.store())
        .with_state(state)
        .trace(entry, outcome, &wrong_epoch, None, closure.disposition)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("missing covered path for {attempt}")
    );
}

#[test]
fn an_id_collision_with_retained_history_uses_the_cached_projection() {
    let mut s = session();
    let prior = round(&mut s, "same-id");
    let after = prior[1];
    let duplicate = round(&mut s, "same-id");
    let event = s.next_id();
    let projection = trace(&s, event, &duplicate, 0, true);
    fold_trace(&mut s, after, event, projection).unwrap();
    let body = request(&s);
    let blocks: Vec<_> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|m| m["content"].as_array().unwrap())
        .collect();
    assert_eq!(blocks.iter().filter(|b| b["id"] == "same-id").count(), 1);
    assert_eq!(
        blocks
            .iter()
            .filter(|b| b["tool_use_id"] == "same-id")
            .count(),
        1
    );
    assert!(body.to_string().contains("cached account"));
}

#[test]
fn a_later_call_id_collision_preserves_the_prefix_of_retained_thinking() {
    let mut s = session();
    let after = s.state().context.head().unwrap().head_id().unwrap();
    let first = round(&mut s, "reused");
    let event = s.next_id();
    let projection = trace(&s, event, &first, 0, true);
    fold_trace(&mut s, after, event, projection).unwrap();
    round(&mut s, "intervening");
    let before = frozen(&s);
    assert!(String::from_utf8_lossy(&before.lowered.body).contains("private archived thinking"));
    round(&mut s, "reused");
    with_input(&s, |input, materializer| {
        let later = crate::prepare::build_request(input, materializer).unwrap();
        assert!(later.request.items.starts_with(&before.request.items));
        let adapter = AnthropicClient::new().unwrap();
        let refused = prepare(input, materializer, &NoHooks, &adapter, s.store()).unwrap_err();
        let refused = ErrorChain::new(&refused).to_string();
        assert!(refused.contains("reused"), "{refused}");
    });
}

#[test]
fn successor_trace_includes_retained_work_before_its_marker() {
    use verona_model::transition::{Succeed, succeed};
    let mut s = session();
    let old = open_scope(&mut s, None);
    let work = round(&mut s, "retained-work");
    let event = s.next_id();
    let at = s.event_ref(event);
    let previous = s.state().attempts.get(old).unwrap();
    let scope = s.state().scopes.get(previous.scope_id).unwrap();
    let successor = scope.successor(ScopeDraft {
        id: s.next_id(),
        goal_ref: s.put_json(&"revised goal").unwrap(),
        goal_brief_ref: None,
        outcome_contract_ref: None,
        signal_hints: vec![],
        goal_authority: ActorRef::Harness,
        declared: Declaration::Upfront,
        revises: None,
        template_ref: None,
        defined_by: at,
    });
    let new = s.next_id();
    let command = Succeed {
        expected_head: s.state().head_revision_id,
        revision_id: s.next_id(),
        successor,
        attempt_id: new,
        marker_id: s.next_id(),
        revised_goal: content(&s, &Item::text(Role::User, "revised goal"), None),
        reason_ref: None,
        operations: Vec::new(),
        decision: accept(
            &s,
            event,
            ProposalKind::Succeed,
            ProposalSurface::Host,
            Some(old),
        ),
        trigger: None,
        defined_by: at,
    };
    let transition = succeed(s.state(), command).unwrap();
    record(&mut s, event, transition);
    let event = s.next_id();
    let projection = trace(&s, event, &work, 3, false);
    close_projection(&mut s, new, event, projection).unwrap();
    let reopened = Session::open(s.env().clone(), s.id()).unwrap();
    assert!(request(&reopened).to_string().contains("retained-work"));
}

#[test]
fn scopes_choose_the_protocol_of_the_recorded_invocation_after_reopening() {
    use verona_provider::adapter::ProviderAdapter;
    use verona_provider_openai::client::OpenAiClient;

    let mut s = session();
    let responses = OpenAiClient::new().unwrap();
    let messages = AnthropicClient::new().unwrap();
    let mut record_adapter = |adapter: &dyn ProviderAdapter| {
        let prepared = with_input(&s, |input, materializer| {
            prepare(input, materializer, &NoHooks, adapter, s.store()).unwrap()
        });
        let invocation = prepared.input.invocation_id;
        s.commit(vec![EventDraft::new(
            s.next_id(),
            ActorRef::Harness,
            prepared.payload(),
        )])
        .unwrap();
        invocation
    };
    let openai_id = record_adapter(&responses);
    let messages_id = record_adapter(&messages);
    let group = s.next_id();
    let call = Item::assistant(vec![ToolCallBlock::new("a", "read", json!({})).into()]);
    let batch = vec![
        content(&s, &call, Some(group)),
        content(
            &s,
            &Item::text(Role::User, "Message before the completed result"),
            None,
        ),
        content(&s, &answer("a", "finished"), Some(group)),
    ];
    let selected: Vec<_> = batch.iter().map(|entry| entry.id).collect();
    let after = s.state().context.head().unwrap().head_id().unwrap();
    append_items(&mut s, batch);
    let reopened = Session::open(s.env().clone(), s.id()).unwrap();
    let entries = reopened.state().context.head().unwrap().entries();
    for (invocation, expected) in [(messages_id, false), (openai_id, true)] {
        let rules =
            StoreMaterializer::for_invocation(reopened.store(), reopened.state(), Some(invocation))
                .cut_rules();
        assert_eq!(rules.group_complete(group, &entries), expected);
    }

    // The archived round has a complete Responses input but Messages needs
    // its cached text because another user block precedes the tool result.
    let event = s.next_id();
    let projection = trace(&s, event, &selected, 0, true);
    fold_trace(&mut s, after, event, projection).unwrap();
    let messages_body = request(&s);
    assert!(messages_body.to_string().contains("cached account"));
    let responses_body = with_input(&s, |input, materializer| {
        let prepared = prepare(
            input,
            &materializer.with_dialect(responses.dialect(&input.config.model)),
            &NoHooks,
            &responses,
            s.store(),
        )
        .unwrap();
        serde_json::from_slice::<Value>(&prepared.lowered.body).unwrap()
    });
    let items = responses_body["input"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|item| item["type"] == "function_call" && item["call_id"] == "a")
    );
    assert!(
        items
            .iter()
            .any(|item| item["type"] == "function_call_output" && item["call_id"] == "a")
    );
    assert!(!responses_body.to_string().contains("cached account"));
}

#[test]
fn live_rules_follow_the_adapter_dialect_rather_than_its_id() {
    use verona_provider::adapter::{AdapterInfo, ProviderAdapter};
    use verona_testkit::scripted::{Script, ScriptedProvider};
    use verona_types::ModelId;

    // Responses pairs a call with its output anywhere later in the input.
    // Messages needs the result in the user turn right after the call.
    let mut s = session();
    let group = s.next_id();
    let call = Item::assistant(vec![ToolCallBlock::new("a", "read", json!({})).into()]);
    let batch = vec![
        content(&s, &call, Some(group)),
        content(
            &s,
            &Item::text(Role::User, "Message before the completed result"),
            None,
        ),
        content(&s, &answer("a", "finished"), Some(group)),
    ];
    append_items(&mut s, batch);
    let entries = s.state().context.head().unwrap().entries();
    let model = ModelId::new("team-chat");
    for (id, dialect, complete) in [
        ("azure.r.d", WireDialect::Responses, true),
        ("bedrock", WireDialect::Messages, false),
    ] {
        let adapter = ScriptedProvider::new(
            Script::new()
                .adapter_info(AdapterInfo::new(id, "test"))
                .dialect(dialect),
        );
        let rules = StoreMaterializer::new(s.store())
            .with_state(s.state())
            .with_dialect(adapter.dialect(&model))
            .cut_rules();
        assert_eq!(rules.group_complete(group, &entries), complete, "{id}");
    }
}

#[test]
fn responses_lowering_keeps_original_ciphertext_and_strips_it_from_materialized_copies() {
    use verona_content::block::{ProviderBinding, ReasoningBlock};
    use verona_model::refs::EntryRef;
    let mut s = session();
    let item = Item::assistant(vec![
        ReasoningBlock {
            encrypted: Some("ciphertext".into()),
            item_id: Some("rs_1".into()),
            binding: Some(ProviderBinding::model("openai", "fixture")),
            ..Default::default()
        }
        .into(),
        ContentBlock::text("Visible throughout"),
    ]);
    let original = content(&s, &item, None);
    let mut copy = content(&s, &item, None);
    copy.derived_from.push(EntryRef {
        session_id: s.id(),
        entry_id: original.id,
    });
    append_items(&mut s, vec![original, copy]);
    with_input(&s, |input, materializer| {
        let mut request = crate::prepare::build_request(input, materializer)
            .unwrap()
            .request;
        for (model, count) in [("fixture", 1), ("other-model", 0)] {
            request.model = model.into();
            let response = verona_provider_openai::lower::lower(&request).unwrap();
            let wire: Value = serde_json::from_slice(&response.body).unwrap();
            let items = wire["input"].as_array().unwrap();
            assert_eq!(
                items
                    .iter()
                    .filter(|item| item["encrypted_content"] == "ciphertext")
                    .count(),
                count
            );
            assert_eq!(
                items
                    .iter()
                    .filter(|item| item["content"][0]["text"] == "Visible throughout")
                    .count(),
                2
            );
        }
    });
}
