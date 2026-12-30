//! Journal, cold replay and failure paths using disposable project roots (#262).

mod hidden;
mod notice;
mod race;

use std::{
    collections::BTreeMap,
    error::Error,
    fs, io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use serde_json::Value;
use tempfile::{TempDir, tempdir};
use verona_checkpoint::snapshot::{GitCheckpoints, Snapshot};
use verona_content::item::{Item, Role};
use verona_model::{
    control::ApprovalMode,
    entry::EntryBody,
    id::{EntryId, PolicyId, Seq},
    operation::OperationState,
    proposal::{Decision, Proposal, ProposalKind, ProposalSurface, Verdict},
    refs::{EntryRef, SourceRef},
    revision::{Trigger, TriggerKind},
    transition::{Append, LifecycleDecision, NewEntry, append},
};
use verona_permissions::provenance::Observations;
use verona_store::{
    catalog::ModelIndexer,
    journal::Journal,
    layout::ProjectStore,
    objects::{
        FsObjectStore, MemoryObjectStore, Object, ObjectError, ObjectMeta, ObjectStore, PutOutcome,
    },
};
use verona_types::Blake3Digest;

use super::*;
use crate::{
    controls::read_object,
    prepare::{RequestPreamble, selected_observations},
    session::SessionEnv,
};

struct Project {
    dir: TempDir,
    root: PathBuf,
}

impl Project {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        let root = dir.path().join("workspace");
        fs::create_dir(&root).unwrap();
        fs::create_dir(dir.path().join("files")).unwrap();
        Self { dir, root }
    }

    fn open(&self, name: &str) -> Arc<ProjectStore> {
        Arc::new(ProjectStore::open(self.dir.path().join(name), Arc::new(ModelIndexer)).unwrap())
    }

    fn env(&self) -> SessionEnv {
        let db = self.open("journal");
        SessionEnv::new(
            Arc::<ProjectStore>::clone(&db),
            Arc::<FsObjectStore>::clone(db.objects()),
        )
    }

    fn start(&self) -> Session {
        let mut s = Session::create(self.env()).unwrap();
        s.start_epoch(&RequestPreamble::default()).unwrap();
        s.receive_user_message(&Item::text(Role::User, "Draw a circle."))
            .unwrap();
        s
    }

    fn files(&self) -> Checkpoints<GitCheckpoints> {
        let backend = GitCheckpoints::open(&self.root, &self.dir.path().join("files")).unwrap();
        let visibility = PathVisibility::default();
        Checkpoints::new(backend.with_untracked_limit(16), visibility)
    }
}

fn work(s: &mut Session) -> EntryId {
    let event = s.next_id();
    let entry = s.next_id();
    let tx = append(
        s.state(),
        Append {
            expected_head: s.state().head_revision_id,
            revision_id: s.next_id(),
            defined_by: s.event_ref(event),
            added: vec![NewEntry::new(
                entry,
                EntryBody::Content {
                    content_ref: s
                        .put_json(&Item::text(Role::Assistant, "Discard this draft."))
                        .unwrap(),
                    source_refs: vec![],
                    origin_attempt_id: None,
                    protocol_group_id: None,
                },
            )],
        },
    )
    .unwrap();
    s.commit(vec![EventDraft::new(
        event,
        ActorRef::Harness,
        Payload::ContextTransitionCommitted(Box::new(tx)),
    )])
    .unwrap();
    entry
}

fn command(s: &Session, cut: &WorkspaceCheckpoint) -> Rewind {
    let at = s.event_ref(s.next_id());
    let proposal = Proposal {
        id: s.next_id(),
        kind: ProposalKind::Rewind,
        proposed_by: ActorRef::Harness,
        surface: ProposalSurface::Host,
        attempt_id: None,
        body_ref: s
            .put_json(&json!({"checkpoint":cut.checkpoint.id}))
            .unwrap(),
        informed_by: None,
        defined_by: at,
    };
    let verdict = Verdict {
        proposal_id: proposal.id,
        mode: ApprovalMode::AcceptAll,
        decided_by: ActorRef::Harness,
        policy_id: PolicyId::new("fixture.rewind", 1).unwrap(),
        decision: Decision::Accept,
        reason_ref: None,
        defined_by: at,
    };
    Rewind {
        expected_head: s.state().head_revision_id,
        revision_id: s.next_id(),
        after: cut.checkpoint.after,
        checkpoint: Some(cut.checkpoint.id),
        lessons: vec![],
        operations: BTreeMap::new(),
        decision: LifecycleDecision::Embedded {
            proposal: Box::new(proposal),
            verdict: Box::new(verdict),
        },
        trigger: Trigger {
            kind: TriggerKind::Manual,
            evidence: vec![],
        },
        cost: None,
        defined_by: at,
    }
}

