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

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use rusqlite_migration::{M, Migrations};
use verona_types::error::ForeignError;

/// How long a connection waits for another connection's lock before giving
/// up with `SQLITE_BUSY`, unless [`StoreOptions::busy_timeout`] says
/// otherwise.
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The schema migrations, in the order they apply. Append new migrations to
/// the end. Never edit or reorder one that has shipped.
const MIGRATIONS: &[M<'static>] = &[M::up(include_str!("../migrations/0001_events.sql"))];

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

/// The store's schema migrations, in order.
#[must_use]
pub fn migrations() -> Migrations<'static> {
    Migrations::from_slice(MIGRATIONS)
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
    let mut conn = Connection::open(path)?;
    prepare(&mut conn, options)?;
    Ok(conn)
}

pub(crate) fn open_read_only(path: &Path, options: &StoreOptions) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(options.busy_timeout)?;
    conn.pragma_update(None, "query_only", true)?;
    Ok(conn)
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
/// on a database that is already up to date.
///
/// # Errors
///
/// Returns [`SchemaError`] if a pragma cannot be set, WAL cannot be enabled on
/// a file-backed database, or a migration fails.
pub fn prepare(conn: &mut Connection, options: &StoreOptions) -> Result<(), SchemaError> {
    configure(conn, options)?;
    migrations().to_latest(conn)?;
    Ok(())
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
    let mode: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    let mode = mode.to_ascii_lowercase();
    if mode != "wal" && mode != "memory" {
        return Err(SchemaError::JournalMode(mode));
    }
    conn.pragma_update(None, "synchronous", "FULL")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_are_valid() {
        migrations().validate().expect("migrations validate");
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

    #[test]
    fn prepare_is_idempotent() {
        let mut conn = open_in_memory(&StoreOptions::default()).expect("open");
        prepare(&mut conn, &StoreOptions::default()).expect("prepare again");
    }
}
