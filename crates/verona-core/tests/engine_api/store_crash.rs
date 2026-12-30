//! A crash around a write leaves a store that recovers every accepted event,
//! with its objects and projections (#536).
//!
//! A real [`Session`] writes to a real [`ProjectStore`]. The wrappers below
//! copy the project directory at each [`Cut`] and let the writer go on, so
//! each copy is what a process killed at that instant leaves behind.
//! [`check`] recovers a copy twice.
//!
//! # What is injected
//!
//! - A stop before and after an object is stored, inside an append's
//!   transaction with its pages already in the write-ahead log, and between
//!   the session's commit and the catalog's.
//! - The same two stops around a commit while a restart catches the
//!   projections up.
//! - A store, projector and session opened afresh between two writes.
//! - A `COMMIT` that fails.
//! - One real process, killed inside a tool, by
//!   `killed_tool_writer_recovers_its_partial_round_without_repeating_any_effect`.
//!
//! # What stays untested
//!
//! - Power loss, `fsync` and directory syncs. A copy holds everything the
//!   writer wrote, synced or not, so removing every sync would not fail here.
//! - Torn or reordered writes, bit rot, a full disk and SQLite's own I/O
//!   errors.
//! - A stop during `COMMIT`, or inside `FsObjectStore::put`. The store's
//!   `interrupted_large_write_can_be_reopened_and_retried` covers the second.
//! - A stop while a bundle is imported. The CLI's
//!   `commands_pass_over_a_session_whose_creation_was_killed` covers a stop
//!   while a session's file is created and migrated.
//! - Two writers at once, and the writer lease.
//! - The order in which the engine's other publishers store an object and
//!   commit its reference. The killed process shows only that the objects of
//!   its committed events exist.
//! - What the engine does with an operation it finds running. Here it stays
//!   running. The killed-process test and the recovery tests show that the
//!   engine records it as unknown.

use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use proptest::prelude::*;
use tempfile::TempDir;
use verona_content::item::{Item, Role};
use verona_core::session::{EventDraft, Session, SessionEnv, SessionError};
use verona_model::{
    apply::Payload,
    id::{ObjectRef, OperationId, SequentialIdGen},
    operation::{OperationRecord, OperationStarted, OperationState},
    refs::ActorRef,
    state::SessionState,
};
use verona_store::{
    catalog::CatalogIndexer,
    journal::{
        Appended, Journal, JournalError, NewEvent, SqliteJournal, StoredEvent, WithinAppend,
    },
    layout::{catalog_file, objects_dir, session_file},
    objects::{FsObjectStore, Object, ObjectError, ObjectMeta, ObjectStore, PutOutcome},
    projections::{ProjectionError, Projections, Projector, open_read_only},
    schema::StoreOptions,
    sessions::SessionStart,
};
use verona_testkit::simulation::JournalCheck;
use verona_types::{
    Blake3Digest, MediaType,
    time::{Clock, ManualClock},
};

use super::*;

/// Where a copy is taken, in the order one write passes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cut {
    BeforeObject,
    AfterObject,
    BeforeCommit,
    AfterCommit,
}

/// A project directory, and the copies taken of it while something runs.
struct Images {
    project: TempDir,
    taken: Mutex<Option<Vec<(Cut, TempDir)>>>,
}

impl Images {
    fn of(project: TempDir) -> Arc<Self> {
        Arc::new(Self {
            project,
            taken: Mutex::default(),
        })
    }

    /// Runs `act` and returns the copies taken meanwhile.
    fn during(&self, act: impl FnOnce()) -> Vec<(Cut, TempDir)> {
        *self.taken.lock().unwrap() = Some(Vec::new());
        act();
        self.taken.lock().unwrap().take().unwrap()
    }

    fn cut(&self, cut: Cut) {
        if let Some(taken) = &mut *self.taken.lock().unwrap() {
            // The catalog's indexer runs once per event of a commit.
            if cut != Cut::AfterCommit || taken.last().is_none_or(|(last, _)| *last != cut) {
                taken.push((cut, copy_of(self.project.path())));
            }
        }
    }
}

