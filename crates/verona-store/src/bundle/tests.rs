//! Bundle round trips, isolation and rejection before journal publication.

use super::*;
use crate::{catalog::ModelIndexer, sessions::SessionStart};
use proptest::prelude::*;
use serde_json::{Value, json};
use std::sync::Arc;
use verona_model::{
    control::{ConfigApplied, ConfigLayer},
    id::{IdGen, SystemIdGen},
    session::{ProjectBasis, SessionProjectAssigned},
};
use verona_types::SpillHandle;

fn store(dir: &tempfile::TempDir, name: &str) -> ProjectStore {
    ProjectStore::open(dir.path().join(name), Arc::new(ModelIndexer)).unwrap()
}

fn put(store: &ProjectStore, media_type: &MediaType, bytes: &[u8]) -> ObjectRef {
    store
        .objects()
        .put(media_type, bytes)
        .unwrap()
        .meta
        .object_ref()
}

fn create(store: &ProjectStore, config: ObjectRef, title: String) -> SessionId {
    let id = SystemIdGen.next_id();
    store
        .create_session(
            id,
            SessionStart {
                project: SessionProjectAssigned {
                    project_id: "bundle-test".into(),
                    basis: ProjectBasis::Declared,
                    source: None,
                    working_directory: None,
                },
                config: vec![ConfigApplied {
                    layer: ConfigLayer::Project,
                    values_ref: config,
                    source: None,
                }],
                title: Some(title),
            },
        )
        .unwrap();
    id
}

fn export(store: &ProjectStore, id: SessionId) -> Vec<u8> {
    let mut bytes = Vec::new();
    store.export_session(id, &mut bytes).unwrap();
    bytes
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]
    #[test]
    fn restores_exact_history_and_only_its_objects(
        title in ".{0,32}", catalog in prop::collection::vec(any::<u8>(), 0..96),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let source = store(&dir, "from");
        let target = store(&dir, "to");
        let private = put(&source, &MediaType::TEXT_UTF8, b"another session's private object");
        let other = create(&source, private, "other".into());
        let catalog_ref = put(&source, &MediaType::OCTET_STREAM, &catalog);
        let settings = serde_json::to_vec(&json!({
            "verona_settings":"loop", "catalog_ref":catalog_ref,
            "arbitrary_user_value": {"catalog_ref":private}
        })).unwrap();
        let config = put(&source, &MediaType::JSON, &settings);
        let id = create(&source, config, title);
        let state = source.load_session(id).unwrap();
        let events = source.read_events(&id, Seq::ZERO).unwrap();
        let bytes = export(&source, id);
        prop_assert_eq!(&target.import_session(&bytes[..]).unwrap(), &state);
        prop_assert_eq!(target.import_session(&bytes[..]).unwrap(), state);
        prop_assert_eq!(target.read_events(&id, Seq::ZERO).unwrap(), events);
        prop_assert_eq!(export(&target, id), bytes);
        prop_assert!(target.read_events(&other, Seq::ZERO).unwrap().is_empty());
        prop_assert!(!target.objects().exists(private.as_digest()).unwrap());
        prop_assert_eq!(target.objects().get(catalog_ref.as_digest()).unwrap(), source.objects().get(catalog_ref.as_digest()).unwrap());
    }
}

// Produce a self-consistent trailer for deliberately hostile record sets.
// The importer must still reject anything outside the session's object graph.
fn rehash(records: &mut [Value]) {
    let mut hash = blake3::Hasher::new();
    let mut objects = 0;
    for value in records {
        match serde_json::from_value::<Record>(value.clone()).unwrap() {
            Record::Header { .. } => {}
            Record::Event { event } => hash_event(&mut hash, &event).unwrap(),
            Record::Object {
                reference,
                media_type,
                ..
            } => {
                hash_object(&mut hash, reference, &media_type).unwrap();
                objects += 1;
            }
            Record::End { .. } => {
                value["objects"] = json!(objects);
                value["content_digest"] = json!(Blake3Digest::from(hash.finalize()).to_prefixed());
            }
        }
    }
}

