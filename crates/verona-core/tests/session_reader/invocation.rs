//! Archived request bytes, source maps and dispatch evidence (#679).

use super::*;
use verona_core::{api::ApiError, session::EventDraft};
use verona_model::{
    apply::Payload,
    id::InvocationId,
    invocation::{DispatchStatus, InvocationInput, InvocationProgress, InvocationProgressed},
    refs::ActorRef,
};
use verona_provider::adapter::{AdapterInfo, SourceMap};
use verona_store::{
    catalog::ModelIndexer,
    layout::{OBJECTS_DIR, ProjectStore},
    objects::{FsObjectStore, ObjectError, ObjectStore},
    schema::StoreOptions,
};
use verona_types::MediaType;

#[test]
fn prepared_input_and_dispatch_evidence_stay_separate_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(ProjectStore::open(dir.path(), Arc::new(ModelIndexer)).unwrap());
    let writer = Session::create(SessionEnv::new(
        Arc::<ProjectStore>::clone(&store),
        Arc::<FsObjectStore>::clone(store.objects()),
    ))
    .unwrap();
    let db = store.session_path(&writer.id());
    let provider = Arc::new(ScriptedProvider::new(
        Script::new()
            .adapter_info(AdapterInfo::new("archived-adapter", "1"))
            .turn(Turn::new().text("Recorded output.")),
    ));
    let mut agent = AgentLoop::start(
        writer,
        LoopSetup {
            adapter: Arc::<ScriptedProvider>::clone(&provider),
            credentials: Credentials::None,
            tools: Arc::new(ToolRegistry::new()),
            preamble: RequestPreamble::default(),
            environment: None,
            config: LoopConfig::new(ModelConfig::new("demo")),
        },
    )
    .unwrap();
    agent
        .submit(&Item::text(Role::User, "Original input."))
        .unwrap();
    let reader = agent.session().reader();
    let session_id = reader.id();
    let before = reader.head().unwrap();
    block_on(agent.run()).unwrap();
    let answered = reader.head().unwrap();
    let record = agent
        .session()
        .state()
        .invocations
        .records()
        .next()
        .unwrap()
        .clone();
    let id = record.invocation_id();
    let prepared = reader
        .events(before, answered)
        .unwrap()
        .into_iter()
        .find(|row| row.kind.as_str() == "invocation.prepared")
        .unwrap()
        .seq;
    assert_eq!(reader.invocation_at(id, before).unwrap(), None);
    let first = reader.invocation_at(id, prepared).unwrap().unwrap();
    assert_eq!(first.as_of_seq, prepared);
    assert_eq!(first.record.status, DispatchStatus::Prepared);
    assert!(!first.record.model_received());
    assert_eq!(first.record.output_ref, None);
    let sent = provider.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(first.request, sent[0].body);
    assert_eq!(first.source_map.as_ref(), Some(&sent[0].source_map));
    assert!(sent[0].source_map.resolve("/items/0").is_some());

    let last = reader.invocation_at(id, answered).unwrap().unwrap();
    assert_eq!(last.record, record);
    assert_eq!(last.record.status, DispatchStatus::Responded);
    assert!(last.record.model_received());
    assert!(last.record.output_ref.is_some());
    assert_eq!(last.request, first.request);
    assert_eq!(last.source_map, first.source_map);
    agent
        .submit(&Item::text(Role::User, "Later input."))
        .unwrap();
    let end = reader.head().unwrap();
    assert!(end > answered);
    assert_eq!(reader.invocation_at(id, prepared).unwrap().unwrap(), first);
    drop((agent, reader, store));

    let env = SessionEnv::new(
        Arc::new(SqliteJournal::open_read_only(&db, &StoreOptions::default()).unwrap()),
        Arc::new(FsObjectStore::existing(dir.path().join(OBJECTS_DIR))),
    );
    let cold = SessionReader::open(&env, session_id).unwrap();
    assert_eq!(cold.invocation_at(id, prepared).unwrap().unwrap(), first);
    assert_eq!(cold.invocation_at(id, answered).unwrap().unwrap(), last);
    // A standalone loop freezes no role resolution, like the oldest records.
    // Only this case uses the adapter spelling for the provider registration.
    let usage = cold.usage().unwrap();
    assert_eq!(usage.invocations[&id].role.as_str(), "main");
    assert_eq!(usage.invocations[&id].provider.as_str(), "archived-adapter");
    assert_eq!(cold.head().unwrap(), end);
    assert_eq!(provider.requests().len(), 1);
}

