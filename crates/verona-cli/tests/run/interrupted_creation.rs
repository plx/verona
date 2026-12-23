//! Commands pass over the database that a killed process left behind when it
//! had not finished creating its session (#1326). They do without a catalog
//! that was left in the same way (#1346).
//!
//! A child process creates each database and dies in one of its own writes.
//! The shell gives it a file size limit, and the system kills a process that
//! writes past the limit.

use super::*;
use std::{fs, os::unix::process::ExitStatusExt, path::Path, sync::Arc};
use verona_model::session::{ProjectBasis, SessionProjectAssigned};
use verona_store::{
    catalog::ModelIndexer,
    layout::{ProjectStore, catalog_file},
    projections::open_read_only,
    schema::{StoreOptions, latest_version},
    sessions::SessionStart,
};

const PROJECT: &str = "VERONA_TEST_INTERRUPTED_PROJECT";
const SESSION: &str = "VERONA_TEST_INTERRUPTED_SESSION";
const SIGXFSZ: i32 = 25;

/// Runs only in the process that [`kill_creation`] starts.
#[test]
fn create_a_session_until_killed() {
    let Some(project) = std::env::var_os(PROJECT) else {
        return;
    };
    let session = std::env::var(SESSION).expect("a session ID");
    let store = ProjectStore::open(project, Arc::new(ModelIndexer)).expect("open the project");
    let start = SessionStart {
        project: SessionProjectAssigned {
            project_id: "one".into(),
            basis: ProjectBasis::Declared,
            source: None,
            working_directory: None,
        },
        config: Vec::new(),
        title: None,
    };
    store
        .create_session(session.parse().expect("a session ID"), start)
        .expect("create the session");
}

/// Creates `session` in a process that dies when it writes past `blocks`
/// blocks of a file. A block has 512 bytes in some shells and 1024 in others.
/// If the project has no catalog, the process dies while it creates that.
/// Otherwise the caller has the project open, so opening it there writes
/// nothing.
fn kill_creation(project: &Path, session: SessionId, blocks: u8) {
    let name = "interrupted_creation::create_a_session_until_killed";
    let killed = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "ulimit -c 0; ulimit -f {blocks}; exec \"$0\" --exact {name}"
        ))
        .arg(std::env::current_exe().expect("the test's own path"))
        .env(PROJECT, project)
        .env(SESSION, session.to_string())
        .output()
        .expect("start the creating process");
    assert_eq!(killed.status.signal(), Some(SIGXFSZ), "{killed:?}");
}

/// The contents of the session's database and of SQLite's files beside it.
/// Any reader can rebuild the `-shm` index.
fn files(database: &Path) -> [Option<Vec<u8>>; 3] {
    ["", "-journal", "-wal"].map(|suffix| {
        let mut path = database.as_os_str().to_owned();
        path.push(suffix);
        fs::read(path).ok()
    })
}

/// Kills the creation of four sessions, each one later than the one before,
/// and returns their databases.
fn interrupt_creations(store: &ProjectStore) -> [PathBuf; 4] {
    let killed_after = |blocks| {
        let session = SystemIdGen.next_id();
        kill_creation(store.dir(), session, blocks);
        (session, store.session_path(&session))
    };
    let (_, empty) = killed_after(0);
    assert_eq!(files(&empty)[0].as_deref(), Some(&[][..]));

    // SQLite has begun the first page and still has its rollback journal.
    let (_, first_page) = killed_after(1);
    let [_, journal, _] = files(&first_page);
    assert!(journal.is_some_and(|bytes| !bytes.is_empty()));

    let (_, no_tables) = killed_after(8);
    let [database, journal, wal] = files(&no_tables);
    assert_eq!(database.map(|bytes| bytes.len()), Some(4096));
    assert_eq!((journal, wal), (None, Some(Vec::new())));

    // A second process goes on with such a file and dies while it commits the
    // tables. A reader keeps the log's index in place, because the index is
    // larger than the limit.
    let (session, half_migrated) = killed_after(8);
    let reader = open_read_only(&half_migrated, &StoreOptions::default()).expect("open");
    let version = || -> i64 {
        reader
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read the schema version")
    };
    assert_eq!(version(), 0);
    kill_creation(store.dir(), session, 12);
    assert_eq!(version(), 0);
    drop(reader);
    let [_, _, wal] = files(&half_migrated);
    assert!(wal.is_some_and(|bytes| bytes.len() > 4096));

    [empty, first_page, no_tables, half_migrated]
}

/// A project with one finished session, and the model that it used.
async fn project_with_a_session() -> (Fixture, MockServer, ProjectStore) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(response(), "text/event-stream"))
        .mount(&server)
        .await;
    let fixture = Fixture::new();
    verona(&fixture, &server, RUN).await.expect("a first run");
    let mut projects = fs::read_dir(fixture.root.join("home/data/projects"))
        .expect("list the projects")
        .map(|project| project.expect("a project").path());
    let project = projects.next().expect("a project");
    let store = ProjectStore::open(project, Arc::new(ModelIndexer)).expect("open the project");
    (fixture, server, store)
}

