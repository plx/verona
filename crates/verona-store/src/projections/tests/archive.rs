//! Historical archive search integration tests. Owned by #251.

use std::sync::Arc;

use proptest::prelude::*;
use serde_json::json;
use tempfile::TempDir;
use verona_content::{
    block::{ContentBlock, ReasoningBlock},
    item::{Item, Role},
};
use verona_model::{
    apply::Payload,
    event::Attribution,
    id::{AttemptId, EntryId, IdGen, NoteId, ObjectRef, ScopeId, Seq, SequentialIdGen},
    message::{MessageReceived, MessageSent},
    outcome::Note,
    refs::{ActorRef, ExportRef},
    session::{ProjectBasis, SessionProjectAssigned},
};
use verona_types::{MediaType, error::ErrorChain};

use super::Builder;
use crate::{
    catalog::ModelIndexer,
    journal::Journal,
    layout::ProjectStore,
    objects::ObjectStore,
    projections::{Projector, open_read_only},
    schema::StoreOptions,
    search::{ArchiveQuery, ArchiveRecordKind, ArchiveResults},
};

fn open(dir: &TempDir) -> ProjectStore {
    ProjectStore::open(dir.path().join("project"), Arc::new(ModelIndexer))
        .expect("open fixture project")
}
fn put(store: &ProjectStore, media: &MediaType, bytes: &[u8]) -> ObjectRef {
    store
        .objects()
        .put(media, bytes)
        .expect("put fixture object")
        .meta
        .object_ref()
}
fn assign(b: &mut Builder, name: &str) {
    b.commit(Payload::SessionProjectAssigned(SessionProjectAssigned {
        project_id: name.into(),
        basis: ProjectBasis::Declared,
        working_directory: None,
        source: None,
    }));
}
fn note(b: &mut Builder, text: ObjectRef, attempt: Option<AttemptId>) -> NoteId {
    let (id, at) = b.next_ref();
    let note = b.ids.next_id();
    b.commit_as(
        id,
        Payload::NoteRecorded(Note {
            id: note,
            text_ref: text,
            source_refs: vec![],
            metadata: None,
            defined_by: at,
        }),
    );
    if let Some(attempt) = attempt {
        b.events.last_mut().expect("recorded note").attribution = Some(Attribution {
            attempt_id: Some(attempt),
            invocation_id: None,
            operation_id: None,
            policy_id: None,
        });
    }
    note
}
fn kinds(results: &ArchiveResults) -> Vec<&str> {
    results.hits.iter().map(|hit| hit.kind.as_str()).collect()
}

#[test]
fn a_direct_note_survives_nested_scope_collapse_and_rebuild() {
    let dir = TempDir::new().expect("create temp dir");
    let store = open(&dir);
    // The existing lifecycle fixture references these objects in its content and results.
    for text in ["work", "result", "narrative"] {
        put(&store, &MediaType::TEXT_UTF8, text.as_bytes());
    }
    let mut b = Builder::new();
    assign(&mut b, "repo-one");
    let parent = b.enter();
    let inner = b.enter();
    let inner_scope = b.state.attempts.get(inner).unwrap().scope_id;
    let outer_scope = b.state.attempts.get(parent).unwrap().scope_id;
    let reference = put(
        &store,
        &MediaType::JSON,
        br#""Original stratigraphy finding""#,
    );
    let id = note(&mut b, reference, Some(inner));
    // A time-range filter would incorrectly attribute this independent message to the open child.
    let unrelated = put(&store, &MediaType::TEXT_UTF8, b"unrelated stratigraphy");
    b.commit(Payload::MessageReceived(MessageReceived {
        message_id: b.ids.next_id(),
        from: ActorRef::User,
        target_session_id: b.session,
        target_attempt_id: None,
        origin: None,
        in_reply_to: None,
        content_ref: unrelated,
    }));
    b.finish(false);
    b.finish(false);
    let projector = Projector::new();
    projector
        .append_events(&store, &b.session, Seq::ZERO, &b.events)
        .unwrap();
    let conn = open_read_only(&store.session_path(&b.session), &StoreOptions::default()).unwrap();
    // The posting is already in SQLite at the committed projection frontier.
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM archive_text WHERE archive_text MATCH 'stratigraphy'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
    let mut q = ArchiveQuery::new("stratigraphy");
    let all = store.search(&q).unwrap();
    assert_eq!(kinds(&all), ["message_received", "note"]);
    assert_eq!(all.incomplete_events, 0);
    for scope in [inner_scope, outer_scope] {
        q.scope = Some(scope);
        let result = store.search(&q).unwrap();
        assert_eq!(kinds(&result), ["note"]);
        assert_eq!(result.hits[0].record_id, id.to_string());
        assert!(result.hits[0].snippet.contains("Original stratigraphy"));
    }
    projector.rebuild(&store, &b.session).unwrap();
    q.scope = None;
    assert_eq!(store.search(&q).unwrap(), all);
    let reopened = open(&dir);
    assert_eq!(reopened.search(&q).unwrap(), all);
}

