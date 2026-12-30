//! Connection setup and schema migrations for the store's SQLite database.
//!
//! Owned by #70: SQLite journal: append-only events with expected-head checks.
//!
//! Every connection the store opens goes through [`prepare`], which sets the
//! pragmas the journal relies on and brings the schema up to date:
//!
//! - WAL journaling, so readers do not block the single writer. In-memory
//!   databases cannot use WAL and keep SQLite's `memory` mode.
//! - `synchronous = FULL`, so a committed append survives power loss.
//! - Foreign keys on.
//! - Recursive triggers on, so a row that `INSERT OR REPLACE` deletes fires
//!   delete triggers. Without it, REPLACE would bypass the journal's
//!   append-only triggers.
//! - A busy timeout, so a writer waits for another connection's transaction
//!   instead of failing at once.
//!
//! Migrations live in `migrations/` at the crate root, one SQL file per
//! version, and are applied in order. SQLite's `user_version` records how far
//! a database has been migrated.
//!
//! # A creation that stops halfway
//!
//! [`open`] creates a session's file, switches it to WAL and then migrates
//! it, all before the first event. All pending migrations and the new
//! `user_version` commit in one transaction. So a process that is killed on
//! the way leaves one of these at version 0, without tables:
//!
//! - an empty file
//! - a file whose first page is not finished, with the rollback journal that
//!   SQLite uses until the switch to WAL
//! - a file with only SQLite's header, and an empty write-ahead log or one
//!   that ends before the migration's commit
//!
//! No accepted event can be in such a file. `open_if_created` recognizes it,
//! and every scan of a project's sessions passes over it (#1326). A project's
//! catalog is created in the same way, and one without tables lists nothing.
//!
//! # Several processes that open one database
//!
//! Two processes can open the same new database at once, or one that needs a
//! migration. SQLite's write lock puts them in order (#1346):
//!
//! - [`configure`] switches a new database to WAL. If another process is
//!   doing that, it waits and then finds it done.
//! - `migrate` reads the version and runs the migrations in one write
//!   transaction, so each migration runs once.
//!
//! The lock ends with the process that holds it, and SQLite undoes what that
//! process did not commit. So a killed process never blocks the next one.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode, OpenFlags, TransactionBehavior, ffi};
use rusqlite_migration::{M, Migrations};
use verona_types::error::ForeignError;

/// How long a connection waits for another connection's lock before giving
/// up with `SQLITE_BUSY`, unless [`StoreOptions::busy_timeout`] says
/// otherwise.
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The SQL of the schema migrations, in the order they apply. Append new
/// migrations to the end. Never edit or reorder one that has shipped.
const MIGRATIONS: &[&str] = &[include_str!("../migrations/0001_events.sql")];

/// Settings for opening a store database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreOptions {
    /// How long to wait for a lock held by another connection.
    pub busy_timeout: Duration,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            busy_timeout: DEFAULT_BUSY_TIMEOUT,
        }
    }
}

/// An error while opening, configuring, or migrating a store database.
#[derive(Debug, thiserror::Error)]
pub enum SchemaError {
    /// SQLite rejected a statement or could not open the database.
    #[error("SQLite error while preparing the store database")]
    Sqlite(#[source] ForeignError<rusqlite::Error>),

    /// A migration failed, or the database's schema version is unknown.
    #[error("store schema migration failed")]
    Migration(#[source] ForeignError<rusqlite_migration::Error>),

    /// SQLite did not switch a file-backed database to WAL journaling.
    #[error("SQLite kept journal mode `{0}` instead of switching to WAL")]
    JournalMode(String),
}

impl From<rusqlite::Error> for SchemaError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error.into())
    }
}

impl From<rusqlite_migration::Error> for SchemaError {
    fn from(error: rusqlite_migration::Error) -> Self {
        Self::Migration(error.into())
    }
}

/// The schema version a fully migrated database has.
#[must_use]
pub fn latest_version() -> usize {
    MIGRATIONS.len()
}

