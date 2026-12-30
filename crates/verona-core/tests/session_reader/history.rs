//! Reads pinned to a session's journal position (#661, #672).

use super::*;
use verona_core::{api::ApiError, scheduler::SchedulerConfig, session::EventDraft};
use verona_model::{
    apply::Payload,
    control::{ApprovalMode, ControlChange, DecisionKind},
    id::{EventId, SessionId},
    refs::ActorRef,
};
use verona_permissions::rule::{Layer, Rule, ToolSelector};
use verona_store::{
    catalog::ModelIndexer,
    journal::{Appended, Journal, JournalError, NewEvent, StoredEvent, WithinAppend},
    layout::{OBJECTS_DIR, ProjectStore},
    objects::FsObjectStore,
    schema::StoreOptions,
};
use verona_types::MediaType;

fn scope_agent(writer: Session, adapter: Arc<ScriptedProvider>, model: ModelConfig) -> AgentLoop {
    let setup = LoopSetup {
        adapter,
        credentials: Credentials::None,
        tools: Arc::new(ToolRegistry::new()),
        preamble: RequestPreamble::default(),
        environment: None,
        config: LoopConfig::new(model).with_max_iterations(std::num::NonZeroUsize::MIN),
    }
    .with_scope_tools()
    .expect("install scope tools");
    let mut agent = AgentLoop::start(writer, setup).expect("start scope session");
    let mut scheduler = SchedulerConfig::default();
    for name in ["scope_enter", "scope_finish"] {
        scheduler
            .rules
            .push(Layer::Session, Rule::allow(ToolSelector::name(name)));
    }
    agent.set_scheduler(scheduler);
    agent
}

#[test]
fn a_preview_position_keeps_the_open_scope_after_finish_and_cold_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(ProjectStore::open(dir.path(), Arc::new(ModelIndexer)).unwrap());
    let mut writer = Session::create(SessionEnv::new(
        Arc::<ProjectStore>::clone(&store),
        Arc::<FsObjectStore>::clone(store.objects()),
    ))
    .unwrap();
    let id = writer.id();
    let db = store.session_path(&id);
    writer
        .commit(vec![EventDraft::new(
            writer.next_id(),
            ActorRef::User,
            Payload::ControlChanged(ControlChange::ApprovalMode {
                decision: DecisionKind::LifecycleProposal,
                mode: ApprovalMode::AcceptAll,
            }),
        )])
        .unwrap();
    // The scope tool will reuse these bytes for a JSON brief. Only the
    // outer quotes are storage syntax. The inner pair is part of the brief.
    let brief = r#""Report""#;
    let brief_ref = writer
        .put(&MediaType::TEXT_UTF8, &serde_json::to_vec(brief).unwrap())
        .unwrap();
    let provider = Arc::new(ScriptedProvider::new(
        Script::new()
            .turn(Turn::new().tool_call(
                "start",
                "scope_enter",
                json!({"goal":"Check the report.", "brief":brief}),
            ))
            .turn(Turn::new().tool_call("end", "scope_finish", json!({"narrative":"Verified."}))),
    ));
    let model = ModelConfig::new("demo");
    let mut agent = scope_agent(writer, Arc::clone(&provider), model.clone());
    agent.submit(&Item::text(Role::User, "Inspect")).unwrap();
    block_on(agent.run()).unwrap();
    let reader = agent.session().reader();
    let view = reader.preview(&model, provider.as_ref()).unwrap();
    let at = view.as_of_seq;
    let prefix = reader.transcript(Seq::ZERO, at).unwrap();
    assert!(prefix.iter().any(|e| e.kind() == "scope_entered"));
    let open = agent.session().state().clone();
    assert_eq!(open.context.stack().unwrap().len(), 1);
    assert_eq!(open.invocations.records().count(), 1);
    block_on(agent.run()).unwrap();
    agent
        .session_mut()
        .set_control(Control::PermissionMode {
            mode: PermissionMode::Plan,
        })
        .unwrap();
    provider.assert_finished();
    let finished = agent.session().state().clone();
    let end = agent.session().head();
    assert!(finished.context.stack().unwrap().is_empty());
    assert_eq!(finished.invocations.records().count(), 2);
    assert_eq!(reader.state_at(at).unwrap(), open);
    assert_eq!(reader.state_at(end).unwrap(), finished);
    let closed = reader.events(at, end).unwrap();
    let suffix = reader.transcript(at, end).unwrap();
    assert!(suffix.iter().any(|e| e.kind() == "scope_closed"));
    assert_eq!(reader.transcript(Seq::ZERO, at).unwrap(), prefix);
    assert!(
        closed
            .iter()
            .any(|e| e.kind.as_str() == "context.transition_committed")
    );
    assert_eq!(reader.head().unwrap(), end);
    drop((reader, agent, store));

    let env = SessionEnv::new(
        Arc::new(SqliteJournal::open_read_only(&db, &StoreOptions::default()).unwrap()),
        Arc::new(FsObjectStore::existing(dir.path().join(OBJECTS_DIR))),
    );
    let cold = SessionReader::open(&env, id).unwrap();
    assert_eq!(cold.events(at, end).unwrap(), closed);
    assert_eq!(cold.transcript(at, end).unwrap(), suffix);
    let replay: Vec<_> =
        block_on(async { cold.subscribe(Seq::ZERO).await?.try_collect().await }).unwrap();
    assert_eq!([prefix, suffix].concat(), replay);
    assert_eq!(cold.state_at(at).unwrap(), open);
    assert_eq!(cold.state().unwrap(), finished);
    assert_eq!(
        cold.object(brief_ref).unwrap().meta.media_type,
        MediaType::TEXT_UTF8
    );
    assert_eq!(block_on(replayed_goals(&cold)), [brief]);
    assert_eq!(cold.head().unwrap(), end);
}