fn prepared_input(bytes: &[u8], map: Option<&[u8]>) -> (SessionEnv, Session, InvocationId) {
    let env = SessionEnv::new(
        Arc::new(SqliteJournal::open_in_memory().expect("open in-memory journal")),
        Arc::new(MemoryObjectStore::new()),
    )
    .with_ids(Arc::new(SequentialIdGen::new()));
    let mut writer = Session::create(env.clone()).expect("create fixture session");
    let preamble = RequestPreamble::default();
    let epoch = writer.start_epoch(&preamble).expect("start fixture epoch");
    writer
        .receive_user_message(&Item::text(Role::User, "Fixture"))
        .expect("record fixture prompt");
    let id = writer.next_id();
    let input = InvocationInput {
        invocation_id: id,
        context_revision_id: writer
            .state()
            .head_revision_id
            .expect("user message created a context revision"),
        epoch_id: writer.state().epoch_id.expect("active epoch"),
        preamble_ref: writer.put_json(&preamble).expect("store preamble"),
        observed_through_seq: writer.head(),
        included_source_refs: vec![],
        control_revision_ref: epoch.defined_by,
        adapter_id: "fixture".into(),
        adapter_version: "1".into(),
        wire_dialect: None,
        model_config_ref: writer
            .put_json(&json!({"model":"fixture"}))
            .expect("store fixture config"),
        request_ref: writer
            .put(&MediaType::OCTET_STREAM, bytes)
            .expect("store exact request"),
        source_map_ref: map.map(|b| writer.put(&MediaType::JSON, b).expect("store source map")),
        omitted_bound_content: vec![],
        cache_marks: None,
        reported_transformations_ref: None,
    };
    writer
        .commit(vec![EventDraft::new(
            writer.next_id(),
            ActorRef::Harness,
            Payload::InvocationPrepared(input),
        )])
        .expect("prepare invocation");
    (env, writer, id)
}

#[test]
fn only_the_requested_body_and_recorded_map_are_required() {
    let bytes = b"{ \"n\": 1, \"n\": 1.00 }\n";
    let (env, writer, id) = prepared_input(bytes, Some(b"[]"));
    let at = writer.head();
    let objects = Arc::new(MemoryObjectStore::new());
    let restricted = SessionEnv::new(env.journal, Arc::<MemoryObjectStore>::clone(&objects));
    let reader = SessionReader::open(&restricted, writer.id()).unwrap();
    for invalid in [Seq::ZERO, at.next().unwrap()] {
        assert!(matches!(reader.invocation_at(id, invalid),
            Err(ApiError::Unavailable { through, .. }) if through == invalid));
    }
    assert_eq!(reader.invocation_at(writer.next_id(), at).unwrap(), None);
    for (kind, data) in [
        (MediaType::OCTET_STREAM, bytes.as_slice()),
        (MediaType::JSON, b"[]"),
    ] {
        assert!(matches!(
            reader.invocation_at(id, at),
            Err(ApiError::Object(ObjectError::NotFound(_)))
        ));
        objects.put(&kind, data).unwrap();
    }
    let view = reader.invocation_at(id, at).unwrap().unwrap();
    assert_eq!(view.request, bytes);
    assert_eq!(view.source_map, Some(SourceMap::new()));
    assert_eq!(objects.len(), 2);
    let (_, bad, id) = prepared_input(bytes, Some(b"{}"));
    assert!(matches!(
        bad.reader().invocation_at(id, bad.head()),
        Err(ApiError::Json(_))
    ));
}

#[test]
fn a_malformed_map_cannot_print_its_contents_in_a_diagnostic() {
    let (_, writer, id) = prepared_input(b"request", Some(br#""private-map-sentinel""#));
    let error = writer
        .reader()
        .invocation_at(id, writer.head())
        .unwrap_err();
    assert!(matches!(error, ApiError::Json(_)));
    for message in [error.to_string(), format!("{error:?}")] {
        assert!(!message.contains("private-map-sentinel"));
        assert!(message.contains("source map"));
        assert!(message.contains(&id.to_string()));
    }
}

#[test]
fn unknown_dispatch_preserves_opaque_input_without_claiming_receipt() {
    let (_, mut writer, id) = prepared_input(b"\xff\x00\x80", None);
    let reader = writer.reader();
    let at = writer.head();
    for progress in [
        InvocationProgress::DispatchIntended,
        InvocationProgress::OutcomeUnknown,
    ] {
        let event = InvocationProgressed {
            invocation_id: id,
            progress,
        };
        let payload = match event.progress {
            InvocationProgress::DispatchIntended => Payload::InvocationDispatched(event),
            _ => Payload::InvocationFailed(event),
        };
        writer
            .commit(vec![EventDraft::new(
                writer.next_id(),
                ActorRef::Harness,
                payload,
            )])
            .unwrap();
    }
    let view = reader.invocation_at(id, writer.head()).unwrap().unwrap();
    assert_eq!(view.record.status, DispatchStatus::Unknown);
    assert!(!view.record.model_received());
    assert_eq!(view.source_map, None);
    assert_eq!(view.request, b"\xff\x00\x80");
    assert_eq!(
        reader.invocation_at(id, at).unwrap().unwrap().record.status,
        DispatchStatus::Prepared
    );
    let summary = format!("{view:?}");
    assert!(summary.contains("Unknown"));
    assert!(!summary.contains("255, 0, 128"));
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(32))]
    #[test]
    fn every_stored_byte_survives_without_rendering(
        body in proptest::collection::vec(proptest::num::u8::ANY, 0..512),
    ) {
        let (_, writer, id) = prepared_input(&body, None);
        let reader = writer.reader();
        let at = writer.head();
        let frozen = reader.invocation_at(id, at).unwrap().unwrap();
        proptest::prop_assert_eq!(frozen.request, body);
        proptest::prop_assert_eq!(reader.head().unwrap(), at);
    }
}
