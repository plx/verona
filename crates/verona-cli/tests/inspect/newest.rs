//! How a view finds the project's newest session when the catalog is behind
//! the journals (#1301).

use std::time::Duration;

use super::{diffs::prepared, *};
use verona_store::{
    catalog::{CatalogFact, IndexError},
    journal::StoredEvent,
    layout::catalog_file,
};
use verona_types::time::{Clock, ManualClock};

/// Opens the project with the indexer that `verona` uses, or with one that
/// always fails. A commit through the failing one stands, and the catalog
/// stays as it was.
fn open(fixture: &Fixture, clock: &Arc<ManualClock>, indexed: bool) -> Arc<ProjectStore> {
    let store = if indexed {
        ProjectStore::open(fixture.project(), Arc::new(ModelIndexer))
    } else {
        let fails = |_: &StoredEvent| -> Result<Vec<CatalogFact>, IndexError> {
            Err("the catalog update fails".into())
        };
        ProjectStore::open(fixture.project(), Arc::new(fails))
    };
    let clock: Arc<dyn Clock> = Arc::<ManualClock>::clone(clock);
    Arc::new(store.expect("open the project").with_clock(clock))
}

/// Commits a new session and returns its ID.
fn create(store: &Arc<ProjectStore>, clock: &ManualClock) -> SessionId {
    clock.advance(Duration::from_secs(1));
    let mut session = Session::create(SessionEnv::for_project(store)).expect("create a session");
    session
        .start_epoch(&RequestPreamble::default())
        .expect("start an epoch");
    session.id()
}

/// Checks that both commands put `newest` first and that neither writes to
/// the catalog.
fn check_newest(fixture: &Fixture, store: &ProjectStore, newest: SessionId, indexed: &[SessionId]) {
    let before = store.catalog().sessions().expect("read the catalog");
    let in_catalog: Vec<_> = before.iter().map(|row| row.session_id).collect();
    let mut expected = indexed.to_vec();
    expected.sort_unstable();
    assert_eq!(in_catalog, expected);
    let last_in_catalog = before
        .iter()
        .max_by_key(|row| row.last_used_at)
        .map(|row| row.session_id);
    assert_ne!(last_in_catalog, Some(newest), "the catalog must be behind");
    let file = fs::read(catalog_file(&fixture.project())).expect("read the catalog file");

    let listed = fixture.command("sessions", &["list", "--json"]);
    let listed: Value = serde_json::from_slice(&listed.stdout).expect("parse the session list");
    assert_eq!(listed[0]["session"], newest.to_string());
    for view in [&["transitions"][..], &["scopes"], &["context"]] {
        assert_eq!(
            fixture.json(view)["session_id"],
            newest.to_string(),
            "{view:?}"
        );
    }

    assert_eq!(store.catalog().sessions().expect("read again"), before);
    let after = fs::read(catalog_file(&fixture.project())).expect("read the catalog file");
    assert!(after == file, "a read-only command changed the catalog");
}

#[test]
fn a_view_selects_a_new_session_that_the_catalog_does_not_list() {
    let fixture = Fixture::new();
    let clock = Arc::new(ManualClock::default());
    let behind = open(&fixture, &clock, false);
    // The catalog lists nothing, then only an older session.
    let first = create(&behind, &clock);
    check_newest(&fixture, &behind, first, &[]);
    let listed = create(&open(&fixture, &clock, true), &clock);
    let second = create(&behind, &clock);
    check_newest(&fixture, &behind, second, &[listed]);
}

#[test]
fn a_view_selects_a_listed_session_whose_last_use_the_catalog_missed() {
    let fixture = Fixture::new();
    let clock = Arc::new(ManualClock::default());
    let current = open(&fixture, &clock, true);
    let reused = create(&current, &clock);
    let other = create(&current, &clock);

    let behind = open(&fixture, &clock, false);
    clock.advance(Duration::from_secs(1));
    let mut session =
        Session::open(SessionEnv::for_project(&behind), reused).expect("open the older session");
    session
        .receive_user_message(&Item::text(Role::User, "Continue."))
        .expect("use the older session again");
    check_newest(&fixture, &behind, reused, &[reused, other]);
}

#[test]
fn an_unreadable_catalog_is_named() {
    let fixture = Fixture::new();
    let clock = Arc::new(ManualClock::default());
    let id = create(&open(&fixture, &clock, true), &clock);
    fs::write(catalog_file(&fixture.project()), "not a database").expect("damage the catalog");

    for refused in [
        fixture.command("sessions", &["list"]),
        fixture.run(&["transitions"]),
    ] {
        assert_eq!(refused.status.code(), Some(1));
        let error = String::from_utf8(refused.stderr).expect("UTF-8 error");
        assert!(error.contains("reading the catalog in"), "{error}");
    }
    let selected = fixture.json(&["transitions", "--session", &id.to_string()]);
    assert_eq!(selected["session_id"], id.to_string());
}

#[test]
fn an_unreadable_session_stops_the_choice_of_the_newest_but_not_a_search() {
    let fixture = Fixture::new();
    let clock = Arc::new(ManualClock::default());
    let store = open(&fixture, &clock, true);
    let id = create(&store, &clock);
    let mut session = Session::open(SessionEnv::for_project(&store), id).expect("open a session");
    let invocation = prepared(&mut session, b"{}", None);
    let damaged: SessionId = SystemIdGen.next_id();
    fs::write(store.session_path(&damaged), "not a database").expect("write a damaged session");

    // The damaged session may be the newest one.
    for (refused, names_the_flag) in [
        (fixture.command("sessions", &["list"]), false),
        (fixture.run(&["transitions"]), true),
    ] {
        assert_eq!(refused.status.code(), Some(1));
        let error = String::from_utf8(refused.stderr).expect("UTF-8 error");
        assert!(
            error.contains(&format!("reading session {damaged}")),
            "{error}"
        );
        assert_eq!(error.contains("--session"), names_the_flag, "{error}");
    }
    let selected = fixture.json(&["transitions", "--session", &id.to_string()]);
    assert_eq!(selected["session_id"], id.to_string());

    // An invocation in a readable session is still found.
    let found = fixture.json(&["invocation", &invocation]);
    assert_eq!(found["session_id"], id.to_string());
    let same = fixture.json(&["diff", "invocations", &invocation, &invocation]);
    assert_eq!(same["before"]["session_id"], id.to_string());
    let missing: verona_model::id::InvocationId = SystemIdGen.next_id();
    let unknown = fixture.run(&["invocation", &missing.to_string()]);
    assert_eq!(unknown.status.code(), Some(1));
    let error = String::from_utf8(unknown.stderr).expect("UTF-8 error");
    assert!(
        error.contains(&format!(
            "could not finish searching for invocation {missing}"
        )),
        "{error}"
    );
}
