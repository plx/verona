//! An offline checkout with no recordings or usable credentials (#1640).

use std::fs;

use serde_json::json;
use verona_config::load::{PROFILE_ENV, PROJECT_DIR, project_file};
use verona_types::layout::GIT_MARKER;

use super::{Fixture, check, hostile, journey};

fn checkout(text: &str) -> Fixture {
    let fixture = Fixture::new();
    fs::create_dir(fixture.root.join(GIT_MARKER)).unwrap();
    fs::create_dir(fixture.root.join(PROJECT_DIR)).unwrap();
    fs::write(project_file(&fixture.root), text).unwrap();
    fixture
}

#[test]
fn offline_diagnostics_never_start_services_or_disclose_values() {
    let fixture = checkout(&format!(
        r#"budgets.session.tokens = 5
lsp.tools = true
permissions.denny = 'VT_PRIVATE_rejected'
roles."audit.east".params."{}" = ['VT_PRIVATE_array']
"#,
        hostile::SHOWN,
    ));
    let home = fixture.root.join("home");
    fs::create_dir_all(home.join("config")).unwrap();
    fs::write(
        home.join("config/config.toml"),
        format!(
            r#"
credentials.openai.helper = ['touch', '{0}/VT_PRIVATE_helper']
mcp.servers.notes.command = 'touch'
mcp.servers.notes.args = ['{0}/VT_PRIVATE_server']
checks.after_edit = 'touch "{0}/VT_PRIVATE_check"'
lsp.tools = false
profiles.careful.budgets.session.tokens = 50000
"#,
            home.display()
        ),
    )
    .unwrap();
    let mut command = journey(
        &fixture,
        &json!({
            "size": [140, 42],
            "steps": [
                ["see", "Inspector"], ["key", "c"], ["see", "careful"],
                ["key", "/budgets.session.tokens\r"], ["see", "50000"],
                ["key", "d"], ["see", "Back"], ["key", "/denny\r"],
                ["see", "Validation"], ["key", "\r"], ["see", "redacted"],
                ["key", "\u{1b}"], ["see", "50000"],
                ["key", "\u{1b}"], ["see", "All"], ["key", "/audit.east\r"], ["see", "\\u001B"],
                ["key", "\u{1b}"], ["see", "All"], ["key", "/VT_PRI\r"], ["see", "No matches"],
                ["key", "g"], ["see", "recordings"], ["key", "q"]
            ],
            "absent": ["VT_PRIVATE", hostile::NAME, fixture.root, "verona tui:"],
            "exit": 0
        }),
    );
    check(command.env(PROFILE_ENV, "careful"));
    // A helper, trust update, session, or log would leave a new file here.
    assert_eq!(fs::read_dir(home).unwrap().count(), 1);
}

#[test]
fn a_parse_failure_is_local_to_checkout() {
    let fixture = checkout("bad=VT_PRIVATE_value");
    check(&mut journey(
        &fixture,
        &json!({
            "size": [60, 18],
            "steps": [
                ["see", "Inspector"], ["key", "c"], ["see", "Invalid"],
                ["key", "g"], ["see", "recordings"], ["key", "q"]
            ],
            "absent": ["VT_PRIVATE", fixture.root, "verona tui:"],
            "exit": 0
        }),
    ));
    assert!(!fixture.root.join("home").exists());
}
