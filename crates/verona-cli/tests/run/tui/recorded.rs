//! A private terminal session at a recorded permission change (#1639).

use serde_json::json;
use verona_model::{
    control::{ConfigApplied, ConfigLayer},
    refs::SourceRef,
};
use verona_store::{journal::Journal, objects::ObjectStore};
use verona_types::MediaType;

use super::{Fixture, check, journey, sessions::record};
use crate::project_store;

#[test]
fn recorded_settings_compare_the_pin_and_visit_its_origin_without_a_write() {
    let fixture = Fixture::new();
    let store = project_store(&fixture);
    let id = record(&store, "Harbor");
    let stored = store
        .objects()
        .put(
            &MediaType::JSON,
            br#"{"permissions":{"default_mode":"accept-edits"},"other":"PRIVATE_VALUE"}"#,
        )
        .unwrap();
    let config = ConfigApplied {
        layer: ConfigLayer::Project,
        values_ref: stored.meta.object_ref(),
        source: Some(SourceRef::External {
            locator: "PRIVATE_LOCATOR".into(),
            digest: None,
        }),
    };
    store
        .resume_session(id, store.head(&id).unwrap(), [config])
        .unwrap();
    let head = store.head(&id).unwrap();
    check(&mut journey(
        &fixture,
        &json!({
            "size": [60, 18],
            "steps": [
                ["see", "Harbor"], ["key", "\r"], ["see", "invocations"],
                ["key", "j"], ["see", "Pinned"], ["see", "config.applied"],
                ["key", "\u{1b}[H"], ["key", "b"], ["see", "previous"],
                ["see", "accept-edits"], ["key", "x"], ["see", "Added"],
                ["key", "\u{1b}[F"], ["see", "Open event"], ["key", "o"],
                ["see", "config.applied"], ["key", "\u{1b}"], ["see", "Added"],
                ["key", "\u{1b}"], ["see", "session.created"], ["key", "q"]
            ],
            "absent": ["PRIVATE", "verona tui:"],
            "exit": 0
        }),
    ));
    assert_eq!(store.head(&id).unwrap(), head);
    assert_eq!(store.session_ids().unwrap(), [id]);
}