/// Opens (creating if needed) the store database at `path` and prepares it
/// with [`prepare`].
///
/// # Errors
///
/// Returns [`SchemaError`] if the file cannot be opened, a pragma cannot be
/// set, or a migration fails.
pub fn open(path: &Path, options: &StoreOptions) -> Result<Connection, SchemaError> {
    let mut conn = connect(path, OpenFlags::default())?;
    prepare(&mut conn, options)?;
    Ok(conn)
}

/// Opens the database file at `path`. An error does not name the file.
///
/// A client of `verona serve` sees the error and must not see the path. A
/// caller that may show the path adds it. If SQLite cannot open the file,
/// `rusqlite` writes the path into the message. The rest of that message only
/// repeats the description of the result code, so this keeps the code alone.
///
/// Anything but a regular file is refused with the code that SQLite has for a
/// socket. SQLite would wait for a writer before it opens a named pipe, and
/// the caller would hang.
pub(crate) fn connect(path: &Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    // If the file cannot be checked, SQLite creates it or says what is wrong.
    if path.metadata().is_ok_and(|file| !file.is_file()) {
        let refused = ffi::Error::new(ffi::SQLITE_CANTOPEN);
        return Err(rusqlite::Error::SqliteFailure(refused, None));
    }
    Connection::open_with_flags(path, flags).map_err(|error| match error {
        rusqlite::Error::SqliteFailure(code, _) => rusqlite::Error::SqliteFailure(code, None),
        other => other,
    })
}