#[test]
fn damaged_or_excess_records_never_publish_a_session_or_unrelated_object() {
    let dir = tempfile::tempdir().unwrap();
    let source = store(&dir, "from");
    let target = store(&dir, "to");
    let config = put(&source, &MediaType::JSON, b"{}");
    let id = create(&source, config, "original".into());
    let blob = export(&source, id);
    let records: Vec<Value> = serde_json::Deserializer::from_slice(&blob)
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap();
    let object = records
        .iter()
        .position(|r| r["record"] == "object")
        .unwrap();
    let other = b"unreferenced data";
    let other_ref = ObjectRef::of(other);
    let rejects = |rows: &[Value]| {
        let mut bytes = Vec::new();
        for row in rows {
            serde_json::to_writer(&mut bytes, row).unwrap();
            bytes.push(b'\n');
        }
        assert!(target.import_session(&bytes[..]).is_err());
        assert_eq!(target.read_events(&id, Seq::ZERO).unwrap(), []);
        assert!(!target.objects().exists(config.as_digest()).unwrap());
        assert!(!target.objects().exists(other_ref.as_digest()).unwrap());
    };
    for i in 0..records.len() {
        rejects(&records[..i]);
    }
    let mut wrong = records.clone();
    wrong[object]["data"] = json!(STANDARD.encode(other));
    rejects(&wrong);
    let mut extra = records.clone();
    extra.insert(
        object,
        json!({
            "record":"object", "reference":other_ref, "media_type":"text/plain",
            "data":STANDARD.encode(other)
        }),
    );
    rehash(&mut extra);
    rejects(&extra);
    let mut missing = records.clone();
    missing.remove(object);
    rehash(&mut missing);
    rejects(&missing);
    let mut extra = records.clone();
    extra.push(records.last().unwrap().clone());
    rejects(&extra);
    let mut wrong = records.clone();
    wrong[1]["event"]["seq"] = json!(2);
    rejects(&wrong);
    let mut wrong = records.clone();
    wrong[1]["event"]["session_id"] = json!(SystemIdGen.next_id::<SessionId>());
    rejects(&wrong);
    let mut wrong = records.clone();
    wrong[2]["event"]["id"] = records[1]["event"]["id"].clone();
    rejects(&wrong);
    let mut wrong = records.clone();
    wrong[object]["media_type"] = json!("text/html");
    rejects(&wrong);
    let mut wrong = records.clone();
    wrong[2]["event"]["caused_by"] = json!([{
        "session_id":id,"event_id":records[2]["event"]["id"],
    }]);
    rehash(&mut wrong);
    rejects(&wrong);
    let mut wrong = records;
    wrong[1]["event"]["schema_version"] = json!(42);
    rejects(&wrong);
}

#[test]
fn import_respects_live_writers_and_preserves_diverged_histories() {
    let dir = tempfile::tempdir().unwrap();
    let source = store(&dir, "from");
    let target = store(&dir, "to");
    let id = create(&source, put(&source, &MediaType::JSON, b"{}"), "old".into());
    let bytes = export(&source, id);
    let writer = target.try_session_writer(id).unwrap();
    assert!(matches!(
        target.import_session(&bytes[..]),
        Err(BundleError::Session(SessionError::ActiveWriter(_)))
    ));
    drop(writer);
    target.import_session(&bytes[..]).unwrap();
    let head = target.head(&id).unwrap();
    let changed = target.rename_session(id, head, "changed".into()).unwrap();
    assert!(matches!(target.import_session(&bytes[..]), Err(BundleError::Conflict(s)) if s == id));
    assert_eq!(target.load_session(id).unwrap(), changed);
    assert_eq!(export(&source, id), bytes);
    let archived = source.archive_session(id, head).unwrap();
    let archived_bytes = export(&source, id);
    let fresh = store(&dir, "fresh");
    assert_eq!(fresh.import_session(&archived_bytes[..]).unwrap(), archived);
    assert!(
        fresh
            .resume_session(id, fresh.head(&id).unwrap(), [])
            .is_err()
    );
}