/// Copies a project directory whose writer is waiting or gone. Closing a
/// database file here drops this process's locks on it, so no other process
/// may have the store open.
fn copy_of(project: &Path) -> TempDir {
    let copy = tempfile::tempdir().unwrap();
    for file in files(project) {
        // SQLite rebuilds the `-shm` index from the write-ahead log.
        if !file.to_string_lossy().ends_with("-shm") {
            let to = copy.path().join(file.strip_prefix(project).unwrap());
            fs::create_dir_all(to.parent().unwrap()).unwrap();
            fs::copy(file, to).unwrap();
        }
    }
    copy
}

/// The project's object store and journal, with a cut around each write.
struct Tap {
    store: Arc<ProjectStore>,
    images: Arc<Images>,
    /// The last object stored, and the last batch offered for an append.
    last: Mutex<(Option<ObjectRef>, Vec<NewEvent>)>,
    /// Makes the next `COMMIT` fail.
    fail_commit: AtomicBool,
}

impl Tap {
    fn open(images: Arc<Images>, ids: Arc<dyn IdGen + Send + Sync>, clock: Arc<dyn Clock>) -> Self {
        let cuts = Arc::clone(&images);
        // The store indexes an append after its session has committed, inside
        // the catalog's own transaction.
        let indexer = move |event: &StoredEvent| {
            cuts.cut(Cut::AfterCommit);
            ModelIndexer.facts(event)
        };
        let store = ProjectStore::open(images.project.path(), Arc::new(indexer)).unwrap();
        Self {
            store: Arc::new(store.with_ids(ids).with_clock(clock)),
            images,
            last: Mutex::default(),
            fail_commit: AtomicBool::new(false),
        }
    }
}

impl ObjectStore for Tap {
    fn put(&self, media_type: &MediaType, bytes: &[u8]) -> Result<PutOutcome, ObjectError> {
        self.images.cut(Cut::BeforeObject);
        let outcome = self.store.objects().put(media_type, bytes)?;
        self.images.cut(Cut::AfterObject);
        update(&self.last, |last| last.0 = Some(outcome.meta.object_ref()));
        Ok(outcome)
    }

    fn get(&self, digest: &Blake3Digest) -> Result<Object, ObjectError> {
        self.store.objects().get(digest)
    }

    fn meta(&self, digest: &Blake3Digest) -> Result<ObjectMeta, ObjectError> {
        self.store.objects().meta(digest)
    }

    fn exists(&self, digest: &Blake3Digest) -> Result<bool, ObjectError> {
        self.store.objects().exists(digest)
    }
}

impl Journal for Tap {
    fn archive_objects(&self) -> Option<&dyn ObjectStore> {
        self.store.archive_objects()
    }

    fn head(&self, session: &SessionId) -> Result<Seq, JournalError> {
        self.store.head(session)
    }

    fn read(&self, session: &SessionId, after: Seq) -> Result<Vec<StoredEvent>, JournalError> {
        self.store.read(session, after)
    }

    fn append_with(
        &self,
        session: &SessionId,
        expected_head: Seq,
        events: &[NewEvent],
        within: &mut WithinAppend<'_>,
    ) -> Result<Appended, JournalError> {
        update(&self.last, |last| last.1 = events.to_vec());
        self.store
            .append_with(session, expected_head, events, &mut |tx, stored| {
                within(tx, stored)?;
                if self.fail_commit.swap(false, Ordering::Relaxed) {
                    // SQLite checks a deferred foreign key only at `COMMIT`.
                    tx.execute_batch(
                        "CREATE TABLE fault_parent (id INTEGER PRIMARY KEY);
                         CREATE TABLE fault_child (
                             id INTEGER REFERENCES fault_parent (id) DEFERRABLE INITIALLY DEFERRED);
                         INSERT INTO fault_child VALUES (1);",
                    )?;
                } else {
                    // Put the uncommitted pages in the write-ahead log.
                    tx.cache_flush()?;
                    self.images.cut(Cut::BeforeCommit);
                }
                Ok(())
            })
    }
}