fn notice(s: &Session) -> String {
    let entry = s.state().context.head().unwrap().head().unwrap();
    let EntryBody::Content { content_ref, .. } = &entry.body else {
        panic!("missing notice")
    };
    let item: Item = read_object(s, *content_ref).unwrap();
    serde_json::to_string(&item).unwrap()
}

#[test]
fn a_rewind_keeps_edits_and_an_explicit_restore_preserves_the_rewound_context() {
    let project = Project::new();
    let file = project.root.join("drawing");
    let skipped = project.root.join("large");
    fs::write(&file, "circle").unwrap();
    fs::write(&skipped, "larger than sixteen bytes").unwrap();
    let mut session = project.start();
    let id = session.id();
    let mut host = project.files();
    let saved = host
        .checkpoint(&mut session, Some("Before edits".into()))
        .unwrap();
    let before = saved.workspace_ref.as_ref().unwrap();
    assert!(before.skipped_ref.is_some());
    let removed = work(&mut session);
    fs::write(&file, "square").unwrap();
    fs::write(&skipped, "later").unwrap();
    drop((session, host));

    let mut session = Session::open(project.env(), id).unwrap();
    assert_eq!(session.state().workspace.checkpoints().next(), Some(&saved));
    assert_eq!(
        session.state().workspace.checkpoint(saved.checkpoint.id),
        Some(&saved)
    );
    let mut host = project.files();
    let rewind = command(&session, &saved);
    let revision = host.rewind(&mut session, rewind).unwrap();
    assert_eq!(session.state().head_revision_id, Some(revision));
    let live = session.state().context.head().unwrap();
    assert!(!live.contains(removed));
    assert_eq!(fs::read(&file).unwrap(), b"square");
    let text = notice(&session);
    assert!(text.contains("drawing") && text.contains("large") && text.contains("not covered"));
    let source = SourceRef::Entry {
        entry: EntryRef {
            session_id: id,
            entry_id: live.head().unwrap().id(),
        },
    };
    assert_eq!(
        selected_observations(&session, &[source], Some(Observations::Absent)),
        Observations::Present
    );
    let context = session.state().context.clone();
    let at = session.head();
    let operation = host.restore(&mut session, saved.checkpoint.id).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"circle");
    assert_eq!(fs::read(&skipped).unwrap(), b"later");
    assert_eq!(session.state().context, context);
    assert_eq!(session.state().head_revision_id, Some(revision));
    let events = session.env().journal.read_events(&id, at).unwrap();
    assert_eq!(
        events.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
        [
            "operation.requested",
            "operation.started",
            "operation.completed"
        ]
    );
    let record = session.state().operations.get(operation).unwrap();
    assert_eq!(record.state, OperationState::Completed);
    let request: Value = read_object(&session, record.request_ref).unwrap();
    assert_eq!(request["kind"], "workspace.restore");
    assert_eq!(request["workspace_ref"], json!(before.id));
    let result: Value = read_object(&session, record.result_ref.unwrap()).unwrap();
    assert_eq!(result["restored"], true);
    let state = session.state().clone();
    drop((session, host));
    fs::write(&file, "triangle").unwrap();
    let replayed = Session::open(project.env(), id).unwrap();
    assert_eq!(replayed.state(), &state);
    assert_eq!(notice(&replayed), text);
    assert_eq!(fs::read(&file).unwrap(), b"triangle");
}

