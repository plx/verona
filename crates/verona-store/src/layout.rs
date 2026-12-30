//! The storage layout of one project: a journal per session, plus an object
//! store and a catalog that the project's sessions share (spec 3.7).
//!
//! Owned by #355: Storage layout: a journal per session, a catalog and object
//! store per project. Bounded history reads follow the same layout (#661).
//!
//! ```text
//! <project dir>/
//!   sessions/<session_id>.db    One journal and its projections. One writer.
//!   objects/                    Immutable content, addressed by digest.
//!     tmp/                      Objects being written, before they are linked in.
//!   catalog.db                  A derived index of sessions and links.
//! ```
//!
//! `verona-config` names only the project directory
//! ([`ProjectDataPaths`](verona_config::paths::ProjectDataPaths)). This
//! module names everything inside it: [`sessions_dir`], [`session_file`],
//! [`objects_dir`], [`objects_staging_dir`] and [`catalog_file`] compute the
//! paths without touching the filesystem, and [`ProjectStore`] creates and
//! keeps the files. Each session's database is an ordinary [`SqliteJournal`]
//! holding one session, so a session can be exported, moved, or discarded as
//! a unit, and concurrent sessions never contend for one write lock.
//!
//! [`ProjectStore`] implements [`Journal`] by routing each session to its own
//! file. Callers that hold a `dyn Journal` therefore do not depend on this
//! layout. The spec's fallback, one database per project that holds every
//! session's journal, is a [`SqliteJournal`] opened on one file behind the
//! same trait: a change of layout, not of callers.
//!
//! No operation here needs a transaction across two sessions. An append
//! commits in its session's file alone. The catalog is updated afterwards, in
//! its own transaction, and catches up from its recorded head if that update
//! is lost.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use verona_config::paths::create_private_dir;
use verona_model::event::RawEvent;
use verona_model::id::{IdGen, SessionId, SystemIdGen};
use verona_types::time::{Clock, SystemClock};

use crate::catalog::{Catalog, CatalogError, CatalogIndexer, CatalogSource};
use crate::journal::{
    Appended, Journal, JournalError, NewEvent, Seq, SqliteJournal, StoredEvent, WithinAppend,
};
use crate::objects::FsObjectStore;
use crate::schema::{self, StoreOptions};

/// The directory, inside a project directory, that holds session databases.
pub const SESSIONS_DIR: &str = "sessions";

/// The directory, inside a project directory, that holds the object store.
pub const OBJECTS_DIR: &str = "objects";

/// The directory, inside the object store, where [`FsObjectStore`] writes an
/// object before linking it into place.
const OBJECTS_STAGING_DIR: &str = "tmp";

/// The catalog database's file name, inside a project directory.
pub const CATALOG_FILE: &str = "catalog.db";

/// The extension of a session database's file name.
pub const SESSION_FILE_EXTENSION: &str = "db";

/// The directory that holds a project's session databases,
/// `<project>/sessions`.
#[must_use]
pub fn sessions_dir(project: &Path) -> PathBuf {
    project.join(SESSIONS_DIR)
}

/// The path of a session's database, relative to the project directory:
/// `sessions/<session_id>.db`.
///
/// A [`SessionId`] prints as a prefix and hex digits, so the name is safe on
/// every platform.
#[must_use]
pub fn session_file(session: &SessionId) -> PathBuf {
    Path::new(SESSIONS_DIR).join(format!("{session}.{SESSION_FILE_EXTENSION}"))
}

/// The root of a project's object store, `<project>/objects`.
#[must_use]
pub fn objects_dir(project: &Path) -> PathBuf {
    project.join(OBJECTS_DIR)
}

/// Where a project's object store stages new objects,
/// `<project>/objects/tmp`.
#[must_use]
pub fn objects_staging_dir(project: &Path) -> PathBuf {
    staging_dir(&objects_dir(project))
}

/// The staging directory of an object store rooted at `objects`.
pub(crate) fn staging_dir(objects: &Path) -> PathBuf {
    objects.join(OBJECTS_STAGING_DIR)
}

/// A project's catalog database, `<project>/catalog.db`.
#[must_use]
pub fn catalog_file(project: &Path) -> PathBuf {
    project.join(CATALOG_FILE)
}