/// The journal a session writes to. It appends events alone, as the engine
/// does, or together with their projections, as the store's lifecycle
/// commands do.
struct Writer {
    tap: Arc<Tap>,
    projector: Projector,
    projected: AtomicBool,
}

impl Journal for Writer {
    fn head(&self, session: &SessionId) -> Result<Seq, JournalError> {
        self.tap.head(session)
    }

    fn read(&self, session: &SessionId, after: Seq) -> Result<Vec<StoredEvent>, JournalError> {
        self.tap.read(session, after)
    }

    fn append_with(
        &self,
        session: &SessionId,
        expected_head: Seq,
        events: &[NewEvent],
        within: &mut WithinAppend<'_>,
    ) -> Result<Appended, JournalError> {
        if !self.projected.load(Ordering::Relaxed) {
            return self.tap.append_with(session, expected_head, events, within);
        }
        // `Session` runs nothing in its appends, so `within` is empty here.
        self.projector
            .append(&*self.tap, session, expected_head, events)
            .map_err(|error| match error {
                ProjectionError::Journal(error) => error,
                other => JournalError::Within(Box::new(other)),
            })
    }
}

fn update<T>(slot: &Mutex<T>, change: impl FnOnce(&mut T)) {
    change(&mut slot.lock().unwrap());
}

/// A session under test, and what its journal and projections must hold.
struct Rig {
    session: Session,
    writer: Arc<Writer>,
    /// An operation that stays running throughout.
    operation: OperationId,
    rows: Vec<StoredEvent>,
    projected_through: Seq,
}

impl Rig {
    /// A session created with its projections, then an operation started
    /// without them.
    fn new() -> Self {
        let images = Images::of(tempfile::tempdir().unwrap());
        let ids = Arc::new(SequentialIdGen::new());
        let id = ids.next_id();
        let tap = Tap::open(images, ids, Arc::new(ManualClock::default()));
        let start = SessionStart {
            project: SessionProjectAssigned {
                project_id: "one".into(),
                basis: ProjectBasis::Declared,
                source: None,
                working_directory: serde_json::from_value(json!("/src/one")).unwrap(),
            },
            config: Vec::new(),
            title: Some("Build".into()),
        };
        let created = tap.store.create_session(id, start).unwrap();
        let (writer, mut session) = Self::attach(tap, id);
        let operation = session.next_id();
        let request = session.put_json(&"make").unwrap();
        let requested = OperationRecord::requested(operation, id, None, None, request);
        let started = OperationStarted {
            operation_id: operation,
        };
        let drafts = [
            Payload::OperationRequested(requested),
            Payload::OperationStarted(started),
        ]
        .map(|payload| EventDraft::new(session.next_id(), ActorRef::Harness, payload));
        session.commit(drafts.to_vec()).unwrap();
        Self {
            rows: writer.read(&id, Seq::ZERO).unwrap(),
            projected_through: created.applied_through_seq.unwrap(),
            session,
            writer,
            operation,
        }
    }

    fn attach(tap: Tap, id: SessionId) -> (Arc<Writer>, Session) {
        let tap = Arc::new(tap);
        let writer = Arc::new(Writer {
            tap: Arc::clone(&tap),
            projector: Projector::new(),
            projected: AtomicBool::new(false),
        });
        let env = SessionEnv {
            journal: Arc::<Writer>::clone(&writer),
            store: Arc::<Tap>::clone(&tap),
            ..SessionEnv::for_project(&tap.store)
        };
        (writer, Session::open(env, id).unwrap())
    }

