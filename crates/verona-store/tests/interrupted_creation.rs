//! Scans pass over a session database that was never created in full, and
//! over no other one (#1326). The CLI's tests kill a real creation.

#![cfg(test)]

use std::{fs, path::Path, path::PathBuf, sync::Arc};

use rusqlite::Connection;
use verona_model::{
    id::{IdGen, Seq, SessionId, SystemIdGen},
    session::{ProjectBasis, SessionProjectAssigned},
};
use verona_store::{
    catalog::ModelIndexer,
    journal::{Journal, SqliteJournal},
    layout::ProjectStore,
    projections,
    schema::{self, StoreOptions, latest_version},
    search::ArchiveQuery,
    sessions::SessionStart,
};
use verona_types::error::ErrorChain;

const MIGRATION: &str = include_str!("../migrations/0001_events.sql");

fn project(dir: &tempfile::TempDir) -> ProjectStore {
    ProjectStore::open(dir.path(), Arc::new(ModelIndexer)).unwrap()
}

fn create(store: &ProjectStore, session: SessionId) {
    let start = SessionStart {
        project: SessionProjectAssigned {
            project_id: "one".into(),
            basis: ProjectBasis::Declared,
            source: None,
            working_directory: None,
        },
        config: Vec::new(),
        title: Some("Build".into()),
    };
    store.create_session(session, start).unwrap();
}

/// The database and the files that SQLite keeps beside it. Any reader can
/// rebuild the `-shm` index.
fn files(database: &Path) -> [PathBuf; 3] {
    ["", "-journal", "-wal"].map(|suffix| {
        let mut path = database.as_os_str().to_owned();
        path.push(suffix);
        path.into()
    })
}

type Steps = fn(&Connection);

/// Writes to `database` what a process leaves if it is killed after `steps`.
fn leave(database: &Path, steps: impl FnOnce(&Connection)) {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live.db");
    let conn = Connection::open(&live).unwrap();
    steps(&conn);
    for (from, to) in files(&live).iter().zip(files(database)) {
        if from.exists() {
            fs::copy(from, to).unwrap();
        }
    }
}

fn configure(conn: &Connection) {
    schema::configure(conn, &StoreOptions::default()).unwrap();
}

fn set_version(conn: &Connection, version: usize) {
    conn.execute_batch(&format!("PRAGMA user_version = {version}"))
        .unwrap();
}

/// Runs `sql` in a transaction and writes its pages without committing.
fn begin(conn: &Connection, sql: &str) {
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    conn.execute_batch(sql).unwrap();
    conn.cache_flush().unwrap();
}

/// Whether both openers find a session in `database`. They must agree.
fn created(database: &Path) -> Result<bool, String> {
    let options = StoreOptions::default();
    let journal = SqliteJournal::open_if_created(database, &options);
    let conn = projections::open_if_created(database, &options);
    match (journal, conn) {
        (Ok(journal), Ok(conn)) => {
            assert_eq!(journal.is_some(), conn.is_some());
            Ok(conn.is_some())
        }
        (Err(error), Err(_)) => Err(ErrorChain::new(&error).to_string()),
        (journal, conn) => panic!("the openers disagree: {journal:?}, {conn:?}"),
    }
}

