//! Open an existing journal, browse it and return to the summary (#1637).

use serde_json::json;
use verona_store::journal::Journal;

use super::{Fixture, check, journey, sessions::record};
use crate::project_store;

#[test]
fn a_cold_journal_does_not_resume_or_expose_event_data() {
    let fixture = Fixture::new();
    let store = project_store(&fixture);
    let id = record(&store, "PRIVATE initial title");
    store
        .rename_session(id, store.head(&id).unwrap(), "Lantern".into())
        .unwrap();
    let head = store.head(&id).unwrap();
    check(&mut journey(
        &fixture,
        &json!({
            "steps": [
                ["see", "Lantern"], ["key", "\r"], ["see", "invocations"],
                ["key", "j"], ["see", "Pinned"], ["see", "session.renamed"],
            ["key", ":"], ["see", "Moves"], ["key", "1\r"],
                ["see", "session.created"], ["key", "a"], ["key", "f"],
                ["see", "Following"], ["key", "\u{1b}"], ["see", "invocations"],
                ["key", "q"]
            ],
            "absent": ["PRIVATE"],
            "exit": 0
        }),
    ));
    assert_eq!(store.head(&id).unwrap(), head);
    assert_eq!(store.session_ids().unwrap(), [id]);
}