#[test]
fn an_inherited_descriptor_cannot_block_the_next_writer_or_import() {
    let dir = tempfile::tempdir().unwrap();
    let source = store(&dir, "from");
    let target = store(&dir, "to");
    let id = create(&source, put(&source, &MediaType::JSON, b"{}"), "old".into());
    let bytes = export(&source, id);
    let lease = target.try_session_writer(id).unwrap();
    // Model a launch between fork and exec without depending on its timing.
    let inherited = lease.duplicate_descriptor().unwrap();
    drop(lease);
    drop(target.try_session_writer(id).unwrap());
    let state = target.import_session(&bytes[..]).unwrap();
    assert_eq!(state, source.load_session(id).unwrap());
    drop(inherited);
}

#[test]
fn nested_runtime_receipts_include_their_typed_dependencies() {
    use super::edges::Kind;
    let dir = tempfile::tempdir().unwrap();
    let project = store(&dir, "nested");
    let json_ref = |v: &Value| put(&project, &MediaType::JSON, &serde_json::to_vec(v).unwrap());
    let blob = put(&project, &MediaType::OCTET_STREAM, b"whole tool output");
    let foreign = put(
        &project,
        &MediaType::OCTET_STREAM,
        b"private unrelated object",
    );
    let trace = json_ref(&json!(["resolution attempt"]));
    let resolution = json_ref(&json!({"trace_ref":trace}));
    let model = json_ref(&json!({"role_resolution_ref":resolution}));
    let error = json_ref(&json!({"message":"temporary"}));
    let retry = json_ref(&json!({"outcome":{"type":"retry_scheduled","error_ref":error}}));
    let spill = json_ref(&json!({
        "content": [], "decision": {}, "structured":{"trace_ref":foreign},
        "truncation": {"handle":format!("spill:{}", blob.as_digest())}
    }));
    // The same bytes also appear in an ordinary opaque field. The graph
    // must still traverse the edges from the richer typed positions.
    let mut edges = Edges::default();
    edges.pending.extend([
        (model, Kind::Plain),
        (model, Kind::ModelConfig),
        (spill, Kind::ToolResult),
        (retry, Kind::TransportAttempt),
    ]);
    let mut counts = std::collections::BTreeMap::new();
    let objects = edges
        .walk(project.objects().as_ref(), |reference, _| {
            *counts.entry(reference).or_insert(0) += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        objects,
        BTreeSet::from([blob, trace, resolution, model, error, retry, spill])
    );
    assert!(counts.values().all(|n| *n == 1));
}

#[test]
fn only_the_spill_form_of_a_truncation_handle_is_an_edge() {
    use super::edges::Kind;
    let dir = tempfile::tempdir().unwrap();
    let project = store(&dir, "spill");
    let blob = put(&project, &MediaType::TEXT_UTF8, b"whole tool output");
    let hex = blob.as_digest().to_hex();
    let walk = |handle: Value| {
        let result = put(
            &project,
            &MediaType::JSON,
            &serde_json::to_vec(&json!({
                "content": [], "decision": {}, "truncation": {"handle": handle}
            }))
            .unwrap(),
        );
        let mut edges = Edges::default();
        edges.pending.insert((result, Kind::ToolResult));
        edges.walk(project.objects().as_ref(), |_, _| Ok(()))
    };
    let objects = walk(json!(SpillHandle::from_digest(blob.into()))).unwrap();
    assert!(objects.contains(&blob));
    // `SpillHandle` parses the bare digest and trims whitespace, because the
    // model writes handles back. A stored record holds only the form it
    // writes.
    for handle in [
        json!(hex),
        json!(format!("blake3:{hex}")),
        json!(format!(" spill:{hex}")),
        json!(format!("spill:{}", hex.to_uppercase())),
        json!(format!("spill:{}", &hex[1..])),
        json!(7),
    ] {
        assert!(
            matches!(walk(handle.clone()), Err(BundleError::Invalid(_))),
            "{handle} was followed"
        );
    }
}

#[test]
fn the_trailer_writes_its_digest_with_the_blake3_prefix() {
    let digest = Blake3Digest::of(b"");
    let end = Record::End {
        content_digest: digest,
        objects: 2,
    };
    // The trailer main wrote for the same digest, when it was an `ObjectRef`.
    let json = r#"{"record":"end","content_digest":"blake3:af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262","objects":2}"#;
    assert_eq!(serde_json::to_string(&end).unwrap(), json);
    assert!(matches!(
        serde_json::from_str::<Record>(json).unwrap(),
        Record::End { content_digest, objects: 2 } if content_digest == digest
    ));
    let bare = json.replace("blake3:", "");
    assert!(serde_json::from_str::<Record>(&bare).is_err());
}

#[test]
fn corrupt_existing_bytes_prevent_publication_even_with_matching_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let source = store(&dir, "from");
    let target = store(&dir, "to");
    let reference = put(&source, &MediaType::JSON, b"{}");
    let id = create(&source, reference, "source".into());
    let bundle = export(&source, id);
    put(&target, &MediaType::JSON, b"{}");
    let path = target.objects().object_path(reference.as_digest());
    let mut stored = std::fs::read(&path).unwrap();
    *stored.last_mut().unwrap() ^= 1;
    std::fs::write(path, stored).unwrap();
    assert!(matches!(
        target.import_session(&bundle[..]),
        Err(BundleError::Object(ObjectError::Corrupt { .. }))
    ));
    assert_eq!(target.read_events(&id, Seq::ZERO).unwrap(), []);
}