    /// Drops the store, the projector and the session, then opens new ones.
    fn reopen(self) -> Self {
        let state = self.session.state().clone();
        let id = self.session.id();
        let tap = &self.writer.tap;
        let (images, ids) = (Arc::clone(&tap.images), Arc::clone(tap.store.ids()));
        let clock = Arc::clone(tap.store.clock());
        drop((self.session, self.writer));
        let (writer, session) = Self::attach(Tap::open(images, ids, clock), id);
        assert_eq!(session.state(), &state, "reopening changed the state");
        Self {
            session,
            writer,
            ..self
        }
    }

    /// Runs one write that stores one object and commits once, and checks
    /// the store a crash at each cut would leave.
    fn step(&mut self, projected: bool, write: impl FnOnce(&mut Session)) {
        let id = self.session.id();
        let tap = Arc::clone(&self.writer.tap);
        self.writer.projected.store(projected, Ordering::Relaxed);
        let images = tap.images.during(|| write(&mut self.session));
        let cuts: Vec<_> = images.iter().map(|(cut, _)| *cut).collect();
        let order = [
            Cut::BeforeObject,
            Cut::AfterObject,
            Cut::BeforeCommit,
            Cut::AfterCommit,
        ];
        assert_eq!(cuts, order, "one object, then one commit that names it");

        let before = (self.rows.clone(), self.projected_through);
        let (object, offered) = tap.last.lock().unwrap().clone();
        for event in &offered {
            self.rows.push(StoredEvent {
                session: id,
                seq: self.rows.last().unwrap().seq.next().unwrap(),
                id: event.id.to_string(),
                kind: event.kind.as_str().to_owned(),
                schema_version: event.schema_version,
                recorded_at: event.recorded_at,
                payload: event.payload.clone(),
            });
        }
        let fresh = &self.rows[before.0.len()..];
        assert!(
            references(fresh).contains(&object.unwrap()),
            "the new events name the new object"
        );
        if projected {
            self.projected_through = self.session.head();
        }
        for (cut, image) in &images {
            let image = image.path();
            if *cut == Cut::BeforeCommit {
                let log = image.join(session_file(&id)).with_extension("db-wal");
                let (log, event) = (fs::read(log).unwrap(), fresh[0].id.as_bytes());
                assert!(
                    log.windows(event.len()).any(|bytes| bytes == event),
                    "the uncommitted events are not in the write-ahead log"
                );
            }
            if *cut != Cut::AfterCommit {
                self.check(image, &before.0, before.1);
                continue;
            }
            // `check` recovers the image, so stop a recovery of it first.
            if !projected {
                self.interrupt_recovery(image);
            }
            self.check(image, &self.rows, self.projected_through);
        }
    }

    /// Stops a recovery of `image`, whose projections and catalog lag, before
    /// and after it commits the projections.
    fn interrupt_recovery(&self, image: &Path) {
        let store = &self.writer.tap.store;
        let images = Images::of(copy_of(image));
        let (ids, clock) = (Arc::clone(store.ids()), Arc::clone(store.clock()));
        let tap = Tap::open(Arc::clone(&images), ids, clock);
        let cuts = images.during(|| {
            Projector::new().catch_up(&tap, &self.session.id()).unwrap();
        });
        let [(Cut::BeforeCommit, before), (Cut::AfterCommit, after)] = &cuts[..] else {
            panic!("a recovery commits once: {cuts:?}");
        };
        self.check(before.path(), &self.rows, self.projected_through);
        self.check(after.path(), &self.rows, self.session.head());
    }

    fn check(&self, image: &Path, rows: &[StoredEvent], projected_through: Seq) {
        let id = self.session.id();
        let database = image.join(session_file(&id));
        assert_rows(&read(&database, id), rows);
        assert_eq!(projected(&database, id), projected_through);
        let state = check(image, id);
        let operation = state.operations.get(self.operation).unwrap();
        assert_eq!(operation.state, OperationState::Running);
    }