#[test]
fn missing_capture_preserves_the_cut_and_records_a_failed_restore() {
    use crate::diagnostics::tests::{ALL_EVENTS, observe};
    let project = Project::new();
    let file = project.root.join("drawing");
    fs::write(&file, "circle").unwrap();
    let rules = project.root.join(".veronaignore");
    fs::create_dir(&rules).unwrap();
    let mut host = project.files();
    let mut s = project.start();
    let check = observe(ALL_EVENTS, "verona_core::checkpoints", "WARN");
    let head = s.head();
    let cut = host.checkpoint(&mut s, None).unwrap();
    assert!(cut.workspace_ref.is_none());
    let events = s.env().journal.read_events(&s.id(), head).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind.as_str(), "workspace.ref_recorded");
    assert_eq!(events[0].data, json!({"checkpoint": cut.checkpoint}));
    work(&mut s);
    fs::remove_dir(rules).unwrap();
    fs::write(&file, "edited").unwrap();
    let rewind = command(&s, &cut);
    host.rewind(&mut s, rewind).unwrap();
    assert!(notice(&s).contains("drift is unknown"));
    let context = s.state().context.clone();
    let Err(error) = host.restore(&mut s, cut.checkpoint.id) else {
        panic!("missing capture must fail");
    };
    let CheckpointsError::CaptureUnavailable { operation } = error else {
        panic!("expected a missing capture: {error}");
    };
    let reopened = Session::open(project.env(), s.id()).unwrap();
    let record = reopened.state().operations.get(operation).unwrap();
    assert_eq!(record.state, OperationState::Failed);
    let result: Value = read_object(&reopened, record.result_ref.unwrap()).unwrap();
    assert_eq!(result["restored"], false);
    assert_eq!(result["failure"], "capture_unavailable");
    assert_eq!(reopened.state().context, context);
    assert_eq!(fs::read(&file).unwrap(), b"edited");
    check(
        &[json!({
            "message": "workspace capture failed; recording no workspace reference",
            "operation": "capture",
            "failure": "Snapshot",
        })],
        &[".veronaignore", "expected a regular", "circle", "edited"],
    );
}

/// A backend that captures a tree and then fails, with the errors it is given.
struct Failing {
    capture: fn() -> Result<Snapshot, CheckpointError>,
    compare: fn() -> Result<Vec<CheckpointPath>, CheckpointError>,
    restore: fn() -> Result<(), CheckpointError>,
}

impl Failing {
    fn host(self) -> Checkpoints<Self> {
        Checkpoints::new(self, PathVisibility::default())
    }
}

impl CheckpointStore for Failing {
    fn root(&self) -> &Path {
        Path::new("/")
    }

    fn snapshot(&self) -> Result<Snapshot, CheckpointError> {
        (self.capture)()
    }

    fn changed_paths(
        &self,
        _: &Snapshot,
        _: &Snapshot,
    ) -> Result<Vec<CheckpointPath>, CheckpointError> {
        (self.compare)()
    }

    fn restore(&self, _: &Snapshot) -> Result<(), CheckpointError> {
        (self.restore)()
    }
}

/// A snapshot with the number `tree` as the id of its tree.
fn snapshot(tree: usize) -> Snapshot {
    Snapshot {
        tree: format!("{tree:040x}").parse().unwrap(),
        skipped: vec![],
        exclusions: "0".repeat(40).parse().unwrap(),
    }
}

#[test]
fn a_failed_restore_keeps_the_backend_error_and_journals_only_a_code() {
    let project = Project::new();
    let mut s = project.start();
    let mut host = Failing {
        capture: || Ok(snapshot(0)),
        compare: || Ok(Vec::new()),
        restore: || {
            Err(CheckpointError::Inspect {
                path: "/private/drawing".into(),
                source: io::Error::other("device not ready"),
            })
        },
    }
    .host();
    let cut = host.checkpoint(&mut s, None).unwrap();
    let error = host.restore(&mut s, cut.checkpoint.id).unwrap_err();
    let CheckpointsError::Restore { operation, .. } = error else {
        panic!("expected a failed restore: {error}");
    };
    let cause = error.source().and_then(|cause| cause.downcast_ref());
    assert!(
        matches!(
            cause,
            Some(EvidenceError::Files(CheckpointError::Inspect { .. }))
        ),
        "{cause:?}"
    );
    assert_eq!(
        ErrorChain::new(&error).to_string(),
        format!("file restore {operation} failed: inspecting /private/drawing: device not ready")
    );
    let record = s.state().operations.get(operation).unwrap();
    assert_eq!(record.state, OperationState::Failed);
    let result: Value = read_object(&s, record.result_ref.unwrap()).unwrap();
    assert_eq!(
        result,
        json!({
            "kind": "workspace.restore",
            "checkpoint": cut.checkpoint.id,
            "restored": false,
            "failure": "restore_failed",
        })
    );
}