async fn replayed_goals(reader: &SessionReader) -> Vec<String> {
    let rows: Vec<_> = reader
        .subscribe(Seq::ZERO)
        .await
        .expect("open cold transcript")
        .try_collect()
        .await
        .expect("read cold transcript");
    rows.into_iter()
        .filter_map(|event| match event {
            ClientEvent::Durable(row) => match row.event {
                Durable::ScopeEntered { goal, .. } => Some(goal),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

#[test]
fn a_damaged_later_payload_does_not_change_a_valid_prefix() {
    let (env, agent) = session(Script::new());
    let s = agent.session();
    let reader = s.reader();
    let at = s.head();
    let transcript = reader.transcript(Seq::ZERO, at).unwrap();
    let mut future = env
        .journal
        .read_events(&s.id(), Seq::ZERO)
        .unwrap()
        .pop()
        .unwrap();
    future.id = s.next_id();
    future.seq = at.next().unwrap();
    future.schema_version = u32::MAX;
    future
        .unknown_fields
        .insert("future_field".into(), json!({"retained":true}));
    let newer = NewEvent::from_stored(&future.to_stored().unwrap());
    let mut damaged = newer.clone();
    damaged.id = s.next_id::<EventId>();
    damaged.payload = b"unfinished".to_vec();
    env.journal.append(&s.id(), at, &[newer, damaged]).unwrap();
    let end = reader.head().unwrap();
    assert!(matches!(reader.events(at, end),
            Err(ApiError::Journal(JournalError::CorruptRow { seq, .. })) if seq == end));
    assert_eq!(reader.state_at(at).unwrap(), *s.state());
    assert_eq!(reader.transcript(Seq::ZERO, at).unwrap(), transcript);
    assert_eq!(reader.transcript(end, end).unwrap(), []);
    assert!(matches!(reader.transcript(at, end),
        Err(ApiError::Journal(JournalError::CorruptRow { seq, .. })) if seq == end));
    assert_eq!(reader.transcript(at, future.seq).unwrap(), []);
    assert_eq!(reader.events(at, future.seq).unwrap(), [future]);
}

#[test]
fn empty_ranges_are_distinct_from_unavailable_positions() {
    let (_, agent) = session(Script::new());
    let r = agent.session().reader();
    let head = r.head().unwrap();
    for at in [Seq::ZERO, head] {
        assert_eq!(r.events(at, at).unwrap(), []);
        assert_eq!(r.transcript(at, at).unwrap(), []);
    }
    assert!(matches!(
        r.state_at(Seq::ZERO),
        Err(ApiError::Unavailable { .. })
    ));
    assert!(matches!(
        r.events(head, Seq::ZERO),
        Err(ApiError::ReversedRange { .. })
    ));
    assert!(matches!(
        r.transcript(head, Seq::ZERO),
        Err(ApiError::ReversedRange { .. })
    ));
    for future in [head.next().unwrap(), Seq::new(u64::MAX)] {
        assert!(matches!(
            r.transcript(future, future),
            Err(ApiError::Unavailable { .. })
        ));
        assert!(matches!(
            r.transcript(Seq::ZERO, future),
            Err(ApiError::Unavailable { .. })
        ));
        assert!(matches!(
            r.events(future, future),
            Err(ApiError::Unavailable { .. })
        ));
        assert!(matches!(
            r.state_at(future),
            Err(ApiError::Unavailable { .. })
        ));
    }
    assert_eq!(r.state_at(head).unwrap(), r.state().unwrap());
}

// Exercise the default range implementation for third-party journals. A
// different thread commits between checking the head and reading the rows.
struct Advancing(SessionEnv);

impl Journal for Advancing {
    fn head(&self, session: &SessionId) -> Result<Seq, JournalError> {
        self.0.journal.head(session)
    }

    #[expect(
        clippy::unwrap_in_result,
        reason = "a test double fails the test instead of returning an error to the code under test"
    )]
    #[expect(clippy::disallowed_methods, reason = "the function joins the thread")]
    fn read(&self, session: &SessionId, after: Seq) -> Result<Vec<StoredEvent>, JournalError> {
        let env = self.0.clone();
        let id = *session;
        std::thread::spawn(move || {
            let mut writer = Session::open(env, id).expect("reopen writer");
            writer
                .set_control(Control::Role {
                    role: "later".into(),
                })
                .expect("advance the writer");
        })
        .join()
        .expect("competing writer");
        self.0.journal.read(session, after)
    }

    fn append_with(
        &self,
        _: &SessionId,
        _: Seq,
        _: &[NewEvent],
        _: &mut WithinAppend<'_>,
    ) -> Result<Appended, JournalError> {
        panic!("a historical query must never append")
    }
}

#[test]
fn a_concurrent_change_cannot_move_the_selected_position() {
    let (env, agent) = session(Script::new());
    let id = agent.session().id();
    let expected = agent.session().state().clone();
    let at = agent.session().head();
    let events = agent.session().reader().transcript(Seq::ZERO, at).unwrap();
    drop(agent);
    let objects = Arc::new(MemoryObjectStore::new());
    let read_env = SessionEnv::new(
        Arc::new(Advancing(env.clone())),
        Arc::<MemoryObjectStore>::clone(&objects),
    );
    let reader = SessionReader::open(&read_env, id).unwrap();
    assert_eq!(reader.state_at(at).unwrap(), expected);
    let advanced = at.next().unwrap();
    assert_eq!(reader.head().unwrap(), advanced);
    assert_eq!(reader.transcript(Seq::ZERO, at).unwrap(), events);
    assert_eq!(reader.head().unwrap(), advanced.next().unwrap());
    assert_ne!(
        SessionReader::open(&env, id).unwrap().state().unwrap(),
        expected
    );
    assert_eq!(objects.len(), 0);
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(24))]
    #[test]
    fn selected_ranges_match_the_writers_saved_history(
        actions in proptest::collection::vec(proptest::bool::ANY, 1..10),
        start in 0_usize..32, end in 0_usize..32,
    ) {
        let (env, mut agent) = session(Script::new());
        let writer = agent.session_mut();
        let reader = writer.reader();
        let mut saved = vec![(writer.head(), writer.state().clone())];
        for (i, message) in actions.into_iter().enumerate() {
            if message {
                writer.receive_user_message(&Item::text(Role::User, format!("message {i}"))).unwrap();
            } else {
                writer.set_control(Control::Role { role: format!("role-{i}").into() }).unwrap();
            }
            saved.push((writer.head(), writer.state().clone()));
        }
        let history = env.journal.read_events(&writer.id(), Seq::ZERO).unwrap();
        let a = start % (history.len() + 1);
        let b = end % (history.len() + 1);
        let (lo, hi) = (a.min(b), a.max(b));
        let (after, through) = (Seq::new(lo as u64), Seq::new(hi as u64));
        let read = reader.events(after, through).unwrap();
        proptest::prop_assert_eq!(read.as_slice(), &history[lo..hi]);
        let cold = SessionReader::open(&env, writer.id()).unwrap();
        let replay: Vec<_> = block_on(async {
            cold.subscribe(after).await?.try_collect().await
        }).unwrap();
        let expected: Vec<_> = replay.into_iter()
            .take_while(|event| event.seq().unwrap() <= through)
            .collect();
        proptest::prop_assert_eq!(reader.transcript(after, through).unwrap(), &expected[..]);
        proptest::prop_assert_eq!(cold.transcript(after, through).unwrap(), expected);
        for (at, expected) in saved {
            proptest::prop_assert_eq!(reader.state_at(at).unwrap(), expected);
        }
        proptest::prop_assert_eq!(reader.head().unwrap(), writer.head());
    }
}

