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
use crate::schema::StoreOptions;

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
#[non_exhaustive]
pub enum LayoutError {
    /// A filesystem operation failed.
    #[error("{action} {path:?}: {source}")]
    Io {
        /// What was being done, such as "create directory".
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
            action: "open object store",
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

    /// The path of the catalog database.
    #[must_use]
    pub fn catalog_path(&self) -> PathBuf {
        catalog_file(&self.dir)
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
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The journal of one session, opening its database, and creating it if
    /// needed. The journal holds this session alone.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::Schema`] if the database cannot be opened,
    /// configured, or migrated.
    pub fn session(&self, session: &SessionId) -> Result<Arc<SqliteJournal>, JournalError> {
        let mut open = self.open_sessions();
        if let Some(journal) = open.get(session) {
            return Ok(Arc::clone(journal));
        }
        let journal = Arc::new(SqliteJournal::open_with(
            &self.session_path(session),
            &self.options,
        )?);
        open.insert(*session, Arc::clone(&journal));
        Ok(journal)
    }

    /// The journal of one session if its database exists. Unlike
    /// [`ProjectStore::session`], this never creates a file.
    fn existing_session(
        &self,
        session: &SessionId,
    ) -> Result<Option<Arc<SqliteJournal>>, JournalError> {
        if let Some(journal) = self.open_sessions().get(session) {
            return Ok(Some(Arc::clone(journal)));
        }
        if self.session_path(session).is_file() {
            self.session(session).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Every session with a database in the project, ordered by ID. Reads
    /// the directory, not the databases. Files whose names are not session
    /// databases are skipped.
    ///
    /// # Errors
    ///
    /// Returns [`LayoutError::Io`] if the sessions directory cannot be read.
    pub fn session_ids(&self) -> Result<Vec<SessionId>, LayoutError> {
        Self::session_ids_in(&self.dir)
    }

    /// Lists session database IDs in an existing project without opening a
    /// writer or initializing the project's catalog or object store.
    ///
    /// # Errors
    ///
    /// Returns an error when the sessions directory cannot be read.
    pub fn session_ids_in(project: &Path) -> Result<Vec<SessionId>, LayoutError> {
        let dir = sessions_dir(project);
        let io_error = |source| LayoutError::Io {
            action: "read sessions directory",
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
        let sessions = self
            .session_ids()?
            .into_iter()
            .map(|id| Ok((id, session_file(&id), self.session(&id)?)))
            .collect::<Result<Vec<_>, JournalError>>()?;
        let sources = sessions.iter().map(|(id, file, journal)| CatalogSource {
            session_id: *id,
            file,
            journal: journal.as_ref(),
        });
        self.catalog.rebuild(sources, self.indexer.as_ref())?;
        Ok(())
    }
}

/// Parses the session string the [`Journal`] trait passes.
fn parse_session(session: &str) -> Result<SessionId, JournalError> {
    session
        .parse()
        .map_err(|_| JournalError::InvalidSession(session.to_owned()))
}

impl Journal for ProjectStore {
    fn archive_objects(&self) -> Option<&dyn crate::objects::ObjectStore> {
        Some(self.objects.as_ref())
    }

    fn head(&self, session: &str) -> Result<Seq, JournalError> {
        match self.existing_session(&parse_session(session)?)? {
            Some(journal) => journal.head(session),
            None => Ok(Seq::ZERO),
        }
    }

    fn read(&self, session: &str, after: Seq) -> Result<Vec<StoredEvent>, JournalError> {
        match self.existing_session(&parse_session(session)?)? {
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
        session: &str,
        expected_head: Seq,
        events: &[NewEvent],
        within: &mut WithinAppend<'_>,
    ) -> Result<Appended, JournalError> {
        let id = parse_session(session)?;
        let appended = self
            .session(&id)?
            .append_with(session, expected_head, events, within)?;
        // The catalog is a projection that catches up from its own head, so
        // a failure here loses nothing.
        let _lagging = self.catch_up(&id);
        Ok(appended)
    }
}

/// [`create_private_dir`], reporting a failure as [`LayoutError::Io`].
fn create_dir(dir: &Path) -> Result<(), LayoutError> {
    create_private_dir(dir).map_err(|source| LayoutError::Io {
        action: "create directory",
        path: dir.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use verona_model::id::{IdGen, SequentialIdGen};

    use verona_model::refs::Timestamp;

    use super::*;
    use crate::catalog::{CatalogFact, IndexError, LinkKind, SessionLink};
    use crate::objects::{MediaType, ObjectStore};

    /// A directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "verona-store-layout-{}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed),
                SystemClock.now().as_millis(),
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn project(&self) -> PathBuf {
            self.0.join("projects").join("demo")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Reads `title:<text>`, `status:<text>`, `cwd:<path>` and
    /// `from:<session>` payloads.
    fn indexer(event: &StoredEvent) -> Result<Vec<CatalogFact>, IndexError> {
        let payload = std::str::from_utf8(&event.payload)?;
        Ok(match payload.split_once(':') {
            Some(("title", title)) => vec![CatalogFact::Title(title.to_owned())],
            Some(("status", status)) => vec![CatalogFact::Status(status.to_owned())],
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

    fn event(id: &str, at: i64, payload: &str) -> NewEvent {
        NewEvent {
            id: id.to_owned(),
            kind: "test.event".to_owned(),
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
                &a.to_string(),
                Seq::ZERO,
                &[
                    event("e1", 100, "cwd:/work"),
                    event("e2", 110, "title:first"),
                ],
            )
            .expect("append a");
        store
            .append(
                &b.to_string(),
                Seq::ZERO,
                &[
                    event("e1", 200, &format!("from:{a}")),
                    event("e2", 210, "status:open"),
                ],
            )
            .expect("append b");
        store
            .append(
                &a.to_string(),
                Seq::new(2),
                &[event("e3", 300, "status:handed_off")],
            )
            .expect("append a again");
        (a, b)
    }

    #[test]
    fn sessions_write_separate_files_and_share_objects() {
        let tmp = TempDir::new();
        let store = open(&tmp.project());
        let (a, b) = two_sessions(&store);

        let a_file = store.session_path(&a);
        let b_file = store.session_path(&b);
        assert_ne!(a_file, b_file);
        assert!(a_file.is_file() && b_file.is_file());
        assert_eq!(store.session_ids().expect("ids"), [a, b]);

        // Each file holds its own session only.
        let a_only = SqliteJournal::open(&a_file).expect("open a");
        assert_eq!(a_only.head(&a.to_string()).expect("head"), Seq::new(3));
        assert_eq!(a_only.head(&b.to_string()).expect("head"), Seq::ZERO);
        assert_eq!(store.head(&b.to_string()).expect("head"), Seq::new(2));

        // One object store under the project, shared by every session.
        let objects = store.objects();
        assert_eq!(objects.root(), objects_dir(&tmp.project()));
        let put = objects
            .put(
                &MediaType::new("text/plain").expect("media type"),
                b"shared",
            )
            .expect("put");
        let reopened = open(&tmp.project());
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
        let tmp = TempDir::new();
        let project = tmp.project();
        let store = open(&project);

        assert_eq!(store.dir(), project);
        assert_eq!(store.sessions_dir(), sessions_dir(&project));
        assert_eq!(store.catalog_path(), catalog_file(&project));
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
        let tmp = TempDir::new();
        let store = open(&tmp.project());
        let (a, b) = two_sessions(&store);

        let records = store.catalog().sessions().expect("sessions");
        assert_eq!(records.len(), 2);
        let a_record = &records[0];
        assert_eq!(a_record.session_id, a);
        assert_eq!(a_record.file, session_file(&a));
        assert_eq!(a_record.head, Seq::new(3));
        assert_eq!(a_record.created_at, Some(Timestamp::from_millis(100)));
        assert_eq!(a_record.last_used_at, Some(Timestamp::from_millis(300)));
        assert_eq!(a_record.status.as_deref(), Some("handed_off"));
        assert_eq!(a_record.title.as_deref(), Some("first"));
        assert_eq!(a_record.working_dir.as_deref(), Some("/work"));

        assert_eq!(
            store.catalog().links_to(&a).expect("links to a"),
            [SessionLink {
                from: b,
                event_id: "e1".to_owned(),
                kind: LinkKind::ContinuedFrom,
                to: a,
            }]
        );
    }

    #[test]
    fn rebuilding_a_deleted_catalog_gives_an_equal_catalog() {
        let tmp = TempDir::new();
        let (sessions, links) = {
            let store = open(&tmp.project());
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
            let path = tmp.project().join(format!("{CATALOG_FILE}{suffix}"));
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => panic!("remove {path:?}: {err}"),
            }
        }

        let store = open(&tmp.project());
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
        let tmp = TempDir::new();
        let store = open(&tmp.project());
        let (a, _) = two_sessions(&store);
        let expected = store.catalog().sessions().expect("sessions");

        // Append behind the catalog's back, as a crash before the catalog
        // update would leave things.
        let file = store.session(&a).expect("session");
        file.append(
            &a.to_string(),
            Seq::new(3),
            &[event("e4", 400, "title:later")],
        )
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
        let tmp = TempDir::new();
        let (a, b) = {
            let store = open(&tmp.project());
            two_sessions(&store)
        };
        // Damage session `b`'s file. Locating either session must not open
        // it, and must not open `a`'s file to locate `a` either.
        fs::write(tmp.project().join(session_file(&b)), b"not a database").expect("damage b");

        let store = open(&tmp.project());
        assert_eq!(
            store.locate(&a).expect("locate a"),
            Some(tmp.project().join(session_file(&a)))
        );
        assert_eq!(
            store.locate(&b).expect("locate b"),
            Some(tmp.project().join(session_file(&b)))
        );
        assert!(store.open_sessions().is_empty(), "no session was opened");

        let ids = SequentialIdGen::new();
        let unknown: SessionId = (0..3).map(|_| ids.next_id()).last().expect("an id");
        assert!(unknown != a && unknown != b);
        assert_eq!(store.locate(&unknown).expect("locate unknown"), None);
    }

    #[test]
    fn reads_of_unknown_sessions_create_no_files() {
        let tmp = TempDir::new();
        let store = open(&tmp.project());
        let id: SessionId = SequentialIdGen::new().next_id();
        assert_eq!(store.head(&id.to_string()).expect("head"), Seq::ZERO);
        assert_eq!(store.read(&id.to_string(), Seq::ZERO).expect("read"), []);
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
    fn session_strings_must_be_session_ids() {
        let tmp = TempDir::new();
        let store = open(&tmp.project());
        for bad in ["../escape", "s", "scp_00000000000070008000000000000000"] {
            assert!(
                matches!(store.head(bad), Err(JournalError::InvalidSession(ref s)) if s == bad),
                "{bad}"
            );
            assert!(matches!(
                store.append(bad, Seq::ZERO, &[event("e1", 1, "")]),
                Err(JournalError::InvalidSession(_))
            ));
        }
        assert_eq!(store.session_ids().expect("ids"), []);
    }

    #[test]
    fn stray_files_in_the_sessions_directory_are_skipped() {
        let tmp = TempDir::new();
        let store = open(&tmp.project());
        let (a, b) = two_sessions(&store);
        fs::write(store.sessions_dir().join("notes.txt"), b"").expect("write");
        fs::write(store.sessions_dir().join("backup.db"), b"").expect("write");
        assert_eq!(store.session_ids().expect("ids"), [a, b]);
        store.rebuild_catalog().expect("rebuild");
        assert_eq!(store.catalog().sessions().expect("sessions").len(), 2);
    }

    #[test]
    fn an_append_inside_another_sessions_append_does_not_wait_on_it() {
        let tmp = TempDir::new();
        let store = open(&tmp.project());
        let ids = SequentialIdGen::new();
        let (a, b): (SessionId, SessionId) = (ids.next_id(), ids.next_id());

        // While `a`'s append transaction is open, `b` appends and commits on
        // its own. No transaction spans the two sessions.
        store
            .append_with(
                &a.to_string(),
                Seq::ZERO,
                &[event("e1", 1, "")],
                &mut |_, _| {
                    store
                        .append(&b.to_string(), Seq::ZERO, &[event("e1", 2, "")])
                        .map(|_| ())
                },
            )
            .expect("nested append");
        assert_eq!(store.head(&a.to_string()).expect("head a"), Seq::new(1));
        assert_eq!(store.head(&b.to_string()).expect("head b"), Seq::new(1));

        // `b` stands even when `a`'s append rolls back.
        let err = store
            .append_with(
                &a.to_string(),
                Seq::new(1),
                &[event("e2", 3, "")],
                &mut |_, _| {
                    store.append(&b.to_string(), Seq::new(1), &[event("e2", 4, "")])?;
                    Err(JournalError::Within("abandon".into()))
                },
            )
            .expect_err("a rolls back");
        assert!(matches!(err, JournalError::Within(_)));
        assert_eq!(store.head(&a.to_string()).expect("head a"), Seq::new(1));
        assert_eq!(store.head(&b.to_string()).expect("head b"), Seq::new(2));
        assert_eq!(
            store.catalog().indexed_head(&b).expect("indexed"),
            Seq::new(2)
        );
    }

    #[test]
    fn project_store_works_behind_the_journal_trait() {
        let tmp = TempDir::new();
        let journal: Box<dyn Journal> = Box::new(open(&tmp.project()));
        let id = SequentialIdGen::new().next_id::<SessionId>().to_string();
        journal
            .append(&id, Seq::ZERO, &[event("e1", 1, ""), event("e2", 2, "")])
            .expect("append");
        assert!(matches!(
            journal.append(&id, Seq::new(1), &[event("e3", 3, "")]),
            Err(JournalError::HeadMismatch { .. })
        ));
        let events = journal.read(&id, Seq::new(1)).expect("read");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, "e2");
        assert_eq!(events[0].session, id);
    }
}