#[test]
fn project_and_session_filters_use_identity_and_preserve_global_limit() {
    let dir = TempDir::new().expect("create temp dir");
    let store = open(&dir);
    let mut a = Builder::new();
    let mut b = Builder::with_ids(SequentialIdGen::starting_at(12345));
    let body = put(&store, &MediaType::TEXT_UTF8, b"Shared calibration");
    for (session, project) in [(&mut a, "first"), (&mut b, "second")] {
        assign(session, project);
        note(session, body, None);
        // Historical journal-only writers have no projection tables yet.
        store
            .append_events(&session.session, Seq::ZERO, &session.events)
            .unwrap();
    }
    let query = ArchiveQuery::new("calibration");
    let both = store.search(&query).unwrap();
    assert_eq!(both.hits.len(), 2);
    for (session, project) in [(&a, "first"), (&b, "second")] {
        let result = store
            .search(&ArchiveQuery {
                project: Some(&project.into()),
                ..query.clone()
            })
            .unwrap();
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].event.session_id, session.session);
        assert_eq!(
            result,
            store
                .search(&ArchiveQuery {
                    session: Some(session.session),
                    ..query.clone()
                })
                .unwrap()
        );
    }
    assert_eq!(
        store
            .search(&ArchiveQuery {
                limit: 1,
                ..query.clone()
            })
            .unwrap()
            .hits[0],
        both.hits[0]
    );
    assert_eq!(
        store
            .search(&ArchiveQuery {
                session: Some(b.ids.next_id()),
                ..query
            })
            .unwrap()
            .hits,
        Vec::new()
    );
}

