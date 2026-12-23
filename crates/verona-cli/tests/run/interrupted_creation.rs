//! Commands pass over the database that a killed process left behind when it
//! had not finished creating its session (#1326).
//!
//! A child process creates each session and dies in one of its own writes.
//! The shell gives it a file size limit, and the system kills a process that
//! writes past the limit.

use super::*;
use std::{fs, io::ErrorKind, os::unix::process::ExitStatusExt, path::Path, sync::Arc};
use verona_model::session::{ProjectBasis, SessionProjectAssigned};
use verona_store::{
    catalog::ModelIndexer,
    layout::ProjectStore,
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
/// The caller has the project open, so opening it there writes nothing.
fn kill_creation(store: &ProjectStore, session: SessionId, blocks: u8) {
    let name = "interrupted_creation::create_a_session_until_killed";
    let killed = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "ulimit -c 0; ulimit -f {blocks}; exec \"$0\" --exact {name}"
        ))
        .arg(std::env::current_exe().expect("the test's own path"))
        .env(PROJECT, store.dir())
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
        match fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => panic!("read a leftover {suffix:?}: {error}"),
        }
    })
}

/// Kills creations at `blocks` until one leaves the files that `is_expected`
/// describes, and returns its session and database.
///
/// Linux stops the thread that writes past the limit. On macOS the writer can
/// go on for a moment after the signal. SQLite then undoes the transaction, and
/// what is left is not what a kill at that write leaves.
fn killed_after(
    store: &ProjectStore,
    blocks: u8,
    is_expected: impl Fn([Option<usize>; 3]) -> bool,
) -> (SessionId, PathBuf) {
    let mut found = Vec::new();
    for _ in 0..10 {
        let session = SystemIdGen.next_id();
        kill_creation(store, session, blocks);
        let database = store.session_path(&session);
        let lengths = files(&database).map(|file| file.map(|bytes| bytes.len()));
        if is_expected(lengths) {
            return (session, database);
        }
        found.push(lengths);
    }
    panic!("no kill at {blocks} blocks left the expected files, only {found:?}");
}

/// Kills the creation of four sessions, each one later than the one before,
/// and returns their databases.
fn interrupt_creations(store: &ProjectStore) -> [PathBuf; 4] {
    let (_, empty) = killed_after(store, 0, |[database, ..]| database == Some(0));

    // SQLite has begun the first page and still has its rollback journal.
    let (_, first_page) = killed_after(store, 1, |[_, journal, _]| {
        journal.is_some_and(|length| length > 0)
    });

    let header_only = [Some(4096), None, Some(0)];
    let (_, no_tables) = killed_after(store, 8, |left| left == header_only);

    // A second process goes on with such a file and dies while it commits the
    // tables. A reader keeps the log's index in place, because the index is
    // larger than the limit.
    let (session, half_migrated) = killed_after(store, 8, |left| left == header_only);
    let reader = open_read_only(&half_migrated, &StoreOptions::default()).expect("open");
    let version = || -> i64 {
        reader
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read the schema version")
    };
    assert_eq!(version(), 0);
    kill_creation(store, session, 12);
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