#[test]
fn a_failed_capture_logs_its_kind_and_never_its_text() {
    use crate::diagnostics::tests::{ALL_EVENTS, observe};
    type Capture = fn() -> Result<Snapshot, CheckpointError>;
    let cases: [(Capture, &str); 4] = [
        (
            || Err(io::Error::new(io::ErrorKind::PermissionDenied, "private").into()),
            "Io(permission denied)",
        ),
        (
            || {
                Err(CheckpointError::Inspect {
                    path: "/private/drawing".into(),
                    source: io::Error::new(io::ErrorKind::PermissionDenied, "private"),
                })
            },
            "Io(permission denied)",
        ),
        (
            || Err(CheckpointPath::new("../private").unwrap_err().into()),
            "Snapshot",
        ),
        (
            || Err(CheckpointError::Backend("private".into())),
            "Snapshot",
        ),
    ];
    for (capture, failure) in cases {
        let project = Project::new();
        let mut s = project.start();
        let mut host = Failing {
            capture,
            compare: || Ok(Vec::new()),
            restore: || Ok(()),
        }
        .host();
        let check = observe(ALL_EVENTS, "verona_core::checkpoints", "WARN");
        let cut = host.checkpoint(&mut s, None).unwrap();
        assert!(cut.workspace_ref.is_none());
        check(
            &[json!({
                "message": "workspace capture failed; recording no workspace reference",
                "operation": "capture",
                "failure": failure,
            })],
            &["private", "drawing"],
        );
    }
}

/// The notice says only that the paths are unavailable, so the log has the kind
/// of the failure (#791).
#[test]
fn a_failed_comparison_logs_its_kind_and_leaves_the_paths_out_of_the_notice() {
    use crate::diagnostics::tests::{ALL_EVENTS, observe};
    let project = Project::new();
    let mut s = project.start();
    let mut host = Failing {
        capture: || {
            static TREES: AtomicUsize = AtomicUsize::new(1);
            Ok(snapshot(TREES.fetch_add(1, Ordering::Relaxed)))
        },
        compare: || {
            Err(CheckpointError::Inspect {
                path: "/private/drawing".into(),
                source: io::Error::from(io::ErrorKind::PermissionDenied),
            })
        },
        restore: || Ok(()),
    }
    .host();
    let cut = host.checkpoint(&mut s, None).unwrap();
    work(&mut s);
    host.files_may_have_changed();
    let check = observe(ALL_EVENTS, "verona_core::checkpoints", "WARN");
    let rewind = command(&s, &cut);
    host.rewind(&mut s, rewind).unwrap();
    let notice = notice(&s);
    assert!(
        notice.contains("The changed paths are unavailable."),
        "{notice}"
    );
    assert!(!notice.contains("private"), "{notice}");
    check(
        &[json!({
            "message": "workspace paths unavailable; leaving them out of the rewind notice",
            "operation": "compare",
            "failure": "Io(permission denied)",
        })],
        &["private", "drawing"],
    );
}

#[test]
fn an_evidence_failure_is_logged_apart_from_a_backend_failure() {
    let storing = EvidenceError::Store(io::Error::other("private").into());
    assert!(matches!(
        EvidenceFailure::from(&storing),
        EvidenceFailure::ObjectStore
    ));
    let encoding = EvidenceError::Encoding(serde_json::from_str::<Value>("{").unwrap_err());
    assert!(matches!(
        EvidenceFailure::from(&encoding),
        EvidenceFailure::Encoding
    ));
}