/// An error from opening or scanning a project's files.
#[derive(Debug, thiserror::Error)]
pub enum LayoutError {
    /// A filesystem operation failed. The message leaves out the path, which
    /// a client of `verona serve` must not see. A caller that may show it
    /// takes it from the field.
    #[error("cannot {action}")]
    Io {
        /// What was being done, such as "open the object store".
        action: &'static str,
        /// The path the operation was on.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },

    /// A session's journal failed.
    #[error(transparent)]
    Journal(#[from] JournalError),

    /// The catalog failed.
    #[error(transparent)]
    Catalog(#[from] CatalogError),
}

/// The sessions, objects and catalog of one project.
///
/// One instance keeps one connection per session it has opened, and shares
/// the project's object store and catalog between them. Open one instance
/// per project in a process. Other processes may open the same project:
/// SQLite's locks and each append's head check keep them consistent.
///
/// The events the store commits itself, such as a session's creation or
/// resumption (`crate::sessions`), take their ids from its id source and
/// their times from its clock: by default [`SystemIdGen`] and
/// [`SystemClock`], or those given to [`ProjectStore::with_ids`] and
/// [`ProjectStore::with_clock`].
pub struct ProjectStore {
    dir: PathBuf,
    options: StoreOptions,
    objects: Arc<FsObjectStore>,
    catalog: Catalog,
    indexer: Arc<dyn CatalogIndexer>,
    sessions: Mutex<HashMap<SessionId, Arc<SqliteJournal>>>,
    /// One lock for each session whose database is being opened, so two
    /// first opens of one session do not both create and migrate its file.
    /// A lock stays here while any caller still holds it.
    opening: Mutex<HashMap<SessionId, Arc<Mutex<()>>>>,
    ids: Arc<dyn IdGen + Send + Sync>,
    clock: Arc<dyn Clock>,
}

impl fmt::Debug for ProjectStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProjectStore")
            .field("dir", &self.dir)
            .field("clock", &self.clock)
            .finish_non_exhaustive()
    }
}

impl ProjectStore {
    /// Opens the project at `dir` with default options, creating its
    /// directories and catalog if needed. `indexer` reads catalog facts out
    /// of the sessions' events.
    ///
    /// # Errors
    ///
    /// Returns [`LayoutError`] if a directory, the object store, or the
    /// catalog cannot be created or opened.
    pub fn open(
        dir: impl Into<PathBuf>,
        indexer: Arc<dyn CatalogIndexer>,
    ) -> Result<Self, LayoutError> {
        Self::open_with(dir, indexer, StoreOptions::default())
    }

    /// Opens the project at `dir`, creating its directories and catalog if
    /// needed. On Unix, new directories are readable only by the owner,
    /// because sessions hold conversation content (see
    /// [`create_private_dir`]).
    ///
    /// # Errors
    ///
    /// Returns [`LayoutError`] if a directory, the object store, or the
    /// catalog cannot be created or opened.
    pub fn open_with(
        dir: impl Into<PathBuf>,
        indexer: Arc<dyn CatalogIndexer>,
        options: StoreOptions,
    ) -> Result<Self, LayoutError> {
        let dir = dir.into();
        let objects_root = objects_dir(&dir);
        for path in [
            &dir,
            &sessions_dir(&dir),
            &objects_root,
            &objects_staging_dir(&dir),
        ] {
            create_dir(path)?;
        }
        let objects = FsObjectStore::open(&objects_root).map_err(|source| LayoutError::Io {
            action: "open the object store",
            path: objects_root,
            source,
        })?;
        let catalog = Catalog::open(&catalog_file(&dir), &options)?;
        Ok(Self {
            dir,
            options,
            objects: Arc::new(objects),
            catalog,
            indexer,
            sessions: Mutex::new(HashMap::new()),
            opening: Mutex::new(HashMap::new()),
            ids: Arc::new(SystemIdGen),
            clock: Arc::new(SystemClock),
        })
    }

    /// The same store, with the id source for the events it commits itself.
    #[must_use]
    pub fn with_ids(mut self, ids: Arc<dyn IdGen + Send + Sync>) -> Self {
        self.ids = ids;
        self
    }

    /// The same store, with the clock that stamps the events it commits
    /// itself.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// The id source for the events the store commits itself.
    #[must_use]
    pub fn ids(&self) -> &Arc<dyn IdGen + Send + Sync> {
        &self.ids
    }

    /// The clock that stamps the events the store commits itself.
    #[must_use]
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// The project directory.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The directory that holds the session databases.
    #[must_use]
    pub fn sessions_dir(&self) -> PathBuf {
        sessions_dir(&self.dir)
    }

