//! Passive discovery and summary journeys against durable journals (#1636).

use std::{fs, io::ErrorKind, net::TcpListener, time::Duration};

use serde_json::json;
use verona_model::{
    id::{IdGen, SessionId, SystemIdGen},
    session::{ProjectBasis, SessionProjectAssigned},
};
use verona_store::{
    journal::Journal,
    layout::{ProjectStore, catalog_file},
    schema::StoreOptions,
    sessions::SessionStart,
};
use verona_types::time::ManualClock;

use super::{Fixture, check, hostile, journey};
use crate::project_store;

pub(super) fn record(store: &ProjectStore, title: &str) -> SessionId {
    let id = SystemIdGen.next_id();
    store
        .create_session(
            id,
            SessionStart {
                project: SessionProjectAssigned {
                    project_id: store.dir().file_name().unwrap().to_str().unwrap().into(),
                    basis: ProjectBasis::Declared,
                    working_directory: None,
                    source: None,
                },
                config: Vec::new(),
                title: Some(title.to_owned()),
            },
        )
        .unwrap();
    id
}

#[test]
fn an_absent_store_stays_absent_even_with_invalid_checkout_settings() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.root.join(".verona")).unwrap();
    fs::write(fixture.root.join(".verona/config.toml"), "[BROKEN-PRIVATE").unwrap();
    check(&mut journey(
        &fixture,
        &json!({
            "steps": [["see", "yet"], ["key", "g"], ["see", "recordings"], ["key", "q"]],
            "absent": ["BROKEN-PRIVATE"],
            "exit": 0
        }),
    ));
    assert!(!fixture.root.join("home").exists());
}

#[test]
fn the_project_summary_keeps_git_origin_text_off_the_terminal() {
    let fixture = Fixture::new();
    let git = fixture.root.join(".git");
    fs::create_dir(&git).unwrap();
    fs::write(
        git.join("config"),
        "[remote \"origin\"]\nurl = https://example.test/repo.git?token=PRIVATE_CANARY\n",
    )
    .unwrap();
    let store = project_store(&fixture);
    let id = record(&store, "Example");
    let key = store.dir().file_name().unwrap().to_str().unwrap();
    let (_, digest) = key.rsplit_once('-').unwrap();
    check(
        journey(
            &fixture,
            &json!({
                "steps": [["see", format!("…{digest}")], ["see", "invocations"], ["key", "q"]],
                "absent": ["repo.git", "PRIVATE_CANARY"],
                "exit": 0
            }),
        )
        .args(["--session", &id.to_string()]),
    );
}

#[test]
fn the_list_reconciles_missing_and_outdated_rows_without_repair_or_live_work() {
    let fixture = Fixture::new();
    let clock = std::sync::Arc::new(ManualClock::default());
    let store = project_store(&fixture).with_clock(std::sync::Arc::<ManualClock>::clone(&clock));
    let id = record(&store, "OldTitle");
    clock.advance(Duration::from_secs(1));
    record(&store, "OtherTitle");
    let catalog = catalog_file(store.dir());
    let old = fs::read(&catalog).unwrap();
    clock.advance(Duration::from_secs(1));
    record(&store, "Unindexed");
    clock.advance(Duration::from_secs(1));
    store
        .rename_session(id, store.head(&id).unwrap(), "LatestTitle".into())
        .unwrap();
    store.archive_session(id, store.head(&id).unwrap()).unwrap();
    let heads: Vec<_> = store
        .session_ids()
        .unwrap()
        .into_iter()
        .map(|id| (id, store.head(&id).unwrap()))
        .collect();
    drop(store);
    fs::write(&catalog, &old).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    check(
        journey(
            &fixture,
            &json!({
                "steps": [
                    ["see", "LatestTitle"], ["see", "Unindexed"],
                    ["key", "\r"], ["see", "Sealed"], ["see", "invocations"],
                    ["key", "\u{1b}"], ["see", "Unindexed"], ["key", "q"]
                ],
                "absent": ["OldTitle", "fixture-only-key"],
                "exit": 0
            }),
        )
        .env("ANTHROPIC_API_KEY", "fixture-only-key")
        .env("ANTHROPIC_BASE_URL", endpoint),
    );
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    assert!(fs::read(&catalog).unwrap() == old);
    let store = project_store(&fixture);
    assert_eq!(store.session_ids().unwrap().len(), heads.len());
    for (id, head) in heads {
        assert_eq!(store.head(&id).unwrap(), head);
    }
}

#[test]
fn a_writer_and_damaged_neighbors_do_not_block_read_only_open() {
    let fixture = Fixture::new();
    let store = project_store(&fixture);
    let id = record(&store, &format!("Safety {}", hostile::NAME));
    let head = store.head(&id).unwrap();
    let writer = store.try_session_writer(id).unwrap();
    let empty = SystemIdGen.next_id();
    let damaged = SystemIdGen.next_id();
    fs::write(store.session_path(&empty), []).unwrap();
    fs::write(store.session_path(&damaged), "PRIVATE broken journal").unwrap();
    fs::create_dir(fixture.root.join(".verona")).unwrap();
    fs::write(fixture.root.join(".verona/config.toml"), "[BROKEN-PRIVATE").unwrap();
    check(&mut journey(
        &fixture,
        &json!({
            "steps": [
                ["see", "Safety"], ["see", "Unfinished"], ["see", "Unreadable"],
                ["see", "unknown"], ["key", "/safe\r\r"], ["see", "invocations"],
                ["key", "\u{1b}"], ["see", "Open"], ["key", "q"]
            ],
            "absent": ["PRIVATE", hostile::NAME],
            "exit": 0
        }),
    ));
    check(
        journey(
            &fixture,
            &json!({
                "steps": [["see", "Unfinished"], ["key", "q"]], "exit": 0
            }),
        )
        .args(["--session", &empty.to_string()]),
    );
    let catalog = catalog_file(store.dir());
    drop(writer);
    drop(store);
    fs::write(&catalog, "PRIVATE broken catalog").unwrap();
    check(
        journey(
            &fixture,
            &json!({
                "steps": [["see", "Safety"], ["see", "invocations"], ["key", "q"]],
                "absent": ["PRIVATE", hostile::NAME],
                "exit": 0
            }),
        )
        .args(["--session", &id.to_string()]),
    );
    assert_eq!(
        fs::read_to_string(&catalog).unwrap(),
        "PRIVATE broken catalog"
    );
    let project = catalog.parent().unwrap();
    let journal = verona_store::journal::SqliteJournal::open_if_created(
        &project.join(verona_store::layout::session_file(&id)),
        &StoreOptions::default(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(journal.head(&id).unwrap(), head);
    assert_eq!(ProjectStore::session_ids_in(project).unwrap().len(), 3);
}
