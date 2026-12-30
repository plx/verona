//! A session's file that cannot be opened is an error, which gives the reason
//! and leaves out the path (#1400). Only a file that does not exist means that
//! the session was never created. The errors of the catalog and of the
//! project's directories leave out the path too (#1443).

#![cfg(test)]

use std::path::Path;

use verona_store::{
    catalog::Catalog,
    journal::SqliteJournal,
    projections,
    schema::{self, StoreOptions},
};
use verona_types::error::ErrorChain;

/// No test here takes permissions away, because root can open such a file.
/// SQLite refuses a file in a missing directory with the same code.
#[test]
fn an_opener_gives_the_reason_without_the_path() {
    type Opener = fn(&Path, &StoreOptions) -> Option<String>;
    fn shown<T, E: std::error::Error>(opened: Result<T, E>) -> Option<String> {
        opened
            .err()
            .map(|error| ErrorChain::new(&error).to_string())
    }

    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("missing/session.db");
    let preparing = "SQLite error while preparing the store database";
    let journal = "SQLite error in the journal";
    let projections = "SQLite error in the projections";
    let catalog = "SQLite error in the catalog";
    let openers: [(&str, Opener); 7] = [
        (preparing, |path, options| {
            shown(schema::open(path, options))
        }),
        (preparing, |path, _| shown(SqliteJournal::open(path))),
        (journal, |path, options| {
            shown(SqliteJournal::open_read_only(path, options))
        }),
        (journal, |path, options| {
            shown(SqliteJournal::open_if_created(path, options))
        }),
        (projections, |path, options| {
            shown(projections::open_read_only(path, options))
        }),
        (projections, |path, options| {
            shown(projections::open_if_created(path, options))
        }),
        (catalog, |path, options| shown(Catalog::open(path, options))),
    ];
    for (layer, open) in openers {
        assert_eq!(
            open(&database, &StoreOptions::default()),
            Some(format!(
                "{layer}: Error code 14: unable to open database file"
            ))
        );
    }
}

#[cfg(unix)]
#[expect(
    clippy::disallowed_methods,
    reason = "a test helper that ends at once, and no crate here makes a pipe on macOS"
)]
fn mkfifo(path: &Path) {
    let made = std::process::Command::new("mkfifo").arg(path).status();
    assert!(made.unwrap().success());
}

#[cfg(unix)]
#[test]
fn only_a_missing_file_means_that_a_session_was_never_created() {
    use std::{
        error::Error,
        fs::{self, File},
        io,
        os::unix::{fs::symlink, net::UnixListener},
        sync::Arc,
    };
    use verona_model::id::{IdGen, Seq, SessionId, SystemIdGen};
    use verona_store::{
        catalog::ModelIndexer,
        journal::{Journal, JournalError},
        layout::ProjectStore,
    };

    let dir = tempfile::tempdir().unwrap();
    let store = ProjectStore::open(dir.path().join("project"), Arc::new(ModelIndexer)).unwrap();
    let missing = |_: &Path| {};
    let link_to_nothing = |path: &Path| symlink("nothing", path).unwrap();
    let absent: [&dyn Fn(&Path); 2] = [&missing, &link_to_nothing];
    for place in absent {
        let session: SessionId = SystemIdGen.next_id();
        place(&store.session_path(&session));
        assert_eq!(store.head(&session).unwrap(), Seq::ZERO);
        assert_eq!(store.read(&session, Seq::ZERO).unwrap(), []);
        assert_eq!(store.catch_up(&session).unwrap(), Seq::ZERO);
    }
    store.sync_catalog().unwrap();
    store.rebuild_catalog().unwrap();

    // The system cannot say what is behind a link to itself.
    let link_to_itself = |path: &Path| symlink(path, path).unwrap();
    let directory = |path: &Path| fs::create_dir(path).unwrap();
    // Bound outside the project, because the system limits the length of a
    // socket's path.
    let bound = dir.path().join("socket");
    let _listener = UnixListener::bind(&bound).unwrap();
    let socket = |path: &Path| symlink(&bound, path).unwrap();
    // A test must not hang if the store opens the pipe. This keeps a writer,
    // which is what SQLite would wait for.
    let pipe = dir.path().join("pipe");
    mkfifo(&pipe);
    let _writer = File::options().read(true).write(true).open(&pipe).unwrap();
    let named_pipe = |path: &Path| symlink(&pipe, path).unwrap();
    let unreadable: [&dyn Fn(&Path); 4] = [&link_to_itself, &directory, &socket, &named_pipe];
    for place in unreadable {
        let session: SessionId = SystemIdGen.next_id();
        let path = store.session_path(&session);
        place(&path);
        let error = store.head(&session).unwrap_err();
        let shown = ErrorChain::new(&error).to_string();
        assert!(!shown.contains(dir.path().to_str().unwrap()), "{shown}");
        assert!(store.read(&session, Seq::ZERO).is_err());
        assert!(
            store
                .read_events_through(&session, Seq::ZERO, Seq::new(1))
                .is_err()
        );
        assert!(store.catch_up(&session).is_err());
        assert!(store.sync_catalog().is_err());
        assert!(store.rebuild_catalog().is_err());

        // Only the link to itself cannot be checked. The error then has the
        // system's own error as its source.
        let refused = fs::metadata(&path).err();
        if refused.is_none() {
            let reason = ": Error code 14: unable to open database file";
            assert!(shown.ends_with(reason), "{shown}");
        }
        assert_eq!(refused.is_some(), matches!(error, JournalError::Check(_)));
        let source = error.source().and_then(|e| e.downcast_ref::<io::Error>());
        assert_eq!(
            source.map(io::Error::raw_os_error),
            refused.as_ref().map(io::Error::raw_os_error)
        );
        fs::remove_file(&path)
            .or_else(|_| fs::remove_dir(&path))
            .unwrap();
    }
}