#[test]
fn scans_leave_a_file_whose_creation_was_interrupted_as_it_is() {
    // With each stop, which of the three files have contents.
    let leftovers: [(&str, [bool; 3], Steps); 4] = [
        ("an empty file", [false, false, false], |_| {}),
        // The file has pages, and a rollback journal that takes them back.
        (
            "an unfinished first transaction",
            [true, true, false],
            |conn| {
                begin(conn, "CREATE TABLE unfinished (id INTEGER)");
            },
        ),
        ("no tables", [true, false, false], |conn| {
            configure(conn);
            // The first read creates the write-ahead log, and a scan would.
            conn.execute_batch("SELECT 1 FROM sqlite_schema").unwrap();
        }),
        ("half a migration", [true, false, true], |conn| {
            configure(conn);
            begin(conn, MIGRATION);
            set_version(conn, latest_version());
        }),
    ];
    let dir = tempfile::tempdir().unwrap();
    let store = project(&dir);
    let mut sessions = vec![SystemIdGen.next_id()];
    create(&store, sessions[0]);
    for (name, filled, steps) in leftovers {
        let session = SystemIdGen.next_id();
        let database = store.session_path(&session);
        leave(&database, steps);
        let contents = || files(&database).map(|file| fs::read(file).ok());
        let before = contents();
        let sizes = before.each_ref().map(|file| file.as_ref().map(Vec::len));
        assert_eq!(sizes.map(|size| size > Some(0)), filled, "{name}");

        // A new store has no session open.
        let store = project(&dir);
        assert_eq!(created(&database), Ok(false), "{name}");
        store.sync_catalog().unwrap();
        store.rebuild_catalog().unwrap();
        let found = store.search(&ArchiveQuery::new("Build")).unwrap();
        assert_eq!(found.incomplete_events, 0, "{name}");
        assert_eq!(store.head(&session).unwrap(), Seq::ZERO, "{name}");
        assert_eq!(store.list_sessions().unwrap().len(), sessions.len());
        assert!(contents() == before, "{name}: a scan changed the file");

        // The session can still be created there, as for a child session,
        // whose parent has recorded the ID.
        create(&store, session);
        sessions.push(session);
        assert_eq!(created(&database), Ok(true), "{name}");
        assert_eq!(store.list_sessions().unwrap().len(), sessions.len());
    }
}

#[test]
fn any_other_database_is_not_passed_over() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, steps: Steps| {
        let database = dir.path().join(name);
        leave(&database, steps);
        database
    };

    // The process was killed before the first event.
    let migrated = dir.path().join("migrated.db");
    drop(schema::open(&migrated, &StoreOptions::default()).unwrap());
    assert_eq!(created(&migrated), Ok(true));

    // Verona sets the version with the tables, so this is not its work.
    let without_version = write("no-version.db", |conn| {
        conn.execute_batch(MIGRATION).unwrap();
    });
    assert_eq!(created(&without_version), Ok(true));

    // This interrupted transaction was not the first.
    let changed = write("changed.db", |conn| {
        conn.execute_batch(MIGRATION).unwrap();
        set_version(conn, latest_version());
        begin(conn, "CREATE TABLE more (id INTEGER)");
    });
    let error = created(&changed).unwrap_err();
    assert!(error.contains("readonly database"), "{error}");

    let damaged = dir.path().join("damaged.db");
    fs::write(&damaged, "not a database").unwrap();
    let error = created(&damaged).unwrap_err();
    assert!(error.contains("file is not a database"), "{error}");
}

#[test]
fn a_newer_version_without_an_events_table_is_still_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let store = project(&dir);
    let database = store.session_path(&SystemIdGen.next_id());
    leave(&database, |conn| set_version(conn, latest_version() + 1));
    assert_eq!(created(&database), Ok(true));
    for failed in [store.sync_catalog(), store.rebuild_catalog()] {
        let error = ErrorChain::new(&failed.unwrap_err()).to_string();
        assert!(
            error.contains("migration number that is too high"),
            "{error}"
        );
    }
}

#[test]
fn scans_do_not_disturb_a_creation_in_progress() {
    let dir = tempfile::tempdir().unwrap();
    let store = project(&dir);
    let session = SystemIdGen.next_id();
    let database = store.session_path(&session);
    let scan = || {
        assert_eq!(created(&database), Ok(false));
        store.sync_catalog().unwrap();
        store.rebuild_catalog().unwrap();
        store.search(&ArchiveQuery::new("Build")).unwrap();
    };

    let mut creator = Connection::open(&database).unwrap();
    scan();
    creator.execute_batch("BEGIN IMMEDIATE").unwrap();
    scan();
    creator.execute_batch("ROLLBACK").unwrap();
    configure(&creator);
    scan();
    begin(&creator, "CREATE TABLE unfinished (id INTEGER)");
    scan();
    creator.execute_batch("ROLLBACK").unwrap();
    schema::prepare(&mut creator, &StoreOptions::default()).unwrap();
    drop(creator);
    create(&store, session);
    assert_eq!(store.list_sessions().unwrap()[0].session_id, session);
}