#[test]
fn a_restore_without_its_descriptor_reports_the_missing_object() {
    let project = Project::new();
    let mut host = project.files();
    let mut s = project.start();
    let file = project.root.join("drawing");
    fs::write(&file, "before").unwrap();
    let cut = host.checkpoint(&mut s, None).unwrap();
    fs::write(&file, "after").unwrap();
    let env = SessionEnv::new(project.open("journal"), Arc::new(MemoryObjectStore::new()));
    let mut emptied = Session::open(env, s.id()).unwrap();
    let error = host.restore(&mut emptied, cut.checkpoint.id).unwrap_err();
    assert!(
        matches!(
            &error,
            CheckpointsError::Restore {
                source: EvidenceError::Read(ObjectError::NotFound(_)),
                ..
            }
        ),
        "{error:?}"
    );
    assert_eq!(fs::read(&file).unwrap(), b"after");
}

/// An empty store that cannot take a restore's outcome.
#[derive(Default)]
struct Full(MemoryObjectStore);

impl ObjectStore for Full {
    fn put(&self, media_type: &MediaType, bytes: &[u8]) -> Result<PutOutcome, ObjectError> {
        if String::from_utf8_lossy(bytes).contains("\"restored\"") {
            return Err(io::Error::from(io::ErrorKind::StorageFull).into());
        }
        self.0.put(media_type, bytes)
    }

    fn get(&self, digest: &Blake3Digest) -> Result<Object, ObjectError> {
        self.0.get(digest)
    }

    fn meta(&self, digest: &Blake3Digest) -> Result<ObjectMeta, ObjectError> {
        self.0.meta(digest)
    }

    fn exists(&self, digest: &Blake3Digest) -> Result<bool, ObjectError> {
        self.0.exists(digest)
    }
}

#[test]
fn an_outcome_that_cannot_be_recorded_keeps_why_the_restore_failed() {
    let project = Project::new();
    let mut host = project.files();
    let mut s = project.start();
    fs::write(project.root.join("drawing"), "before").unwrap();
    let cut = host.checkpoint(&mut s, None).unwrap();
    let env = SessionEnv::new(project.open("journal"), Arc::new(Full::default()));
    let mut emptied = Session::open(env, s.id()).unwrap();
    let error = host.restore(&mut emptied, cut.checkpoint.id).unwrap_err();
    let CheckpointsError::Unsettled {
        operation,
        restore: Some(restore),
        source: SessionError::Store(_),
    } = &error
    else {
        panic!("{error:?}");
    };
    assert!(matches!(
        &**restore,
        CheckpointsError::Restore {
            source: EvidenceError::Read(ObjectError::NotFound(_)),
            ..
        }
    ));
    assert_eq!(
        ErrorChain::new(&error).to_string(),
        format!(
            "could not record the outcome of file restore {operation} ({}): {}",
            ErrorChain::new(restore),
            ErrorChain::new(error.source().unwrap())
        )
    );
}

#[test]
fn a_stale_writer_cannot_begin_a_restore_or_publish_half_a_rewind() {
    let project = Project::new();
    let mut host = project.files();
    let mut s = project.start();
    let file = project.root.join("drawing");
    fs::write(&file, "before").unwrap();
    let cut = host.checkpoint(&mut s, None).unwrap();
    work(&mut s);
    let mut writer = Session::open(project.env(), s.id()).unwrap();
    work(&mut writer);
    fs::write(&file, "after").unwrap();
    host.files_may_have_changed();
    let rewind = command(&s, &cut);
    assert!(matches!(
        host.rewind(&mut s, rewind),
        Err(CheckpointsError::Session(SessionError::HeadMoved { .. }))
    ));
    assert!(matches!(
        host.restore(&mut s, cut.checkpoint.id),
        Err(CheckpointsError::Session(SessionError::HeadMoved { .. }))
    ));
    assert_eq!(fs::read(&file).unwrap(), b"after");
    assert_eq!(
        Session::open(project.env(), s.id()).unwrap().state(),
        writer.state()
    );
    s.catch_up().unwrap();
    let mut rejected = command(&s, &cut);
    rejected.after = None;
    assert!(host.rewind(&mut s, rejected).is_err());
    assert_eq!(s.head(), writer.head());
    let retry = command(&s, &cut);
    host.rewind(&mut s, retry).unwrap();
    assert!(notice(&s).contains("drawing"));
    assert_eq!(fs::read(&file).unwrap(), b"after");
}