#[test]
fn invisible_transitions_need_no_objects_but_visible_messages_require_their_own() {
    use verona_store::objects::{ObjectError, ObjectStore};

    let (env, mut agent) = session(Script::new());
    let s = agent.session_mut();
    let from = s.head();
    s.receive_user_message(&Item::text(Role::User, "Earlier"))
        .unwrap();
    let mid = s.head();
    let id = s.with_command(&ClientCommandId::from("editor/α:2"), |s| {
        s.receive_user_message(&Item::text(Role::User, "Selected"))
            .unwrap()
    });
    let through = s.head();
    let reference = s.state().inbox.get(id).unwrap().received.content_ref;
    let selected = s.reader().object(reference).unwrap();
    let objects = Arc::new(MemoryObjectStore::new());
    let restricted = SessionEnv::new(
        Arc::clone(&env.journal),
        Arc::<MemoryObjectStore>::clone(&objects),
    );
    let reader = SessionReader::open(&restricted, s.id()).unwrap();
    let receipt = mid.next().unwrap();
    assert!(receipt < through);
    // The position after the receipt only commits a context extension.
    // A live stream could block here until the next visible event.
    assert_eq!(reader.transcript(receipt, through).unwrap(), []);
    assert!(matches!(
        reader.transcript(mid, through),
        Err(ApiError::Object(ObjectError::NotFound(digest))) if digest == selected.meta.digest
    ));
    objects
        .put(&selected.meta.media_type, &selected.bytes)
        .unwrap();
    let events = reader.transcript(mid, through).unwrap();
    let [ClientEvent::Durable(event)] = events.as_slice() else {
        panic!("expected the second message")
    };
    assert_eq!(event.seq, receipt);
    assert_eq!(event.id, reader.events(mid, receipt).unwrap()[0].id);
    assert_eq!(event.command, Some(ClientCommandId::from("editor/α:2")));
    assert!(matches!(
        reader.transcript(from, through),
        Err(ApiError::Object(ObjectError::NotFound(_)))
    ));
    assert_eq!(objects.len(), 1);
    assert_eq!(s.head(), through);
}