    /// What a failed append must leave as it was.
    fn live(&self) -> impl PartialEq + std::fmt::Debug + use<> {
        let id = self.session.id();
        let project = self.writer.tap.images.project.path();
        (
            self.session.state().clone(),
            self.session.epoch().cloned(),
            self.writer.projector.cached_state(&id),
            tables(&project.join(session_file(&id))),
            tables(&catalog_file(project)),
        )
    }
}

/// Checks a copy of the store in `project`, on a blocking thread: the copy, the
/// database reads and the replays may not run on an async worker.
pub(super) async fn check_copy_of(project: PathBuf, id: SessionId) {
    tokio::task::spawn_blocking(move || {
        check(copy_of(&project).path(), id);
    })
    .await
    .expect("the copy recovers");
}

/// Checks the store in `project`, recovers it twice and returns its state.
fn check(project: &Path, id: SessionId) -> SessionState {
    let database = project.join(session_file(&id));
    let rows = read(&database, id);
    let objects = FsObjectStore::existing(objects_dir(project));
    let named = references(&rows);
    assert!(!named.is_empty(), "the events name no object");
    for object in named {
        if let Err(error) = objects.get(object.as_digest()) {
            panic!("a committed event names an object that is not stored: {error:?}");
        }
    }

    let recover = || {
        let store = Arc::new(ProjectStore::open(project, Arc::new(ModelIndexer)).unwrap());
        let state = store.load_session(id).unwrap();
        store.sync_catalog().unwrap();
        assert_rows(&store.read(&id, Seq::ZERO).unwrap(), &rows);
        let mut replay = JournalCheck::default();
        for event in store.read_events(&id, Seq::ZERO).unwrap() {
            replay.observe(event).unwrap();
        }
        assert_eq!(replay.state(), &state);
        let session = Session::open(SessionEnv::for_project(&store), id).unwrap();
        assert_eq!(session.state(), &state);
        assert_eq!(projected(&database, id), session.head());
        let listed = store.list_sessions().unwrap();
        assert_eq!(listed[0].head, session.head());
        (store, state)
    };
    let contents = || {
        let catalog = tables(&catalog_file(project));
        let files = files(objects.root()).into_iter();
        let files: Vec<_> = files.map(|file| (fs::read(&file).unwrap(), file)).collect();
        (tables(&database), catalog, files)
    };
    let (store, state) = recover();
    drop(store);
    let recovered = contents();
    let (store, again) = recover();
    assert_eq!(again, state);
    assert_eq!(contents(), recovered, "a second recovery changed the store");

    let projections = || {
        let mut tables = tables(&database);
        // How SQLite stores `archive_text` depends on the order of writes.
        tables.retain(|name, _| !name.starts_with("archive_text_"));
        tables
    };
    let kept = projections();
    Projector::new().rebuild(&*store, &id).unwrap();
    assert_eq!(kept, projections(), "a rebuild changed the projections");
    state
}

fn assert_rows(found: &[StoredEvent], accepted: &[StoredEvent]) {
    let kinds = |rows: &[StoredEvent]| rows.iter().map(|row| row.kind.clone()).collect::<Vec<_>>();
    assert!(
        found == accepted,
        "the journal holds {:?}, not the accepted {:?}",
        kinds(found),
        kinds(accepted)
    );
}

/// Reads a session's rows without recovering anything.
fn read(database: &Path, id: SessionId) -> Vec<StoredEvent> {
    let journal = SqliteJournal::open_read_only(database, &StoreOptions::default()).unwrap();
    journal.read(&id, Seq::ZERO).unwrap()
}

/// The event that a session's projections reflect.
fn projected(database: &Path, id: SessionId) -> Seq {
    let conn = open_read_only(database, &StoreOptions::default()).unwrap();
    let head = Projections::new(&conn).unwrap().head(&id).unwrap();
    head.unwrap().applied_through_seq
}