    /// The path of a session's database, whether or not it exists.
    #[must_use]
    pub fn session_path(&self, session: &SessionId) -> PathBuf {
        self.dir.join(session_file(session))
    }

    /// The project's object store, shared by its sessions.
    #[must_use]
    pub fn objects(&self) -> &Arc<FsObjectStore> {
        &self.objects
    }

    /// The project's catalog.
    #[must_use]
    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    fn open_sessions(&self) -> MutexGuard<'_, HashMap<SessionId, Arc<SqliteJournal>>> {
        lock(&self.sessions)
    }

    /// The journal of one session, opening its database, and creating it if
    /// needed. The journal holds this session alone.
    ///
    /// Every read and append takes the lock on the open sessions, so a first
    /// open, which can create and migrate a file or wait for another
    /// connection's lock, runs without it. Only first opens of the same
    /// session wait for each other (#793).
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::Schema`] if the database cannot be opened,
    /// configured, or migrated.
    pub fn session(&self, session: &SessionId) -> Result<Arc<SqliteJournal>, JournalError> {
        if let Some(journal) = self.open_sessions().get(session) {
            return Ok(Arc::clone(journal));
        }
        let gate = Arc::clone(lock(&self.opening).entry(*session).or_default());
        let opening = lock(&gate);
        // Another caller may have opened it while this one waited.
        if let Some(journal) = self.open_sessions().get(session) {
            return Ok(Arc::clone(journal));
        }
        let opened = SqliteJournal::open_with(&self.session_path(session), &self.options);
        let journal = opened.map(|journal| {
            let journal = Arc::new(journal);
            self.open_sessions().insert(*session, Arc::clone(&journal));
            journal
        });
        drop(opening);
        // Gates are cloned only under this lock, and this caller lets go of
        // its clone under it, so the count is exact. After a success, later
        // callers find the journal first. After a failure, a caller queued
        // on the gate retries under it, so the gate stays until the map and
        // this caller are its only holders, and newcomers queue on it too.
        let mut gates = lock(&self.opening);
        if journal.is_ok() || Arc::strong_count(&gate) == 2 {
            gates.remove(session);
        }
        drop(gate);
        journal
    }

    /// The journal of one session if it was ever created. Unlike
    /// [`ProjectStore::session`], this never creates a file. Nor does it
    /// migrate one in which no session was created yet, because that is left
    /// to the process that creates it. A file that cannot be checked or read
    /// is an error, because it may hold a session.
    fn existing_session(
        &self,
        session: &SessionId,
    ) -> Result<Option<Arc<SqliteJournal>>, JournalError> {
        if let Some(journal) = self.open_sessions().get(session) {
            return Ok(Some(Arc::clone(journal)));
        }
        let path = self.session_path(session);
        if !path.try_exists().map_err(JournalError::Check)?
            || schema::open_if_created(&path, &self.options)?.is_none()
        {
            return Ok(None);
        }
        self.session(session).map(Some)
    }

    /// Every session with a database in the project, ordered by ID. Reads
    /// the directory, not the databases. Files whose names are not session
    /// databases are skipped.
    ///
    /// A database can be one that an interrupted creation left, or that
    /// another process is still creating. Open each one with
    /// [`SqliteJournal::open_if_created`] or
    /// [`projections::open_if_created`](crate::projections::open_if_created),
    /// and pass over it if they return `None`.
    ///
    /// # Errors
    ///
    /// Returns [`LayoutError::Io`] if the sessions directory cannot be read.
    pub fn session_ids(&self) -> Result<Vec<SessionId>, LayoutError> {
        Self::session_ids_in(&self.dir)
    }

    /// As [`ProjectStore::session_ids`], in an existing project, without
    /// opening a writer or initializing the project's catalog or object store.
    ///
    /// # Errors
    ///
    /// Returns an error when the sessions directory cannot be read.
    pub fn session_ids_in(project: &Path) -> Result<Vec<SessionId>, LayoutError> {
        let dir = sessions_dir(project);
        let io_error = |source| LayoutError::Io {
            action: "read the sessions directory",
            path: dir.clone(),
            source,
        };
        let mut ids = Vec::new();
        for entry in fs::read_dir(&dir).map_err(io_error)? {
            let path = entry.map_err(io_error)?.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some(SESSION_FILE_EXTENSION) {
                continue;
            }
            if let Some(id) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.parse::<SessionId>().ok())
            {
                ids.push(id);
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    /// Where a session's database is, as the catalog records it. Reads only
    /// the catalog: no session database is opened.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] if the catalog cannot be read.
    pub fn locate(&self, session: &SessionId) -> Result<Option<PathBuf>, CatalogError> {
        Ok(self
            .catalog
            .locate(session)?
            .map(|file| self.dir.join(file)))
    }

    /// Brings the catalog up to date with one session's journal and returns
    /// the head it indexed through. A session without a database is left
    /// out.
    ///
    /// # Errors
    ///
    /// Returns [`LayoutError`] if the journal cannot be read or the catalog
    /// cannot be updated.
    pub fn catch_up(&self, session: &SessionId) -> Result<Seq, LayoutError> {
        let Some(journal) = self.existing_session(session)? else {
            return Ok(Seq::ZERO);
        };
        Ok(self.catalog.catch_up(
            session,
            &session_file(session),
            journal.as_ref(),
            self.indexer.as_ref(),
        )?)
    }

    /// Brings the catalog up to date with every session's journal, for
    /// example after a crash between an append and its catalog update. Opens
    /// every session database.
    ///
    /// # Errors
    ///
    /// Returns [`LayoutError`] for the first session that cannot be read or
    /// indexed.
    pub fn sync_catalog(&self) -> Result<(), LayoutError> {
        for session in self.session_ids()? {
            self.catch_up(&session)?;
        }
        Ok(())
    }

    /// Rebuilds the catalog from scratch by scanning every session's journal,
    /// in one catalog transaction. If anything fails, the catalog keeps its
    /// old contents.
    ///
    /// # Errors
    ///
    /// Returns [`LayoutError`] if the sessions directory or a journal cannot
    /// be read, or the catalog cannot be written.
    pub fn rebuild_catalog(&self) -> Result<(), LayoutError> {
        let mut sessions = Vec::new();
        for id in self.session_ids()? {
            if let Some(journal) = self.existing_session(&id)? {
                sessions.push((id, session_file(&id), journal));
            }
        }
        let sources = sessions.iter().map(|(id, file, journal)| CatalogSource {
            session_id: *id,
            file,
            journal: journal.as_ref(),
        });
        self.catalog.rebuild(sources, self.indexer.as_ref())?;
        Ok(())
    }
}

/// Locks `mutex`. Each value it guards is whole between operations, so a
/// lock poisoned by a panic is safe to reuse.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Journal for ProjectStore {
    fn archive_objects(&self) -> Option<&dyn crate::objects::ObjectStore> {
        Some(self.objects.as_ref())
    }

    fn head(&self, session: &SessionId) -> Result<Seq, JournalError> {
        match self.existing_session(session)? {
            Some(journal) => journal.head(session),
            None => Ok(Seq::ZERO),
        }
    }

    fn read(&self, session: &SessionId, after: Seq) -> Result<Vec<StoredEvent>, JournalError> {
        match self.existing_session(session)? {
            Some(journal) => journal.read(session, after),
            None => Ok(Vec::new()),
        }
    }

    fn read_events_through(
        &self,
        session: &SessionId,
        after: Seq,
        through: Seq,
    ) -> Result<Vec<RawEvent>, JournalError> {
        match self.existing_session(session)? {
            Some(journal) => journal.read_events_through(session, after, through),
            None => Ok(Vec::new()),
        }
    }

    /// Appends in the session's own database, creating it if needed, then
    /// updates the catalog in a separate transaction.
    ///
    /// The append stands once its session commits. If the catalog update
    /// fails, the catalog lags until the session's next append or a
    /// [`ProjectStore::catch_up`] or [`ProjectStore::sync_catalog`].
    fn append_with(
        &self,
        session: &SessionId,
        expected_head: Seq,
        events: &[NewEvent],
        within: &mut WithinAppend<'_>,
    ) -> Result<Appended, JournalError> {
        let appended =
            self.session(session)?
                .append_with(session, expected_head, events, within)?;
        // The catalog is a projection that catches up from its own head, so
        // a failure here loses nothing.
        let _lagging = self.catch_up(session);
        Ok(appended)
    }
}

/// [`create_private_dir`], reporting a failure as [`LayoutError::Io`].
fn create_dir(dir: &Path) -> Result<(), LayoutError> {
    create_private_dir(dir).map_err(|source| LayoutError::Io {
        action: "create a directory for the project's data",
        path: dir.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use verona_model::event::EventKind;
    use verona_model::id::{EventId, SequentialIdGen};
    use verona_model::refs::Timestamp;
    use verona_model::state::SessionStatus;

    use super::*;
    use crate::catalog::{CatalogFact, IndexError, LinkKind, SessionLink};
    use crate::objects::ObjectStore;
    use verona_types::MediaType;

    /// The project directory in `tmp`.
    fn project(tmp: &tempfile::TempDir) -> PathBuf {
        tmp.path().join("projects").join("demo")
    }

    /// Reads `title:<text>`, `status:<status>`, `cwd:<path>` and
    /// `from:<session>` payloads.
    fn indexer(event: &StoredEvent) -> Result<Vec<CatalogFact>, IndexError> {
        let payload = std::str::from_utf8(&event.payload)?;
        Ok(match payload.split_once(':') {
            Some(("title", title)) => vec![CatalogFact::Title(title.to_owned())],
            Some(("status", status)) => vec![CatalogFact::Status(status.parse()?)],
            Some(("cwd", dir)) => vec![CatalogFact::WorkingDir(dir.to_owned())],
            Some(("from", to)) => vec![CatalogFact::Link {
                kind: LinkKind::ContinuedFrom,
                to: to.parse()?,
            }],
            _ => Vec::new(),
        })
    }

    fn open(dir: &Path) -> ProjectStore {
        ProjectStore::open(dir, Arc::new(indexer)).expect("open project")
    }

    /// The test event ID numbered `n`. Each session's events are numbered
    /// from 1.
    fn evt(n: u64) -> EventId {
        format!("evt_{n:032x}").parse().expect("event ID")
    }

    fn event(n: u64, at: i64, payload: &str) -> NewEvent {
        NewEvent {
            id: evt(n),
            kind: EventKind::parse("test.event"),
            schema_version: 1,
            recorded_at: Timestamp::from_millis(at),
            payload: payload.as_bytes().to_vec(),
        }
    }

    /// Two sessions: `b` continues from `a`.
    fn two_sessions(store: &ProjectStore) -> (SessionId, SessionId) {
        let ids = SequentialIdGen::new();
        let (a, b): (SessionId, SessionId) = (ids.next_id(), ids.next_id());
        store
            .append(
                &a,
                Seq::ZERO,
                &[event(1, 100, "cwd:/work"), event(2, 110, "title:first")],
            )
            .expect("append a");
        store
            .append(
                &b,
                Seq::ZERO,
                &[
                    event(1, 200, &format!("from:{a}")),
                    event(2, 210, "status:active"),
                ],
            )
            .expect("append b");
        store
            .append(&a, Seq::new(2), &[event(3, 300, "status:sealed")])
            .expect("append a again");
        (a, b)
    }

    #[test]
    fn sessions_write_separate_files_and_share_objects() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let store = open(&project(&tmp));
        let (a, b) = two_sessions(&store);

        let a_file = store.session_path(&a);
        let b_file = store.session_path(&b);
        assert_ne!(a_file, b_file);
        assert!(a_file.is_file() && b_file.is_file());
        assert_eq!(store.session_ids().expect("ids"), [a, b]);

        // Each file holds its own session only.
        let a_only = SqliteJournal::open(&a_file).expect("open a");
        assert_eq!(a_only.head(&a).expect("head"), Seq::new(3));
        assert_eq!(a_only.head(&b).expect("head"), Seq::ZERO);
        assert_eq!(store.head(&b).expect("head"), Seq::new(2));

        // One object store under the project, shared by every session.
        let objects = store.objects();
        assert_eq!(objects.root(), objects_dir(&project(&tmp)));
        let put = objects
            .put(
                &MediaType::new("text/plain").expect("media type"),
                b"shared",
            )
            .expect("put");
        let reopened = open(&project(&tmp));
        assert!(reopened.objects().exists(&put.meta.digest).expect("exists"));
    }

    #[test]
    fn the_layout_keeps_its_names() {
        // Existing project directories must keep opening, so these names
        // cannot change.
        let project = Path::new("projects").join("demo");
        assert_eq!(sessions_dir(&project), project.join("sessions"));
        assert_eq!(objects_dir(&project), project.join("objects"));
        assert_eq!(
            objects_staging_dir(&project),
            project.join("objects").join("tmp")
        );
        assert_eq!(catalog_file(&project), project.join("catalog.db"));
        let id: SessionId = SequentialIdGen::new().next_id();
        assert_eq!(
            project.join(session_file(&id)),
            sessions_dir(&project).join(format!("{id}.db"))
        );
    }

    #[test]
    fn opening_a_project_creates_its_layout_owner_only() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let project = project(&tmp);
        let store = open(&project);

        assert_eq!(store.dir(), project);
        assert_eq!(store.sessions_dir(), sessions_dir(&project));
        assert_eq!(store.objects().root(), objects_dir(&project));
        assert!(catalog_file(&project).is_file());
        for dir in [
            project.clone(),
            sessions_dir(&project),
            objects_dir(&project),
            objects_staging_dir(&project),
        ] {
            assert!(dir.is_dir(), "{dir:?}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&dir).expect("metadata").permissions().mode();
                assert_eq!(mode & 0o077, 0, "{dir:?} is owner-only: {mode:o}");
            }
        }

        // An object is staged in the staging directory, which it leaves.
        store
            .objects()
            .put(&MediaType::new("text/plain").expect("media type"), b"x")
            .expect("put");
        let staged = fs::read_dir(objects_staging_dir(&project)).expect("read staging dir");
        assert_eq!(staged.count(), 0);
    }

    #[test]
    fn appends_keep_the_catalog_current() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let store = open(&project(&tmp));
        let (a, b) = two_sessions(&store);

        let records = store.catalog().sessions().expect("sessions");
        assert_eq!(records.len(), 2);
        let a_record = &records[0];
        assert_eq!(a_record.session_id, a);
        assert_eq!(a_record.file, session_file(&a));
        assert_eq!(a_record.head, Seq::new(3));
        assert_eq!(a_record.created_at, Some(Timestamp::from_millis(100)));
        assert_eq!(a_record.last_used_at, Some(Timestamp::from_millis(300)));
        assert_eq!(a_record.status, Some(SessionStatus::Sealed));
        assert_eq!(a_record.title.as_deref(), Some("first"));
        assert_eq!(a_record.working_dir.as_deref(), Some("/work"));

        assert_eq!(
            store.catalog().links_to(&a).expect("links to a"),
            [SessionLink {
                from: b,
                event_id: evt(1),
                kind: LinkKind::ContinuedFrom,
                to: a,
            }]
        );
    }

    #[test]
    fn rebuilding_a_deleted_catalog_gives_an_equal_catalog() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let (sessions, links) = {
            let store = open(&project(&tmp));
            two_sessions(&store);
            let catalog = store.catalog();
            (
                catalog.sessions().expect("sessions"),
                catalog.links().expect("links"),
            )
        };
        assert_eq!(sessions.len(), 2);
        assert_eq!(links.len(), 1);

        for suffix in ["", "-wal", "-shm"] {
            let path = project(&tmp).join(format!("{CATALOG_FILE}{suffix}"));
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => panic!("remove {path:?}: {err}"),
            }
        }

        let store = open(&project(&tmp));
        assert_eq!(store.catalog().sessions().expect("empty"), []);
        store.rebuild_catalog().expect("rebuild");
        assert_eq!(store.catalog().sessions().expect("sessions"), sessions);
        assert_eq!(store.catalog().links().expect("links"), links);

        // Rebuilding in place, and catching up an up-to-date catalog, change
        // nothing.
        store.rebuild_catalog().expect("rebuild again");
        store.sync_catalog().expect("sync");
        assert_eq!(store.catalog().sessions().expect("sessions"), sessions);
        assert_eq!(store.catalog().links().expect("links"), links);
    }

    #[test]
    fn sync_catches_up_a_lagging_catalog() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let store = open(&project(&tmp));
        let (a, _) = two_sessions(&store);
        let expected = store.catalog().sessions().expect("sessions");

        // Append behind the catalog's back, as a crash before the catalog
        // update would leave things.
        let file = store.session(&a).expect("session");
        file.append(&a, Seq::new(3), &[event(4, 400, "title:later")])
            .expect("append directly");
        assert_eq!(store.catalog().indexed_head(&a).expect("head"), Seq::new(3));

        store.sync_catalog().expect("sync");
        let record = store.catalog().session(&a).expect("read").expect("present");
        assert_eq!(record.head, Seq::new(4));
        assert_eq!(record.title.as_deref(), Some("later"));
        assert_eq!(record.last_used_at, Some(Timestamp::from_millis(400)));
        assert_ne!(store.catalog().sessions().expect("sessions"), expected);
    }

    #[test]
    fn locate_reads_only_the_catalog() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let (a, b) = {
            let store = open(&project(&tmp));
            two_sessions(&store)
        };
        // Damage session `b`'s file. Locating either session must not open
        // it, and must not open `a`'s file to locate `a` either.
        fs::write(project(&tmp).join(session_file(&b)), b"not a database").expect("damage b");

        let store = open(&project(&tmp));
        assert_eq!(
            store.locate(&a).expect("locate a"),
            Some(project(&tmp).join(session_file(&a)))
        );
        assert_eq!(
            store.locate(&b).expect("locate b"),
            Some(project(&tmp).join(session_file(&b)))
        );
        assert!(store.open_sessions().is_empty(), "no session was opened");

        let ids = SequentialIdGen::new();
        let unknown: SessionId = (0..3).map(|_| ids.next_id()).last().expect("an id");
        assert!(unknown != a && unknown != b);
        assert_eq!(store.locate(&unknown).expect("locate unknown"), None);
    }

    #[test]
    fn reads_of_unknown_sessions_create_no_files() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let store = open(&project(&tmp));
        let id: SessionId = SequentialIdGen::new().next_id();
        assert_eq!(store.head(&id).expect("head"), Seq::ZERO);
        assert_eq!(store.read(&id, Seq::ZERO).expect("read"), []);
        assert_eq!(
            store
                .read_events_through(&id, Seq::ZERO, Seq::new(1))
                .expect("bounded read"),
            []
        );
        assert!(!store.session_path(&id).exists());
        assert_eq!(store.session_ids().expect("ids"), []);
    }

    #[test]
    fn stray_files_in_the_sessions_directory_are_skipped() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let store = open(&project(&tmp));
        let (a, b) = two_sessions(&store);
        fs::write(store.sessions_dir().join("notes.txt"), b"").expect("write");
        fs::write(store.sessions_dir().join("backup.db"), b"").expect("write");
        assert_eq!(store.session_ids().expect("ids"), [a, b]);
        store.rebuild_catalog().expect("rebuild");
        assert_eq!(store.catalog().sessions().expect("sessions").len(), 2);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test joins the two waiting opens, and recv_timeout bounds its wait for the other"
    )]
    fn a_first_open_that_waits_stalls_only_its_own_session() {
        use std::sync::mpsc;
        use std::time::Duration;

        let tmp = tempfile::tempdir().expect("create temp dir");
        let patient = StoreOptions {
            busy_timeout: Duration::from_secs(60),
        };
        let store = Arc::new(
            ProjectStore::open_with(project(&tmp), Arc::new(indexer), patient).expect("open"),
        );
        let ids = SequentialIdGen::new();
        let (slow, fast): (SessionId, SessionId) = (ids.next_id(), ids.next_id());
        // Another connection holds an exclusive lock on `slow`'s new file,
        // so configuring and migrating it waits.
        let blocker = rusqlite::Connection::open(store.session_path(&slow)).expect("create");
        blocker
            .execute_batch("BEGIN EXCLUSIVE")
            .expect("lock the file");
        let opening = [(); 2].map(|()| {
            let store = Arc::clone(&store);
            std::thread::spawn(move || store.session(&slow))
        });
        // Give both opens time to start waiting.
        std::thread::sleep(Duration::from_millis(100));

        let (opened, open) = mpsc::channel();
        std::thread::spawn({
            let store = Arc::clone(&store);
            move || opened.send(store.session(&fast).map(|_| ()))
        });
        open.recv_timeout(Duration::from_secs(10))
            .expect("a first open waited for another session's")
            .expect("open the other session");
        assert!(opening.iter().all(|open| !open.is_finished()));

        blocker.execute_batch("ROLLBACK").expect("release the file");
        drop(blocker);
        let [first, second] = opening.map(|open| {
            open.join()
                .expect("thread")
                .expect("open the waiting session")
        });
        // The two first opens of one session share one connection.
        assert!(Arc::ptr_eq(&first, &second));
        assert!(Arc::ptr_eq(&first, &store.session(&slow).expect("open")));
        assert!(lock(&store.opening).is_empty());
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "the test joins each thread")]
    fn a_failed_first_open_keeps_the_gate_for_the_callers_queued_on_it() {
        use std::sync::Weak;
        use std::thread::JoinHandle;
        use std::time::{Duration, Instant};

        /// Waits until `done` holds, for at most ten seconds.
        #[expect(
            clippy::disallowed_methods,
            reason = "the test waits in real time for threads blocked on SQLite's file lock"
        )]
        fn wait_until(what: &str, done: impl Fn() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(Instant::now() < deadline, "timed out waiting until {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        let tmp = tempfile::tempdir().expect("create temp dir");
        // Each open waits this long for the lock below, which leaves the test
        // time to act after one open fails and before the next one does.
        let brief = StoreOptions {
            busy_timeout: Duration::from_secs(2),
        };
        let store = Arc::new(
            ProjectStore::open_with(project(&tmp), Arc::new(indexer), brief).expect("open"),
        );
        let session: SessionId = SequentialIdGen::new().next_id();
        let open = || -> JoinHandle<Result<Arc<SqliteJournal>, JournalError>> {
            let store = Arc::clone(&store);
            std::thread::spawn(move || store.session(&session))
        };
        // The map's own count plus one for each caller holding the gate.
        let gate_count = || {
            lock(&store.opening)
                .get(&session)
                .map_or(0, Arc::strong_count)
        };
        // Another connection holds an exclusive lock on the new file, so each
        // first open waits for it and fails when its busy timeout runs out.
        let blocker = rusqlite::Connection::open(store.session_path(&session)).expect("create");
        blocker
            .execute_batch("BEGIN EXCLUSIVE")
            .expect("lock the file");

        let first = open();
        wait_until("the first caller holds the gate", || gate_count() == 2);
        let gate: Weak<Mutex<()>> = Arc::downgrade(&lock(&store.opening)[&session]);
        let second = open();
        wait_until("the second caller queues on the gate", || gate_count() == 3);
        let failed = first.join().expect("thread");
        assert!(matches!(failed, Err(JournalError::Schema(_))), "{failed:?}");

        // The second caller now retries under the same gate, and a third
        // caller queues on it rather than opening the file alongside.
        let third = open();
        wait_until("the third caller queues on the gate", || gate_count() == 3);
        assert!(Weak::ptr_eq(
            &gate,
            &Arc::downgrade(&lock(&store.opening)[&session])
        ));

        blocker.execute_batch("ROLLBACK").expect("release the file");
        drop(blocker);
        let second = second
            .join()
            .expect("thread")
            .expect("retry the failed open");
        let third = third.join().expect("thread").expect("open the session");
        assert!(Arc::ptr_eq(&second, &third));
        assert!(lock(&store.opening).is_empty());
    }

    #[test]
    fn an_append_inside_another_sessions_append_does_not_wait_on_it() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let store = open(&project(&tmp));
        let ids = SequentialIdGen::new();
        let (a, b): (SessionId, SessionId) = (ids.next_id(), ids.next_id());

        // While `a`'s append transaction is open, `b` appends and commits on
        // its own. No transaction spans the two sessions.
        store
            .append_with(&a, Seq::ZERO, &[event(1, 1, "")], &mut |_, _| {
                store.append(&b, Seq::ZERO, &[event(1, 2, "")]).map(|_| ())
            })
            .expect("nested append");
        assert_eq!(store.head(&a).expect("head a"), Seq::new(1));
        assert_eq!(store.head(&b).expect("head b"), Seq::new(1));

        // `b` stands even when `a`'s append rolls back.
        let err = store
            .append_with(&a, Seq::new(1), &[event(2, 3, "")], &mut |_, _| {
                store.append(&b, Seq::new(1), &[event(2, 4, "")])?;
                Err(JournalError::Within("abandon".into()))
            })
            .expect_err("a rolls back");
        assert!(matches!(err, JournalError::Within(_)));
        assert_eq!(store.head(&a).expect("head a"), Seq::new(1));
        assert_eq!(store.head(&b).expect("head b"), Seq::new(2));
        assert_eq!(
            store.catalog().indexed_head(&b).expect("indexed"),
            Seq::new(2)
        );
    }

    #[test]
    fn project_store_works_behind_the_journal_trait() {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let journal: Box<dyn Journal> = Box::new(open(&project(&tmp)));
        let id = SequentialIdGen::new().next_id::<SessionId>();
        journal
            .append(&id, Seq::ZERO, &[event(1, 1, ""), event(2, 2, "")])
            .expect("append");
        assert!(matches!(
            journal.append(&id, Seq::new(1), &[event(3, 3, "")]),
            Err(JournalError::HeadMismatch { .. })
        ));
        let events = journal.read(&id, Seq::new(1)).expect("read");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, evt(2).to_string());
        assert_eq!(events[0].session, id);
    }
}