const RUN: &[&str] = &["run", "-o", "json", "hello"];
const USAGE: &[&str] = &["usage", "--json"];
const USAGE_OF_ALL: &[&str] = &["usage", "--all", "--json"];
const LIST: &[&str] = &["sessions", "list", "--json"];
const INSPECT: &[&str] = &["inspect", "transitions", "--json"];
const RESUME: &[&str] = &["sessions", "resume", "--latest", "--prompt", "hi", "--json"];

/// The JSON that a command prints, or its error.
async fn verona(fixture: &Fixture, server: &MockServer, args: &[&str]) -> Result<Value, String> {
    let out = fixture
        .subcommand(&server.uri(), args[0])
        .args(&args[1..])
        .output()
        .await
        .expect("run verona");
    if out.status.success() {
        Ok(serde_json::from_slice(&out.stdout).expect("valid JSON output"))
    } else {
        Err(String::from_utf8(out.stderr).expect("UTF-8 error"))
    }
}

#[tokio::test]
async fn commands_pass_over_a_session_whose_creation_was_killed() {
    let (fixture, server, store) = project_with_a_session().await;
    let leftovers = interrupt_creations(&store);
    let before = leftovers.each_ref().map(|database| files(database));

    let verona = async |args| verona(&fixture, &server, args).await.expect("success");
    let session = verona(RUN).await["session"].clone();
    for usage in [USAGE, USAGE_OF_ALL] {
        assert_eq!(verona(usage).await["total"]["invocations"], 2);
    }
    let listed = verona(LIST).await;
    assert_eq!(listed.as_array().map(Vec::len), Some(2), "{listed}");
    assert_eq!(listed[0]["session"], session);
    assert_eq!(verona(INSPECT).await["session_id"], session);

    let after = leftovers.each_ref().map(|database| files(database));
    assert!(
        after == before,
        "a command changed a file that it passed over"
    );
}

#[tokio::test]
async fn commands_do_without_a_catalog_whose_creation_was_killed() {
    let (fixture, server, store) = project_with_a_session().await;
    let project = store.dir().to_owned();
    drop(store);
    let catalog = catalog_file(&project);
    let verona = async |args| verona(&fixture, &server, args).await.expect("success");
    for (blocks, next) in [(0, RUN), (1, RUN), (8, RESUME)] {
        let listed = verona(LIST).await;
        fs::remove_file(&catalog).expect("remove the catalog");
        kill_creation(&project, SystemIdGen.next_id(), blocks);
        let before = files(&catalog);
        let sizes = before.each_ref().map(|file| file.as_ref().map(Vec::len));
        match blocks {
            0 => assert_eq!(sizes[0], Some(0)),
            // The first page is unfinished, and the rollback journal is there.
            1 => assert!(sizes[1] > Some(0)),
            // The catalog has SQLite's header and no tables.
            _ => assert_eq!(sizes, [Some(4096), None, Some(0)]),
        }

        assert_eq!(verona(LIST).await, listed);
        assert_eq!(verona(INSPECT).await["session_id"], listed[0]["session"]);
        assert!(files(&catalog) == before, "a command changed the catalog");

        // The next process that writes creates the catalog in the same file.
        let session = verona(next).await["session"].clone();
        assert_eq!(verona(LIST).await[0]["session"], session);
        let store = ProjectStore::open(&project, Arc::new(ModelIndexer)).expect("open");
        let indexed = store.list_sessions().expect("read the catalog");
        assert_eq!(indexed.len(), 1);
        assert_eq!(session, indexed[0].session_id.to_string());
    }
}

#[tokio::test]
async fn commands_name_a_session_that_they_cannot_read() {
    let (fixture, server, store) = project_with_a_session().await;
    let unreadable: [fn(&Path); 2] = [
        |path| fs::write(path, "not a database").expect("write a file"),
        // Like an interrupted creation, a newer version can lack the `events`
        // table.
        |path| {
            let version = latest_version() + 1;
            rusqlite::Connection::open(path)
                .and_then(|conn| conn.execute_batch(&format!("PRAGMA user_version = {version}")))
                .expect("write a newer database");
        },
    ];
    for write in unreadable {
        let session: SessionId = SystemIdGen.next_id();
        let database = store.session_path(&session);
        write(&database);
        for args in [RUN, USAGE, USAGE_OF_ALL, LIST, INSPECT] {
            let error = verona(&fixture, &server, args).await.expect_err("refused");
            assert!(
                error.contains(&format!("reading session {session}")),
                "{error}"
            );
        }
        fs::remove_file(database).expect("remove the database");
    }
}
