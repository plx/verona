//! `{:#}`, which prints most of the command's errors, shows a SQLite failure
//! and its causes once, as `ErrorChain` does (#938).

#![cfg(test)]

use rusqlite::{ffi, types::Type};
use verona_model::id::EventId;
use verona_store::{journal::JournalError, search::SearchError};
use verona_types::error::ErrorChain;

#[track_caller]
fn assert_shown(error: impl Into<anyhow::Error>, expected: &str) {
    let error = error.into();
    assert_eq!(format!("{error:#}"), expected);
    assert_eq!(ErrorChain::new(error.as_ref()).to_string(), expected);
}

#[test]
fn a_store_error_shows_each_cause_once() {
    let locked = |message: Option<&str>| {
        JournalError::from(rusqlite::Error::SqliteFailure(
            ffi::Error::new(ffi::SQLITE_BUSY),
            message.map(str::to_owned),
        ))
    };
    assert_shown(
        locked(None),
        "SQLite error in the journal: Error code 5: database is locked",
    );
    // Only the source has the result code.
    assert_shown(
        locked(Some("database is locked")),
        "SQLite error in the journal: database is locked: Error code 5: database is locked",
    );

    // How `ProjectStore::search` reports an event id that does not parse.
    let cause = "evt_7".parse::<EventId>().unwrap_err();
    let expected = format!("Conversion error from type Text at index: 0, {cause}");
    assert_shown(
        SearchError::from(rusqlite::Error::FromSqlConversionFailure(
            0,
            Type::Text,
            Box::new(cause),
        )),
        &expected,
    );
}