#[test]
fn note_text_is_found_whatever_the_case_or_parameters_of_its_media_type() {
    let dir = TempDir::new().expect("create temp dir");
    let store = open(&dir);
    let mut b = Builder::new();
    for (media_type, text) in [
        ("Text/Markdown; charset=UTF-8", "Markdown pumice"),
        ("Application/JSON ; v=1", r#""Plain json granite""#),
        ("application/LD+JSON", r#""Suffixed json basalt""#),
        ("image/png", "Binary obsidian"),
    ] {
        let media_type = MediaType::new(media_type).unwrap();
        note(&mut b, put(&store, &media_type, text.as_bytes()), None);
    }
    Projector::new()
        .append_events(&store, &b.session, Seq::ZERO, &b.events)
        .unwrap();
    for word in ["pumice", "granite", "basalt"] {
        assert_eq!(
            kinds(&store.search(&ArchiveQuery::new(word)).unwrap()),
            ["note"],
            "{word}"
        );
    }
    assert_eq!(
        kinds(&store.search(&ArchiveQuery::new("obsidian")).unwrap()),
        Vec::<&str>::new()
    );
}

#[test]
fn an_archive_indexed_at_version_2_is_rebuilt_with_case_insensitive_media_types() {
    let dir = TempDir::new().expect("create temp dir");
    let store = open(&dir);
    let mut b = Builder::new();
    let media_type = MediaType::new("Text/Markdown").unwrap();
    note(&mut b, put(&store, &media_type, b"Markdown pumice"), None);
    Projector::new()
        .append_events(&store, &b.session, Seq::ZERO, &b.events)
        .unwrap();
    let q = ArchiveQuery::new("pumice");
    assert_eq!(kinds(&store.search(&q).unwrap()), ["note"]);

    // Version 2 compared media types case-sensitively and indexed this note
    // with no text. At the current version its frontier stays current.
    let conn = rusqlite::Connection::open(store.session_path(&b.session)).unwrap();
    conn.execute("UPDATE archive_text SET body = ''", [])
        .unwrap();
    assert_eq!(kinds(&store.search(&q).unwrap()), Vec::<&str>::new());

    conn.execute(
        "UPDATE projection_meta SET value = 2 WHERE key = 'version'",
        [],
    )
    .unwrap();
    let rebuilt = store.search(&q).unwrap();
    assert_eq!(kinds(&rebuilt), ["note"]);
    assert_eq!(rebuilt.incomplete_events, 0);
}

#[test]
fn deferred_objects_arriving_after_commit_are_retried_without_new_events() {
    let dir = TempDir::new().expect("create temp dir");
    let store = open(&dir);
    let mut b = Builder::new();
    let bytes = b"Recovered notebook";
    note(&mut b, ObjectRef::of(bytes), None);
    Projector::new()
        .append_events(&store, &b.session, Seq::ZERO, &b.events)
        .unwrap();
    let q = ArchiveQuery::new("notebook");
    assert_eq!(
        store.search(&q).unwrap(),
        ArchiveResults {
            hits: vec![],
            incomplete_events: 1
        }
    );
    put(&store, &MediaType::TEXT_UTF8, bytes);
    let restored = store.search(&q).unwrap();
    assert_eq!(kinds(&restored), ["note"]);
    assert_eq!(restored.incomplete_events, 0);
    assert_eq!(store.search(&q).unwrap(), restored);
}

#[test]
fn search_indexes_message_text_outcomes_and_export_descriptions() {
    let dir = TempDir::new().expect("create temp dir");
    let store = open(&dir);
    let mut b = Builder::new();
    for text in ["work", "result", "narrative"] {
        put(&store, &MediaType::TEXT_UTF8, text.as_bytes());
    }
    b.enter();
    let body = Item::new(
        Role::User,
        vec![
            ContentBlock::text("Pollen measurements"),
            ContentBlock::Reasoning(ReasoningBlock {
                text: "hiddenneedle".into(),
                ..Default::default()
            }),
        ],
    );
    let body = put(
        &store,
        &MediaType::JSON,
        &serde_json::to_vec(&body).unwrap(),
    );
    b.commit(Payload::MessageSent(MessageSent {
        message_id: b.ids.next_id(),
        target_session_id: b.ids.next_id(),
        target_attempt_id: None,
        in_reply_to: None,
        content_ref: body,
    }));
    let content = put(
        &store,
        &MediaType::JSON,
        &serde_json::to_vec(&json!({"description":"Pollen archive"})).unwrap(),
    );
    b.commit(Payload::ExportRecorded(ExportRef {
        id: b.ids.next_id(),
        kind: "dataset".into(),
        descriptor_ref: content,
    }));
    b.finish(false);
    store
        .append_events(&b.session, Seq::ZERO, &b.events)
        .unwrap();
    assert_eq!(
        kinds(&store.search(&ArchiveQuery::new("pollen")).unwrap()),
        ["export", "message_sent"]
    );
    assert_eq!(
        kinds(&store.search(&ArchiveQuery::new("narrative")).unwrap()),
        ["outcome"]
    );
    assert_eq!(
        kinds(&store.search(&ArchiveQuery::new("work")).unwrap()),
        ["content"]
    );
    assert_eq!(
        store
            .search(&ArchiveQuery::new("hiddenneedle"))
            .unwrap()
            .hits,
        Vec::new()
    );
}

#[test]
fn message_mirrors_are_deduplicated_only_when_the_content_matches() {
    use verona_model::{
        entry::EntryBody,
        refs::SourceRef,
        transition::{self, Append, NewEntry},
    };
    let dir = TempDir::new().expect("create temp dir");
    let store = open(&dir);
    let mut b = Builder::new();
    let original = put(&store, &MediaType::TEXT_UTF8, b"Calibrated sensor");
    let updated = put(&store, &MediaType::TEXT_UTF8, b"Calibrated replacement");
    let message = b.ids.next_id();
    b.commit(Payload::MessageReceived(MessageReceived {
        message_id: message,
        from: ActorRef::User,
        target_session_id: b.session,
        target_attempt_id: None,
        origin: None,
        in_reply_to: None,
        content_ref: original,
    }));
    let (event, at) = b.next_ref();
    let added = [original, updated]
        .into_iter()
        .map(|content_ref| {
            NewEntry::new(
                b.ids.next_id(),
                EntryBody::Content {
                    content_ref,
                    source_refs: vec![SourceRef::Message {
                        message_id: message,
                    }],
                    origin_attempt_id: None,
                    protocol_group_id: None,
                },
            )
        })
        .collect();
    let transition = transition::append(
        &b.state,
        Append {
            expected_head: b.state.head_revision_id,
            revision_id: b.ids.next_id(),
            added,
            defined_by: at,
        },
    )
    .unwrap();
    b.transition(event, transition);
    store
        .append_events(&b.session, Seq::ZERO, &b.events)
        .unwrap();
    assert_eq!(
        kinds(&store.search(&ArchiveQuery::new("calibrated")).unwrap()),
        ["content", "message_received"]
    );
    assert_eq!(
        kinds(&store.search(&ArchiveQuery::new("sensor")).unwrap()),
        ["message_received"]
    );
}

fn append_text(b: &mut Builder, body: ObjectRef, mirror: bool) -> EntryId {
    use verona_model::{
        entry::EntryBody,
        refs::SourceRef,
        transition::{self, Append, NewEntry},
    };

    let mut sources = Vec::new();
    if mirror {
        let message = b.ids.next_id();
        b.commit(Payload::MessageReceived(MessageReceived {
            message_id: message,
            from: ActorRef::User,
            target_session_id: b.session,
            target_attempt_id: None,
            origin: None,
            in_reply_to: None,
            content_ref: body,
        }));
        sources.push(SourceRef::Message {
            message_id: message,
        });
    }
    let (event, at) = b.next_ref();
    let id = b.ids.next_id();
    let transition = transition::append(
        &b.state,
        Append {
            expected_head: b.state.head_revision_id,
            revision_id: b.ids.next_id(),
            defined_by: at,
            added: vec![NewEntry::new(
                id,
                EntryBody::Content {
                    content_ref: body,
                    source_refs: sources,
                    origin_attempt_id: None,
                    protocol_group_id: None,
                },
            )],
        },
    )
    .expect("append fixture entry");
    b.transition(event, transition);
    id
}

fn fold_range(
    b: &mut Builder,
    after: EntryId,
    through: Option<EntryId>,
    body: ObjectRef,
) -> ScopeId {
    use verona_model::{
        fold::{Fold, fold},
        outcome::{Elided, Outcome, Projection, Rung},
        proposal::ProposalKind,
        revision::{Trigger, TriggerKind},
        scope::{ClosureDisposition, Declaration, Scope, ScopeDraft},
    };

    let (event, at) = b.next_ref();
    let id = b.ids.next_id();
    let attempt = b.ids.next_id();
    let projection = b.ids.next_id();
    let transition = fold(
        &b.state,
        Fold {
            expected_head: b.state.head_revision_id,
            revision_id: b.ids.next_id(),
            after,
            through,
            checkpoint: None,
            scope: Scope::new(ScopeDraft {
                id,
                goal_ref: body,
                goal_brief_ref: None,
                outcome_contract_ref: None,
                signal_hints: vec![],
                goal_authority: ActorRef::Harness,
                declared: Declaration::Retroactive,
                revises: None,
                template_ref: None,
                defined_by: at,
            }),
            attempt_id: attempt,
            disposition: ClosureDisposition::Completed,
            reason_ref: None,
            outcome: Outcome {
                id: b.ids.next_id(),
                attempt_id: attempt,
                narrative_ref: None,
                structured_ref: None,
                projections: vec![Projection {
                    id: projection,
                    rung: Rung::new("result"),
                    content_ref: Some(body),
                    selected_entries: vec![],
                    stated_facts: vec![],
                    elided: Elided::default(),
                    authored_by: ActorRef::Harness,
                    first_hand: true,
                    defined_by: at,
                }],
                exports: vec![],
                notes: vec![],
                source_refs: vec![],
                signal_id: None,
                contract_check: None,
                template_ref: None,
                defined_by: at,
            },
            projection_id: projection,
            result_entry_id: b.ids.next_id(),
            decision: b.accept(ProposalKind::Fold, None, at),
            trigger: Trigger {
                kind: TriggerKind::Manual,
                evidence: vec![],
            },
            cost: None,
            defined_by: at,
        },
        &super::NoGroups,
        &b.ids,
    )
    .expect("fold fixture");
    b.transition(event, transition);
    id
}

#[test]
fn a_fold_finds_only_covered_work_including_message_mirrors_prior_results_and_copies() {
    let dir = TempDir::new().expect("create temp dir");
    let store = open(&dir);
    let mut b = Builder::new();
    let text = |value: &str| put(&store, &MediaType::TEXT_UTF8, value.as_bytes());
    let result = Item::text(Role::User, "Folded measurements");
    let projection = put(
        &store,
        &MediaType::JSON,
        &serde_json::to_vec(&result).unwrap(),
    );
    let after = append_text(&mut b, text("entry before"), false);
    append_text(&mut b, text("entry sensor"), true);
    let through = append_text(&mut b, text("entry assay"), false);
    append_text(&mut b, text("entry tail"), false);
    let inner = fold_range(&mut b, after, Some(through), projection);
    let outer = fold_range(&mut b, after, None, projection);
    let projector = Projector::new();
    let mut head = Seq::ZERO;
    for event in &b.events {
        head = projector
            .append_events(&store, &b.session, head, std::slice::from_ref(event))
            .unwrap()
            .head;
    }
    for rebuild in [false, true] {
        if rebuild {
            projector.rebuild(&store, &b.session).unwrap();
        }
        let query = |term, scope| {
            store
                .search(&ArchiveQuery {
                    scope: Some(scope),
                    ..ArchiveQuery::new(term)
                })
                .unwrap()
        };
        for scope in [inner, outer] {
            assert_eq!(kinds(&query("sensor", scope)), ["message_received"]);
            assert_eq!(kinds(&query("assay", scope)), ["content"]);
            assert_eq!(query("before", scope).hits, Vec::new());
            assert_eq!(query("user", scope).hits, Vec::new());
            assert_eq!(query("content", scope).hits, Vec::new());
        }
        assert_eq!(query("tail", inner).hits, Vec::new());
        assert_eq!(kinds(&query("tail", outer)), ["content"]);
        let folded = query("measurements", outer);
        assert_eq!(kinds(&folded), ["outcome", "outcome"]);
        assert!(
            folded
                .hits
                .iter()
                .all(|hit| hit.snippet == "Folded measurements")
        );
    }
}

#[test]
fn failed_archive_insert_rolls_back_the_journal_and_all_projections() {
    let dir = TempDir::new().expect("create temp dir");
    let store = open(&dir);
    let mut b = Builder::new();
    let projector = Projector::new();
    projector
        .append_events(&store, &b.session, Seq::ZERO, &b.events)
        .unwrap();
    let original = b.head();
    let count = b.events.len();
    let body = put(&store, &MediaType::TEXT_UTF8, b"rollback marker");
    note(&mut b, body, None);
    let conn = rusqlite::Connection::open(store.session_path(&b.session)).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER refuse_test_record BEFORE INSERT ON archive_records
        BEGIN SELECT RAISE(ABORT,'injected archive failure'); END",
    )
    .unwrap();
    assert!(
        projector
            .append_events(&store, &b.session, original, &b.events[count..])
            .is_err()
    );
    assert_eq!(store.head(&b.session).unwrap(), original);
    assert_eq!(
        store.search(&ArchiveQuery::new("rollback")).unwrap().hits,
        Vec::new()
    );
    conn.execute_batch("DROP TRIGGER refuse_test_record")
        .unwrap();
    projector
        .append_events(&store, &b.session, original, &b.events[count..])
        .unwrap();
    assert_eq!(
        kinds(&store.search(&ArchiveQuery::new("rollback")).unwrap()),
        ["note"]
    );
}

#[test]
fn a_stored_record_kind_that_does_not_parse_fails_the_search() {
    use crate::search::SearchError;
    let dir = TempDir::new().expect("create temp dir");
    let store = open(&dir);
    let mut b = Builder::new();
    note(&mut b, put(&store, &MediaType::TEXT_UTF8, b"granite"), None);
    store
        .append_events(&b.session, Seq::ZERO, &b.events)
        .unwrap();
    assert_eq!(
        kinds(&store.search(&ArchiveQuery::new("granite")).unwrap()),
        ["note"]
    );
    let conn = rusqlite::Connection::open(store.session_path(&b.session)).unwrap();
    conn.execute("UPDATE archive_records SET kind = 'notes'", [])
        .unwrap();
    let err = store
        .search(&ArchiveQuery::new("granite"))
        .expect_err("an unknown stored kind");
    let SearchError::Sqlite(sqlite) = &err else {
        panic!("{err:?}");
    };
    assert!(
        matches!(
            sqlite.get_ref(),
            rusqlite::Error::FromSqlConversionFailure(3, _, source)
                if source.to_string() == "unknown archive record kind \"notes\""
        ),
        "{err:?}"
    );
    assert_eq!(
        ErrorChain::new(&err).to_string(),
        "Conversion error from type Text at index: 3, unknown archive record kind \"notes\""
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]
    #[test]
    fn incremental_index_and_clean_rebuild_agree_on_generated_notes(words in prop::collection::vec(0u8..5,1..15),
        chunk in 1usize..6, limit in 1usize..12){
        let dir=TempDir::new().expect("create temp dir");let store=open(&dir);let mut b=Builder::new();
        for &n in &words{
            let text=format!("sample tag{n}");note(&mut b,put(&store,&MediaType::TEXT_UTF8,text.as_bytes()),None);
        }
        let p=Projector::new();let mut head=Seq::ZERO;
        for rows in b.events.chunks(chunk){head=p.append_events(&store,&b.session,head,rows).unwrap().head;}
        let q=ArchiveQuery{limit,..ArchiveQuery::new("sample")};let incremental=store.search(&q).unwrap();
        p.rebuild(&store,&b.session).unwrap();
        prop_assert_eq!(incremental.hits.len(),words.len().min(limit));
        prop_assert_eq!(store.search(&q).unwrap(),incremental);
        let operators=store.search(&ArchiveQuery::new(r#"" OR tag1*"#)).unwrap();
        prop_assert!(operators.hits.is_empty());
    }
}

#[test]
fn archived_pages_check_project_session_and_record_identity_and_preserve_unicode() {
    use crate::search::SearchError;
    let dir = TempDir::new().expect("create temp dir");
    let store = open(&dir);
    let mut first = Builder::new();
    let mut second = Builder::with_ids(SequentialIdGen::starting_at(12345));
    let body = format!("quartz {}雪\0μ", "a".repeat(8184));
    let text = put(&store, &MediaType::TEXT_UTF8, body.as_bytes());
    for (builder, project) in [(&mut first, "one"), (&mut second, "two")] {
        assign(builder, project);
        note(builder, text, None);
        store
            .append_events(&builder.session, Seq::ZERO, &builder.events)
            .unwrap();
    }
    let found = store
        .search(&ArchiveQuery {
            session: Some(first.session),
            ..ArchiveQuery::new("quartz")
        })
        .unwrap();
    assert_eq!(found.hits.len(), 1);
    let handle = found.hits[0].handle();
    for (project, session) in [
        ("two", first.session),
        ("one", second.session),
        ("two", second.session),
    ] {
        assert_eq!(
            store
                .archive_page(&project.into(), session, &handle, 0)
                .unwrap(),
            None
        );
    }
    for forged in [
        crate::search::ArchiveHandle {
            kind: ArchiveRecordKind::Outcome,
            ..handle.clone()
        },
        crate::search::ArchiveHandle {
            event: second.state.notes.values().next().unwrap().defined_by,
            ..handle.clone()
        },
        crate::search::ArchiveHandle {
            record_id: second.state.notes.values().next().unwrap().id.to_string(),
            ..handle.clone()
        },
    ] {
        assert_eq!(
            store
                .archive_page(&"one".into(), first.session, &forged, 0)
                .unwrap(),
            None
        );
    }
    let page = store
        .archive_page(&"one".into(), first.session, &handle, 0)
        .unwrap()
        .unwrap();
    let next = page.next_offset.unwrap();
    assert_eq!(next, page.text.len() as u64);
    let tail = store
        .archive_page(&"one".into(), first.session, &handle, next)
        .unwrap()
        .unwrap();
    assert_eq!(tail.text, "雪\0μ");
    assert_eq!(tail.next_offset, None);
    assert_eq!(page.text + &tail.text, body);
    for offset in [next + 1, body.len() as u64 + 1, u64::MAX] {
        assert!(matches!(
            store.archive_page(&"one".into(), first.session, &handle, offset),
            Err(SearchError::InvalidOffset)
        ));
    }
    let eof = store
        .archive_page(&"one".into(), first.session, &handle, body.len() as u64)
        .unwrap()
        .unwrap();
    assert!(eof.text.is_empty() && eof.next_offset.is_none());
}

#[test]
fn partial_archive_records_can_be_loaded_after_their_objects_arrive() {
    use crate::search::{ArchiveHandle, SearchError};
    let dir = TempDir::new().expect("create temp dir");
    let store = open(&dir);
    let mut b = Builder::new();
    assign(&mut b, "restoring");
    let bytes = b"missing in the first snapshot";
    let id = note(&mut b, ObjectRef::of(bytes), None);
    let handle = ArchiveHandle {
        event: b.state.notes[&id].defined_by,
        kind: ArchiveRecordKind::Note,
        record_id: id.to_string(),
    };
    store
        .append_events(&b.session, Seq::ZERO, &b.events)
        .unwrap();
    assert!(matches!(
        store.archive_page(&"restoring".into(), b.session, &handle, 0),
        Err(SearchError::Incomplete)
    ));
    put(&store, &MediaType::TEXT_UTF8, bytes);
    let page = store
        .archive_page(&"restoring".into(), b.session, &handle, 0)
        .unwrap()
        .unwrap();
    assert_eq!(page.text.as_bytes(), bytes);
    assert_eq!(page.next_offset, None);
}