#[cfg(unix)]
#[test]
fn a_project_that_cannot_be_opened_gives_the_reason_without_the_path() {
    use std::{
        fs::{self, File},
        os::unix::{fs::symlink, net::UnixListener},
        path::PathBuf,
        sync::Arc,
    };
    use verona_store::{
        catalog::ModelIndexer,
        layout::{LayoutError, ProjectStore, catalog_file, objects_dir, sessions_dir},
    };

    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    let open = || ProjectStore::open(&project, Arc::new(ModelIndexer));
    let refused = |opened: Result<ProjectStore, LayoutError>| {
        let error = opened.expect_err("refused");
        let shown = ErrorChain::new(&error).to_string();
        assert!(!shown.contains(dir.path().to_str().unwrap()), "{shown}");
        let path = match error {
            LayoutError::Io { path, .. } => Some(path),
            LayoutError::Journal(_) | LayoutError::Catalog(_) => None,
        };
        (shown, path)
    };
    drop(open().unwrap());

    // The same places as in the test above, and for the same reasons.
    let bound = dir.path().join("socket");
    let _listener = UnixListener::bind(&bound).unwrap();
    let pipe = dir.path().join("pipe");
    mkfifo(&pipe);
    let _writer = File::options().read(true).write(true).open(&pipe).unwrap();
    let catalog = catalog_file(&project);
    for target in [&bound, &pipe, &project] {
        fs::remove_file(&catalog).unwrap();
        symlink(target, &catalog).unwrap();
        let reason = "SQLite error in the catalog: Error code 14: unable to open database file";
        assert_eq!(refused(open()), (reason.to_owned(), None));
    }
    fs::remove_file(&catalog).unwrap();
    drop(open().unwrap());

    // A file in the place of a directory stops root too.
    let blocked = |directory: PathBuf| {
        fs::remove_dir_all(&directory).unwrap();
        fs::write(&directory, "").unwrap();
        let (shown, path) = refused(open());
        let action = "cannot create a directory for the project's data: ";
        assert!(shown.starts_with(action), "{shown}");
        assert_eq!(path.as_ref(), Some(&directory));
        directory
    };
    fs::remove_file(blocked(objects_dir(&project))).unwrap();
    let sessions = blocked(sessions_dir(&project));
    let error = ProjectStore::session_ids_in(&project).unwrap_err();
    assert_eq!(
        ErrorChain::new(&error).to_string(),
        "cannot read the sessions directory: Not a directory (os error 20)"
    );
    assert!(matches!(error, LayoutError::Io { path, .. } if path == sessions));
}
