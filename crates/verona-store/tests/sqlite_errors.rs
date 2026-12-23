//! Every store error shows a SQLite failure and its causes once (#938).

#![cfg(test)]

use std::error::Error;
use std::ffi::CString;

use rusqlite::{Connection, ffi, types::Type};
use verona_store::{
    catalog::{Catalog, CatalogError},
    journal::JournalError,
    projections::ProjectionError,
    schema::{self, SchemaError, StoreOptions},
    search::SearchError,
};
use verona_types::error::ErrorChain;

fn chain(error: impl Error) -> String {
    ErrorChain::new(&error).to_string()
}

/// Asserts the text of the error that `fail` returns, with its causes, in
/// each of the store's errors.
#[track_caller]
fn assert_shown(fail: impl Fn() -> rusqlite::Error, expected: &str) {
    let shown = [
        chain(SchemaError::from(fail())),
        chain(JournalError::from(fail())),
        chain(CatalogError::from(fail())),
        chain(ProjectionError::from(fail())),
        chain(SearchError::from(fail())),
    ];
    let prefixes = [
        "SQLite error while preparing the store database: ",
        "SQLite error in the journal: ",
        "SQLite error in the catalog: ",
        "SQLite error in the projections: ",
        // This variant is transparent.
        "",
    ];
    assert_eq!(shown, prefixes.map(|prefix| format!("{prefix}{expected}")));
}

#[test]
fn a_result_code_without_a_message_is_shown_once() {
    assert_shown(
        || rusqlite::Error::SqliteFailure(ffi::Error::new(ffi::SQLITE_BUSY), None),
        "Error code 5: database is locked",
    );
}

/// Only the source has the result code.
#[test]
fn a_failure_with_its_own_message_still_shows_the_result_code() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute("CREATE TABLE notes (body TEXT NOT NULL)", [])
        .unwrap();
    assert_shown(
        || {
            conn.execute("INSERT INTO notes VALUES (NULL)", [])
                .unwrap_err()
        },
        "NOT NULL constraint failed: notes.body: Error code 1299: constraint failed",
    );
}

#[test]
fn a_value_that_cannot_be_converted_shows_its_cause_once() {
    let not_a_number = || "x".parse::<u8>().unwrap_err();
    assert_shown(
        || rusqlite::Error::FromSqlConversionFailure(3, Type::Text, Box::new(not_a_number())),
        "Conversion error from type Text at index: 3, invalid digit found in string",
    );
    assert_shown(
        || rusqlite::Error::ToSqlConversionFailure(Box::new(not_a_number())),
        "invalid digit found in string",
    );
    assert_shown(
        || rusqlite::Error::Utf8Error(3, String::from_utf8(vec![0xff]).unwrap_err().utf8_error()),
        "invalid utf-8 sequence of 1 bytes from index 0 at index 3",
    );
    assert_shown(
        || rusqlite::Error::NulError(CString::new("a\0b").unwrap_err()),
        "nul byte found in provided data at position: 1",
    );
}

/// `rusqlite_migration` also writes its causes into its messages.
#[test]
fn a_database_from_a_newer_version_shows_the_migration_failure_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("newer.db");
    Connection::open(&path)
        .and_then(|conn| conn.pragma_update(None, "user_version", 999))
        .unwrap();
    let failure = "rusqlite_migration error in migrations definition: \
                   Attempt to migrate a database with a migration number that is too high";
    let options = StoreOptions::default();
    assert_eq!(
        chain(schema::open(&path, &options).unwrap_err()),
        format!("store schema migration failed: {failure}")
    );
    assert_eq!(
        chain(Catalog::open(&path, &options).unwrap_err()),
        format!("catalog schema migration failed: {failure}")
    );
}

#[test]
fn a_migration_that_fails_shows_the_sqlite_error_once() {
    let query = "ALTER TABLE missing";
    let failed = |message: Option<&str>| {
        let error = rusqlite::Error::SqliteFailure(
            ffi::Error::new(ffi::SQLITE_READONLY),
            message.map(str::to_owned),
        );
        chain(SchemaError::from(rusqlite_migration::Error::with_sql(
            error, query,
        )))
    };
    let shown = "store schema migration failed: \
                 rusqlite_migration error while executing query 'ALTER TABLE missing': ";
    let code = "Error code 8: attempt to write a readonly database";
    assert_eq!(failed(None), format!("{shown}{code}"));
    assert_eq!(
        failed(Some("disk is mounted read-only")),
        format!("{shown}disk is mounted read-only: {code}")
    );
}