pub(crate) fn open_read_only(path: &Path, options: &StoreOptions) -> rusqlite::Result<Connection> {
    let conn = connect(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(options.busy_timeout)?;
    conn.pragma_update(None, "query_only", true)?;
    Ok(conn)
}

/// How many times [`open_if_created`] looks at a database if another process
/// changes its rollback journal in the meantime. That process goes on to
/// create the session, so a second look almost always decides.
const LOOKS: usize = 3;

/// Opens the session database at `path` with [`open_read_only`], or returns
/// `None` if no session was ever created in it. The module documentation
/// lists what an interrupted creation leaves. For a project's catalog, `None`
/// means that nothing was ever indexed in it.
///
/// Only a database at version 0 without tables counts. Any other one is
/// opened, so that reading it shows what is wrong with it.
///
/// This leaves the files as they are, because another process may be
/// creating the database now.
pub(crate) fn open_if_created(
    path: &Path,
    options: &StoreOptions,
) -> rusqlite::Result<Option<Connection>> {
    look_for_session(path, options, pages_to_restore)
}

/// [`open_if_created`] with the function that reads the rollback journal, so
/// that a test can do there what another process can do at that moment.
fn look_for_session(
    path: &Path,
    options: &StoreOptions,
    pages_to_restore: impl Fn(&Path) -> io::Result<u32>,
) -> rusqlite::Result<Option<Connection>> {
    let mut look = 1;
    loop {
        let conn = open_read_only(path, options)?;
        let never_migrated = conn.query_row(
            "SELECT user_version = 0 AND NOT EXISTS (SELECT 1 FROM sqlite_schema)
             FROM pragma_user_version",
            [],
            |row| row.get(0),
        );
        let error = match never_migrated {
            Ok(true) => return Ok(None),
            Ok(false) => return Ok(Some(conn)),
            Err(error) if needs_rollback(&error) => error,
            Err(error) => return Err(error),
        };
        match pages_to_restore(path) {
            // The interrupted transaction was the first one.
            Ok(0) => return Ok(None),
            // SQLite has just seen this journal. If it is gone or has no
            // header, another process has undone the transaction since, and
            // the database itself now shows what it holds.
            Err(_) if look < LOOKS => look += 1,
            Ok(_) | Err(_) => return Err(error),
        }
    }
}

/// Whether a read failed because SQLite must first undo an interrupted
/// transaction from a rollback journal, which a read-only connection cannot
/// do.
fn needs_rollback(error: &rusqlite::Error) -> bool {
    error
        .sqlite_error()
        .is_some_and(|error| error.extended_code == ffi::SQLITE_READONLY_ROLLBACK)
}

/// The size, in pages, to which the rollback journal of the database at
/// `path` takes it back.
fn pages_to_restore(path: &Path) -> io::Result<u32> {
    // The journal's header holds the size at offset 16
    // (https://www.sqlite.org/fileformat2.html#the_rollback_journal).
    let mut before = [0; 16];
    let mut pages = [0; 4];
    let mut journal = path.as_os_str().to_owned();
    journal.push("-journal");
    let mut journal = File::open(journal)?;
    journal.read_exact(&mut before)?;
    journal.read_exact(&mut pages)?;
    Ok(u32::from_be_bytes(pages))
}

/// Opens a private in-memory store database, prepared with [`prepare`]. It
/// disappears when the connection closes, so it suits tests and scratch use.
///
/// # Errors
///
/// Returns [`SchemaError`] if a pragma cannot be set or a migration fails.
pub fn open_in_memory(options: &StoreOptions) -> Result<Connection, SchemaError> {
    let mut conn = Connection::open_in_memory()?;
    prepare(&mut conn, options)?;
    Ok(conn)
}

/// Configures `conn` for the store and migrates it to the latest schema.
///
/// Call this once on every new connection before using it. It is safe to call
/// on a database that is already up to date, or that another process is
/// preparing at the same time.
///
/// # Errors
///
/// Returns [`SchemaError`] if a pragma cannot be set, WAL cannot be enabled on
/// a file-backed database, or a migration fails.
pub fn prepare(conn: &mut Connection, options: &StoreOptions) -> Result<(), SchemaError> {
    configure(conn, options)?;
    migrate(conn, MIGRATIONS)?;
    Ok(())
}

/// Runs the migrations that the database of `conn` still needs.
/// `migrations` holds the SQL that leads to each version, in order.
///
/// [`Migrations::to_latest`] reads the version before its transaction starts,
/// so it can run a migration that another process has just run. This reads
/// the version again under the write lock, which it waits for as long as the
/// connection's busy timeout allows.
///
/// # Errors
///
/// Returns an error if a migration fails, if the wait takes too long, or if
/// the database has a later version than the last of `migrations`.
pub(crate) fn migrate(
    conn: &mut Connection,
    migrations: &[&str],
) -> Result<(), rusqlite_migration::Error> {
    let known: Migrations<'_> = migrations.iter().map(|sql| M::up(sql)).collect();
    if known.pending_migrations(conn)? > 0 {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let done = usize::from(known.current_version(&tx)?);
        for (version, sql) in (1_i64..).zip(migrations).skip(done) {
            tx.execute_batch(sql)
                .map_err(|error| rusqlite_migration::Error::with_sql(error, sql))?;
            tx.pragma_update(None, "user_version", version)?;
        }
        tx.commit()?;
    }
    // Nothing is left to run, so this only refuses a later version.
    known.to_latest(conn)
}

/// Sets the pragmas the module documentation lists, without migrating.
///
/// [`prepare`] calls this for journal databases. Other store databases with
/// their own migrations, such as the project catalog, call it directly.
///
/// # Errors
///
/// Returns [`SchemaError`] if a pragma cannot be set or WAL cannot be enabled
/// on a file-backed database.
pub fn configure(conn: &Connection, options: &StoreOptions) -> Result<(), SchemaError> {
    conn.busy_timeout(options.busy_timeout)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.pragma_update(None, "recursive_triggers", true)?;
    let mode = switch_to_wal(conn, options.busy_timeout)?.to_ascii_lowercase();
    if mode != "wal" && mode != "memory" {
        return Err(SchemaError::JournalMode(mode));
    }
    conn.pragma_update(None, "synchronous", "FULL")?;
    Ok(())
}

/// Switches the database of `conn` to WAL, unless it is in that mode already,
/// and returns the mode that it then has.
///
/// The busy timeout does not cover this. The switch reads the database before
/// it takes the write lock, and SQLite does not let a reader wait for that
/// lock, because two of them could wait for each other
/// (<https://www.sqlite.org/c3ref/busy_handler.html>). So the switch fails at
/// once while another process is making its own. This then waits for that
/// process in a transaction that takes the lock first, and tries again.
#[expect(
    clippy::disallowed_methods,
    reason = "the deadline bounds a real wait, on a blocking thread, for another connection's SQLite lock, as the busy timeout does"
)]
fn switch_to_wal(conn: &Connection, busy_timeout: Duration) -> rusqlite::Result<String> {
    let deadline = Instant::now() + busy_timeout;
    loop {
        let mode = conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0));
        match mode {
            Err(error)
                if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                    && Instant::now() < deadline =>
            {
                conn.execute_batch("BEGIN IMMEDIATE; ROLLBACK")?;
            }
            mode => return mode,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_are_valid() {
        let mut conn = Connection::open_in_memory().expect("open");
        migrate(&mut conn, MIGRATIONS).expect("migrations run");
    }

    #[test]
    fn prepare_sets_pragmas_and_migrates() {
        let conn = open_in_memory(&StoreOptions::default()).expect("open");
        let foreign_keys: bool = conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .expect("foreign_keys");
        assert!(foreign_keys);
        let recursive_triggers: bool = conn
            .pragma_query_value(None, "recursive_triggers", |row| row.get(0))
            .expect("recursive_triggers");
        assert!(recursive_triggers);
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("user_version");
        assert_eq!(usize::try_from(version).ok(), Some(latest_version()));
    }

    /// Leaves an unfinished first transaction at `path`, as a killed process
    /// does.
    fn leave_first_transaction(path: &Path) {
        let dir = tempfile::tempdir().expect("create temp dir");
        let live = dir.path().join("live.db");
        let conn = Connection::open(&live).expect("open");
        conn.execute_batch("BEGIN IMMEDIATE; CREATE TABLE unfinished (id INTEGER)")
            .expect("begin");
        conn.cache_flush().expect("write the pages");
        std::fs::copy(&live, path).expect("copy the database");
        std::fs::copy(live.with_extension("db-journal"), journal_of(path))
            .expect("copy the journal");
    }

    fn journal_of(path: &Path) -> std::path::PathBuf {
        path.with_extension("db-journal")
    }

    /// No thread can hit this moment reliably, so the test acts for the other
    /// process between SQLite's look at the journal and ours.
    #[test]
    fn a_scan_looks_again_if_another_process_changes_the_rollback_journal() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("session.db");
        let options = StoreOptions::default();
        let scan = |other_process: &dyn Fn()| {
            leave_first_transaction(&path);
            look_for_session(&path, &options, |path| {
                other_process();
                pages_to_restore(path)
            })
            .map(|conn| conn.is_some())
        };

        // It has undone the transaction and begun its own, whose journal is
        // still empty.
        let begun = scan(&|| {
            for file in [&path, &journal_of(&path)] {
                File::create(file).expect("empty the file");
            }
        });
        assert_eq!(begun, Ok(false));
        // It has gone on to migrate the database.
        assert_eq!(
            scan(&|| drop(open(&path, &options).expect("create"))),
            Ok(true)
        );
    }

    #[test]
    fn a_rollback_journal_that_stays_without_a_header_is_an_error() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("session.db");
        drop(open(&path, &StoreOptions::default()).expect("create"));
        std::fs::write(journal_of(&path), "damaged").expect("write a journal");
        let error = open_if_created(&path, &StoreOptions::default()).expect_err("refused");
        assert!(needs_rollback(&error), "{error}");
    }

    #[test]
    fn prepare_is_idempotent() {
        let mut conn = open_in_memory(&StoreOptions::default()).expect("open");
        prepare(&mut conn, &StoreOptions::default()).expect("prepare again");
    }

    /// Three versions of a database. The second migration would succeed if it
    /// ran again, and leave a wrong count.
    const VERSIONS: [&str; 3] = [
        "CREATE TABLE runs (count INTEGER); INSERT INTO runs VALUES (0)",
        "UPDATE runs SET count = count + 1",
        "CREATE TABLE newest (id INTEGER)",
    ];

    /// Has `other` commit its open transaction as soon as `conn` waits for it,
    /// as another process does that is a little ahead. SQLite's locks treat two
    /// connections in one process as they treat two processes.
    fn commit_when_awaited(conn: &mut Connection, other: Connection) {
        let mut other = Some(other);
        conn.busy_handler(Some(move |_| {
            other
                .take()
                .is_some_and(|other| other.execute_batch("COMMIT").is_ok())
        }))
        .expect("set the busy handler");
    }

    /// Migrates a database from version `from` to version 2 while another
    /// process is taking it to version `to`. Returns the result, the version
    /// and how often the second migration has run.
    fn migrate_behind_another_process(
        from: usize,
        to: usize,
    ) -> (Result<(), rusqlite_migration::Error>, i64, i64) {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("shared.db");
        let open = || {
            let conn = Connection::open(&path).expect("open");
            configure(&conn, &StoreOptions::default()).expect("configure");
            conn
        };
        let mut conn = open();
        if from > 0 {
            migrate(&mut conn, &VERSIONS[..from]).expect("create an older database");
        }
        let other = open();
        other.execute_batch("BEGIN IMMEDIATE").expect("begin");
        for sql in &VERSIONS[from..to] {
            other.execute_batch(sql).expect("migrate");
        }
        other
            .execute_batch(&format!("PRAGMA user_version = {to}"))
            .expect("set the version");
        commit_when_awaited(&mut conn, other);

        let migrated = migrate(&mut conn, &VERSIONS[..2]);
        let version = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read the version");
        let count = conn
            .query_row("SELECT count FROM runs", [], |row| row.get(0))
            .expect("read the count");
        (migrated, version, count)
    }

    #[test]
    fn a_migration_that_another_process_has_just_run_does_not_run_again() {
        for from in [0, 1] {
            assert_eq!(migrate_behind_another_process(from, 2), (Ok(()), 2, 1));
        }
        // The other process knows fewer versions than this one.
        assert_eq!(migrate_behind_another_process(0, 1), (Ok(()), 2, 1));
    }

    #[test]
    fn a_later_version_that_another_process_has_just_reached_is_refused() {
        let refused = rusqlite_migration::Error::MigrationDefinition(
            rusqlite_migration::MigrationDefinitionError::DatabaseTooFarAhead,
        );
        assert_eq!(migrate_behind_another_process(1, 3), (Err(refused), 3, 1));
    }

    #[test]
    fn a_switch_to_wal_waits_for_another_process() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("new.db");
        let other = Connection::open(&path).expect("open");
        other.execute_batch("BEGIN IMMEDIATE").expect("begin");
        let mut conn = Connection::open(&path).expect("open");
        commit_when_awaited(&mut conn, other);
        let mode = switch_to_wal(&conn, DEFAULT_BUSY_TIMEOUT);
        assert_eq!(mode.as_deref(), Ok("wal"));
    }

    #[test]
    fn a_wait_for_another_process_ends_at_the_busy_timeout() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("held.db");
        let options = StoreOptions {
            busy_timeout: Duration::from_millis(10),
        };
        let other = Connection::open(&path).expect("open");
        let refused = || {
            other.execute_batch("BEGIN IMMEDIATE").expect("begin");
            let error = open(&path, &options).expect_err("refused");
            other.execute_batch("ROLLBACK").expect("roll back");
            verona_types::error::ErrorChain::new(&error).to_string()
        };
        let switching = refused();
        assert!(switching.contains("database is locked"), "{switching}");
        configure(&other, &options).expect("configure");
        let migrating = refused();
        assert!(migrating.contains("database is locked"), "{migrating}");
        assert!(migrating.contains("schema migration"), "{migrating}");
        drop(open(&path, &options).expect("open after the other process"));
    }
}
