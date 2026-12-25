//! Commands pass over the database that a killed process left behind when it
//! had not finished creating its session (#1326). They do without a catalog
//! that was left in the same way (#1346). A command that is given such a
//! session says that it has no events (#1347). A command names the file or
//! directory of a project that it cannot open (#1443).
//!
//! A child process creates each database and dies in one of its own writes.
//! The shell gives it a file size limit, and the system kills a process that
//! writes past the limit.

use super::*;
use std::{
    fs,
    io::ErrorKind,
    os::unix::{fs::symlink, net::UnixListener, process::ExitStatusExt},
    path::Path,
    sync::Arc,
};
use verona_model::{
    id::{InvocationId, RevisionId},
    session::{ProjectBasis, SessionProjectAssigned},
};
use verona_store::{
    catalog::ModelIndexer,
    layout::{ProjectStore, catalog_file, sessions_dir},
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

/// The file with `suffix` that SQLite keeps beside `database`.
fn beside(database: &Path, suffix: &str) -> PathBuf {
    let mut path = database.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

/// The contents of the session's database and of SQLite's files beside it.
/// Any reader can rebuild the `-shm` index.
fn files(database: &Path) -> [Option<Vec<u8>>; 3] {
    ["", "-journal", "-wal"].map(|suffix| match fs::read(beside(database, suffix)) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => panic!("read a leftover {suffix:?}: {error}"),
    })
}

/// Whether a database and SQLite's files beside it have the sizes that a kill
/// after `blocks` blocks leaves.
fn is_left_after(blocks: u8, sizes: [Option<usize>; 3]) -> bool {
    match blocks {
        0 => sizes[0] == Some(0),
        // SQLite has begun the first page and still has its rollback journal.
        1 => sizes[1] > Some(0),
        // The database has SQLite's header and no tables.
        _ => sizes == [Some(4096), None, Some(0)],
    }
}

/// Repeats `kill`, which kills a creation after `blocks` blocks and returns
/// its database, until that has [the files](is_left_after) that it should.
///
/// Linux stops the thread that writes past the limit. On macOS the writer can
/// go on for a moment after the signal. SQLite then undoes the transaction, and
/// what is left is not what a kill at that write leaves.
fn kill_until_left(blocks: u8, mut kill: impl FnMut() -> PathBuf) -> PathBuf {
    let mut found = Vec::new();
    for _ in 0..10 {
        let database = kill();
        let sizes = files(&database).map(|file| file.map(|bytes| bytes.len()));
        if is_left_after(blocks, sizes) {
            return database;
        }
        found.push(sizes);
    }
    panic!("no kill after {blocks} blocks left the expected files, only {found:?}");
}

/// Kills the creation of four sessions, each one later than the one before,
/// and returns their databases.
fn interrupt_creations(store: &ProjectStore) -> [PathBuf; 4] {
    let killed_after = |blocks| {
        let mut session = SystemIdGen.next_id();
        let database = kill_until_left(blocks, || {
            session = SystemIdGen.next_id();
            kill_creation(store.dir(), session, blocks);
            store.session_path(&session)
        });
        (session, database)
    };
    let (_, empty) = killed_after(0);
    let (_, first_page) = killed_after(1);
    let (_, no_tables) = killed_after(8);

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

/// Runs each command that reads one session on `session`, and returns the
/// errors. Each one names the session and its file.
async fn errors_for(
    fixture: &Fixture,
    server: &MockServer,
    session: SessionId,
    database: &Path,
) -> Vec<String> {
    let invocation = SystemIdGen.next_id::<InvocationId>().to_string();
    let revision = SystemIdGen.next_id::<RevisionId>().to_string();
    let views: [&[&str]; 9] = [
        &["approval-shadow"],
        &["cache"],
        &["context"],
        &["decisions"],
        &["invocation", &invocation],
        &["scopes"],
        &["settings"],
        &["transitions"],
        &["diff", "revisions", &revision, &revision],
    ];
    let id = session.to_string();
    let mut commands = vec![vec!["sessions", "show", &id]];
    commands.extend(views.map(|view| [&["inspect", "--json", "--session", &id], view].concat()));
    let named = format!("reading session {session} from {}: ", database.display());
    let mut errors = Vec::new();
    for command in commands {
        let error = verona(fixture, server, &command)
            .await
            .expect_err("refused");
        assert!(error.contains(&named), "{command:?}: {error}");
        errors.push(error);
    }
    errors
}

#[tokio::test]
async fn a_command_for_one_session_says_that_a_killed_creation_left_no_events() {
    let (fixture, server, store) = project_with_a_session().await;
    let mut leftovers = interrupt_creations(&store).to_vec();
    // The process can also die after it created the tables.
    let with_tables = store.session_path(&SystemIdGen.next_id());
    drop(verona_store::journal::SqliteJournal::open(&with_tables).expect("create the tables"));
    leftovers.push(with_tables);
    // A reader can leave an empty log beside a database that has tables.
    let contents =
        |database: &Path| files(database).map(|file| file.filter(|bytes| !bytes.is_empty()));
    for database in leftovers {
        let session: SessionId = database
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| stem.parse().ok())
            .expect("a session ID");
        let before = contents(&database);
        for error in errors_for(&fixture, &server, session, &database).await {
            let ending = format!(": session {session} has no events\n");
            assert!(error.ends_with(&ending), "{error}");
        }
        let after = contents(&database);
        assert!(after == before, "a command changed {database:?}");
    }

    let unknown = SystemIdGen.next_id();
    let database = store.session_path(&unknown);
    for error in errors_for(&fixture, &server, unknown, &database).await {
        assert!(
            error.ends_with(": this project has no such session\n"),
            "{error}"
        );
    }
    assert!(!database.exists());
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
        kill_until_left(blocks, || {
            for file in ["", "-journal", "-wal"].map(|suffix| beside(&catalog, suffix)) {
                if file.exists() {
                    fs::remove_file(file).expect("remove a file of the catalog");
                }
            }
            kill_creation(&project, SystemIdGen.next_id(), blocks);
            catalog.clone()
        });
        let before = files(&catalog);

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
    let sockets = tempfile::tempdir().expect("create a directory");
    let socket = sockets.path().join("socket");
    let _listener = UnixListener::bind(&socket).expect("bind a socket");
    let unreadable: [&dyn Fn(&Path); 4] = [
        &|path| fs::write(path, "not a database").expect("write a file"),
        // Like an interrupted creation, a newer version can lack the `events`
        // table.
        &|path| {
            let version = latest_version() + 1;
            rusqlite::Connection::open(path)
                .and_then(|conn| conn.execute_batch(&format!("PRAGMA user_version = {version}")))
                .expect("write a newer database");
        },
        // The system refuses to open a socket, for root too.
        &|path| symlink(&socket, path).expect("link to the socket"),
        // It cannot say what is behind a link to itself.
        &|path| symlink(path, path).expect("write a link"),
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
        for error in errors_for(&fixture, &server, session, &database).await {
            assert!(!error.contains("has no events"), "{error}");
            // Only the command names the file, and the store does not.
            let path = database.display().to_string();
            assert_eq!(error.matches(&path).count(), 1, "{error}");
        }
        let id = session.to_string();
        let usage = ["usage", "--json", "--session", &id];
        let error = verona(&fixture, &server, &usage)
            .await
            .expect_err("refused");
        let named = format!("reading session {session} from {}: ", database.display());
        assert!(error.contains(&named), "{error}");
        fs::remove_file(database).expect("remove the database");
    }
}

#[tokio::test]
async fn commands_name_the_part_of_a_project_that_they_cannot_open() {
    let (fixture, server, store) = project_with_a_session().await;
    let project = store.dir().to_owned();
    let session = store.session_ids().expect("list the sessions")[0].to_string();
    drop(store);
    let resume = ["sessions", "resume", &session, "--prompt", "hi", "--json"];
    // Checks the error of a command. It has the path once, because the store
    // does not name it.
    let refused = async |args: &[&str], step: &str, path: &Path, reason: &str| {
        let error = verona(&fixture, &server, args).await.expect_err("refused");
        let expected = format!("{step} {}: ", path.display());
        assert!(error.contains(&expected), "{error}");
        assert!(error.contains(reason), "{error}");
        let named = path.display().to_string();
        assert_eq!(error.matches(&named).count(), 1, "{error}");
    };

    // The system refuses to open a socket, for root too.
    let sockets = tempfile::tempdir().expect("create a directory");
    let socket = sockets.path().join("socket");
    let _listener = UnixListener::bind(&socket).expect("bind a socket");
    let catalog = catalog_file(&project);
    fs::remove_file(&catalog).expect("remove the catalog");
    symlink(&socket, &catalog).expect("link to the socket");
    let reason = "SQLite error in the catalog: Error code 14: unable to open database file";
    for args in [RUN, &resume] {
        refused(args, "opening", &catalog, reason).await;
    }
    let reason = "Error code 14: unable to open database file";
    refused(LIST, "reading the catalog in", &project, reason).await;
    fs::remove_file(&catalog).expect("remove the link");

    // The system cannot say what is behind a link to itself.
    let reason = "Too many levels of symbolic links";
    symlink(&catalog, &catalog).expect("write a link");
    refused(LIST, "reading the catalog in", &project, reason).await;
    fs::remove_file(&catalog).expect("remove the link");

    // No process can open a directory for writing.
    let lock = project.join("session-start.lock");
    fs::remove_file(&lock).expect("remove the lock file");
    fs::create_dir(&lock).expect("create a directory");
    refused(RUN, "starting a session in", &project, "Is a directory").await;
    fs::remove_dir(&lock).expect("remove the directory");

    let sessions = sessions_dir(&project);
    fs::remove_dir_all(&sessions).expect("remove the sessions");
    fs::write(&sessions, "").expect("write a file in their place");
    for args in [USAGE, USAGE_OF_ALL, LIST] {
        let reason = "cannot read the sessions directory: Not a directory";
        refused(args, "reading", &sessions, reason).await;
    }
    let reason = "cannot create a directory for the project's data: ";
    refused(RUN, "opening", &sessions, reason).await;

    fs::remove_file(&sessions).expect("remove the file");
    symlink(&sessions, &sessions).expect("write a link");
    for args in [USAGE, USAGE_OF_ALL, LIST] {
        let reason = "Too many levels of symbolic links";
        refused(args, "reading", &sessions, reason).await;
    }
}