/// Every object that the events name.
fn references(rows: &[StoredEvent]) -> Vec<ObjectRef> {
    fn collect(value: &Value, found: &mut Vec<ObjectRef>) {
        match value {
            Value::String(text) if text.starts_with(Blake3Digest::PREFIX) => {
                found.push(text.parse().unwrap());
            }
            Value::Array(items) => items.iter().for_each(|item| collect(item, found)),
            Value::Object(fields) => fields.values().for_each(|field| collect(field, found)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    for row in rows {
        collect(&serde_json::from_slice(&row.payload).unwrap(), &mut found);
    }
    found
}

/// Every row of every table, by table.
fn tables(database: &Path) -> BTreeMap<String, Vec<String>> {
    let conn = open_read_only(database, &StoreOptions::default()).unwrap();
    let mut names = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .unwrap();
    let names = names.query_map([], |row| row.get::<_, String>(0)).unwrap();
    names
        .map(|name| {
            let name = name.unwrap();
            let mut table = conn.prepare(&format!("SELECT * FROM {name}")).unwrap();
            let columns = table.column_count();
            let rows = table.query_map([], |row| {
                let cells = (0..columns).map(|i| {
                    let value = row.get_ref(i)?;
                    Ok(value
                        .as_str()
                        .map_or_else(|_| format!("{value:?}"), |text| format!("{text:?}")))
                });
                cells.collect::<Result<Vec<_>, _>>()
            });
            let mut rows: Vec<_> = rows.unwrap().map(|row| row.unwrap().join(", ")).collect();
            rows.sort();
            (name, rows)
        })
        .collect()
}

/// Every file below `dir`.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            found.push(path);
        }
    }
    found.sort();
    found
}

/// Sends one of a few texts, so that some objects are already stored.
fn say(text: u8) -> impl FnOnce(&mut Session) {
    move |session| {
        let item = Item::text(Role::User, format!("message {text}"));
        session.receive_user_message(&item).unwrap();
    }
}

fn start_epoch(session: &mut Session) {
    session.start_epoch(&RequestPreamble::default()).unwrap();
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 2,
        max_shrink_iters: 32,
        ..ProptestConfig::default()
    })]
    #[test]
    fn a_crash_at_any_cut_recovers_the_accepted_history(
        steps in proptest::collection::vec(
            (any::<bool>(), any::<bool>(), 0u8..3),
            0..4,
        ),
    ) {
        // Every history writes through a reopened store at least once.
        let mut rig = Rig::new().reopen();
        // Catch the projections up, then move them by one append, then let
        // them lag.
        rig.step(true, start_epoch);
        rig.step(true, say(0));
        rig.step(false, say(1));
        for (reopen, projected, text) in steps {
            if reopen {
                rig = rig.reopen();
            }
            rig.step(projected, say(text));
        }
    }
}

#[test]
fn a_failed_commit_changes_neither_the_live_state_nor_the_store() {
    let mut rig = Rig::new();
    start_epoch(&mut rig.session);
    let message = Item::text(Role::User, "hello");
    for projected in [false, true] {
        rig.writer.projected.store(projected, Ordering::Relaxed);
        rig.session.receive_user_message(&message).unwrap();
        let before = rig.live();
        rig.writer.tap.fail_commit.store(true, Ordering::Relaxed);
        match rig.session.receive_user_message(&message) {
            // Only `COMMIT` checks the deferred key.
            Err(SessionError::Journal(JournalError::Sqlite(error))) => {
                assert_eq!(error.to_string(), "FOREIGN KEY constraint failed");
            }
            other => panic!("the commit did not fail: {other:?}"),
        }
        assert_eq!(rig.live(), before, "a failed commit left something behind");
        rig.session.receive_user_message(&message).unwrap();
    }
}

#[test]
#[should_panic(expected = "names an object that is not stored")]
fn the_check_rejects_a_missing_object() {
    let rig = Rig::new();
    let image = copy_of(rig.writer.tap.images.project.path());
    let objects = FsObjectStore::existing(objects_dir(image.path()));
    let named = references(&rig.rows);
    fs::remove_file(objects.object_path(named[0].as_digest())).unwrap();
    check(image.path(), rig.session.id());
}