#[test]
fn revoking_commands_carry_their_templates_and_unknown_actors_block_export() {
    use verona_model::control::{Grant, GrantEndReason, GrantEnded, GrantScope};
    use verona_model::refs::ActorRef;

    let dir = tempfile::tempdir().unwrap();
    let source = store(&dir, "from");
    let target = store(&dir, "to");
    let permits = put(&source, &MediaType::JSON, b"{}");
    let template = put(&source, &MediaType::TEXT_UTF8, b"revoke permission");
    let id = create(&source, permits, "test".into());
    let append_pair = |by: ActorRef| {
        let mut given = source.read_events(&id, Seq::ZERO).unwrap().pop().unwrap();
        let head = given.seq;
        given.id = SystemIdGen.next_id();
        given.seq = head.next().unwrap();
        given.kind = EventKind::ControlGrantGiven;
        let grant_id = SystemIdGen.next_id();
        given.data = json!(Grant {
            id: grant_id,
            permits_ref: permits,
            scope: GrantScope::Session,
            granted_by: ActorRef::User,
            defined_by: given.event_ref()
        });
        let mut revoked = given.clone();
        revoked.id = SystemIdGen.next_id();
        revoked.seq = given.seq.next().unwrap();
        revoked.kind = EventKind::ControlGrantRevoked;
        revoked.data = json!(GrantEnded {
            grant_id,
            reason: GrantEndReason::Revoked { by }
        });
        Projector::new()
            .append_events(&source, &id, head, &[given, revoked])
            .unwrap();
    };
    append_pair(ActorRef::Command {
        template_ref: template,
    });
    let bytes = export(&source, id);
    assert_eq!(
        target.import_session(&bytes[..]).unwrap(),
        source.load_session(id).unwrap()
    );
    assert_eq!(
        target.objects().get(template.as_digest()).unwrap().bytes,
        b"revoke permission"
    );
    append_pair(serde_json::from_value(json!({"type":"future_host"})).unwrap());
    let error = source.export_session(id, Vec::new()).unwrap_err();
    assert!(
        matches!(error, BundleError::Invalid(ref e) if e.contains("future_host")),
        "{error}"
    );
}