#[test]
fn unchanged_boundaries_reuse_references_but_running_operations_and_external_edits_invalidate() {
    let project = Project::new();
    let mut host = project.files();
    let mut s = project.start();
    let file = project.root.join("drawing");
    fs::write(&file, "before").unwrap();
    let observe = |host: &mut Checkpoints<GitCheckpoints>, s: &mut Session| {
        host.checkpoint(s, None).unwrap().workspace_ref.unwrap()
    };
    let original = observe(&mut host, &mut s);
    work(&mut s);
    assert_eq!(observe(&mut host, &mut s), original);
    let operation_id = s.next_id();
    let operation = OperationRecord::requested(
        operation_id,
        s.id(),
        None,
        None,
        s.put_json(&json!({"kind":"fixture"})).unwrap(),
    );
    s.commit(vec![
        EventDraft::new(
            s.next_id(),
            ActorRef::Harness,
            Payload::OperationRequested(operation),
        ),
        EventDraft::new(
            s.next_id(),
            ActorRef::Harness,
            Payload::OperationStarted(OperationStarted { operation_id }),
        ),
    ])
    .unwrap();
    let running = observe(&mut host, &mut s);
    assert_ne!(running.id, original.id);
    assert_eq!(running.reference, original.reference);
    fs::write(&file, "draft").unwrap();
    let draft = observe(&mut host, &mut s);
    assert_ne!(draft.reference, running.reference);
    fs::write(&file, "finished").unwrap();
    s.commit(vec![EventDraft::new(
        s.next_id(),
        ActorRef::Harness,
        Payload::OperationFailed(OperationSettled {
            operation_id,
            result_ref: None,
        }),
    )])
    .unwrap();
    let settled = observe(&mut host, &mut s);
    assert_ne!(settled.reference, draft.reference);
    assert_eq!(observe(&mut host, &mut s), settled);
    host.files_may_have_changed();
    let refreshed = observe(&mut host, &mut s);
    assert_ne!(refreshed.id, settled.id);
    assert_eq!(refreshed.reference, settled.reference);
}

#[test]
fn bundle_replays_evidence_without_exporting_the_private_tree() {
    let project = Project::new();
    let mut s = project.start();
    let mut host = project.files();
    let file = project.root.join("drawing");
    fs::write(&file, "private bytes").unwrap();
    fs::write(project.root.join("large"), "omitted file content").unwrap();
    let cut = host.checkpoint(&mut s, None).unwrap();
    let reference = cut.workspace_ref.as_ref().unwrap();
    let descriptor = s.state().workspace.snapshot(reference).unwrap();
    let id = s.id();
    let db = project.open("journal");
    let events = db.read_events(&id, Seq::ZERO).unwrap();
    assert_eq!(
        events.last().unwrap().kind.as_str(),
        "workspace.ref_recorded"
    );
    let mut bundle = Vec::new();
    db.export_session(id, &mut bundle).unwrap();
    let imported = project.open("copy");
    let state = imported.import_session(bundle.as_slice()).unwrap();
    assert_eq!(s.state(), &state);
    let env = SessionEnv::new(
        Arc::<ProjectStore>::clone(&imported),
        Arc::<FsObjectStore>::clone(imported.objects()),
    );
    let mut replayed = Session::open(env, id).unwrap();
    let _: Snapshot = read_object(&replayed, descriptor).unwrap();
    let skipped: Vec<String> = read_object(&replayed, reference.skipped_ref.unwrap()).unwrap();
    assert_eq!(skipped, ["large"]);
    fs::write(&file, "later").unwrap();
    let other = tempdir().unwrap();
    let mut empty = Checkpoints::new(
        GitCheckpoints::open(&project.root, other.path()).unwrap(),
        PathVisibility::default(),
    );
    assert!(matches!(
        empty.restore(&mut replayed, cut.checkpoint.id),
        Err(CheckpointsError::Restore { .. })
    ));
    assert_eq!(fs::read(&file).unwrap(), b"later");
    host.restore(&mut replayed, cut.checkpoint.id).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"private bytes");
}
