//! Drive the actual terminal package editor against the CLI fixture (#1642).

#[path = "../../fixtures/package_preview.rs"]
mod fixture;

use std::fs;

use serde_json::{Value, json};

use super::{check, hostile, terminal};
use fixture::{Fixture, REVIEW, VALUES};

// Wait for "Discard" to identify the editor. Both the browser and the
// checked view also paint "draft" in their footers.
fn session(fixture: &Fixture, plan: &Value) {
    let home = fixture.temp.path().join("verona");
    let log = fixture.temp.path().join("terminal.jsonl");
    check(
        terminal(&fixture.repo, &home, plan)
            .args([
                "--packages",
                ".verona/packages",
                "-vvv",
                "--log-format",
                "json",
                "--log-file",
            ])
            .arg(&log),
    );
    assert!(!home.join("data").exists());
    assert!(!log.exists());
}

#[test]
fn repair_a_choice_and_compare_the_checked_goal_and_prompt_to_headless() {
    let fixture = Fixture::new();
    let report = fixture.preview("scope", VALUES);
    let goal = report["goal"].as_str().unwrap();
    let (first, second) = report["prompt"].as_str().unwrap().split_once('\n').unwrap();
    let rejected = fixture.run("scope", &VALUES.replace("quick", "fast"), &[]);
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8(rejected.stderr)
            .unwrap()
            .contains("choice at #/depth")
    );
    // A legacy command with the same name is neither listed nor invoked.
    let slash = fixture.repo.join(".verona/commands");
    fs::create_dir_all(&slash).unwrap();
    fs::write(
        slash.join("review.md"),
        "---\ndescription: LegacyMarker\n---\nLegacyMarker",
    )
    .unwrap();
    // A resize repaints complete rows. Compare the entire revision, goal and
    // prompt to headless output without retaining or printing the stream.
    session(
        &fixture,
        &json!({
            "steps": [
                ["see", "Inspector"], ["key", "p"], ["see", "reviewer"],
                ["see", "Revision"], ["key", "\r"], ["see", "Discard"],
                ["key", "\u{1b}[200~src/retry.rs\u{1b}[201~\tfast\r"],
                ["see", "#/depth"], ["resize", [60, 18]], ["see", "choice at #/depth"],
                ["key", "\u{15}quick\r"], ["see", "Checked"],
                ["resize", [140, 42]], ["see", report["revision"]], ["see", goal],
                ["see", first], ["see", second],
                ["key", "\u{1b}"], ["see", "Discard"],
                ["key", "\u{1b}"], ["see", "Inspector"], ["key", "q"]
            ],
            "absent":["Private", "LegacyMarker", "verona tui:"],
            "exit":0
        }),
    );
}

#[test]
fn multiline_paste_waits_for_a_check_and_expands_template_syntax_once() {
    let fixture = Fixture::new();
    let params = VALUES.replace("src/retry.rs", "{{ params.depth }}");
    let report = fixture.preview("scope", &params);
    assert_eq!(report["goal"], "Review retries in {{ params.depth }}");
    session(
        &fixture,
        &json!({
            "steps": [
                ["see", "Inspector"], ["key", "p"], ["see", "reviewer"],
                ["key", "\r"], ["see", "Discard"],
                ["key", "\u{1b}OQ"], ["see", "JSON"],
                ["key", format!("\u{15}\u{1b}[200~\n{params}\n\u{1b}[201~")],
                ["see", "params.depth"], ["key", "\r"], ["see", "Checked"],
                ["resize", [140,42]], ["see",report["goal"]],
                ["key", "\u{1b}"], ["see", "JSON"],
                ["key", "\u{1b}"], ["see", "Inspector"], ["key", "q"]
            ],
            "absent":["Private", "verona tui:"],
            "exit":0
        }),
    );
}

#[test]
fn the_host_rechecks_placement_and_the_checked_text_cannot_control_the_terminal() {
    let fixture = Fixture::new();
    let path = hostile::NAME.replace('\n', " ");
    let params = json!({"path":path,"depth":"quick"});
    let goal = format!("Review retries in {}", hostile::SHOWN.replace(r"\n", " "));
    session(
        &fixture,
        &json!({
            "steps": [
                ["see", "Inspector"], ["key", "p"], ["see", "reviewer"],
                ["key", "\r"], ["see", "Discard"], ["key", "\u{1b}OQ"], ["see", "JSON"],
                ["key", format!("\u{15}\u{1b}[200~{params}\u{1b}[201~")],
                ["key", "\u{1b}OR\r"], ["see", "Checking"], ["see", "placement"],
                ["key", "\u{1b}OR\r"], ["see", "Checked"],
                ["resize", [140,42]], ["see", goal],
                ["key", "\u{1b}"], ["see", "JSON"],
                ["key", "\u{1b}"], ["see", "Inspector"], ["key", "q"]
            ],
            "absent":[path, "Private", "verona tui:"],
            "exit":0
        }),
    );
}

#[test]
fn cancel_hostile_multiline_text_without_implicitly_checking_or_logging() {
    let fixture = Fixture::new();
    session(
        &fixture,
        &json!({
            "steps": [
                ["see", "Inspector"], ["key", "p"], ["see", "reviewer"],
                ["key", "\r"], ["see", "Discard"],
                ["key", format!("\u{1b}[200~{}\nq\n\u{1b}[201~", hostile::NAME)],
                ["see", r"\u001B"], ["key", "\u{1b}"], ["see", "Inspector"], ["key", "q"]
            ],
            "absent":[hostile::NAME, "Private", "Checking", "Checked", "verona tui:"],
            "exit":0
        }),
    );
}

#[test]
fn a_changed_command_requires_reselection_before_another_check() {
    let fixture = Fixture::new();
    fs::write(
        fixture.package.join("replacement.md"),
        REVIEW.replace("retry behavior", "ChangedMarker"),
    )
    .unwrap();
    session(
        &fixture,
        &json!({
            "steps": [
                ["see", "Inspector"], ["key", "p"], ["see", "reviewer"],
                ["key", "\r"], ["see", "Discard"],
                ["key", "src/retry.rs\tquick"], ["see", "quick"],
                ["revise-package", null], ["key", "\r"], ["see", "unavailable"],
                ["key", "\u{1b}"], ["see", "Inspector"],
                ["key", "p"], ["see", "ChangedMarker"], ["key", "q"]
            ],
            "absent":["Checked", "Private", "verona tui:"],
            "exit":0
        }),
    );
}

#[test]
fn a_denied_hidden_or_private_source_has_no_visible_candidate() {
    for state in ["denied", "hidden", "private"] {
        let fixture = Fixture::new();
        let home = fixture.temp.path().join("verona");
        match state {
            "denied" => {
                fs::create_dir_all(home.join("config")).unwrap();
                fs::write(
                    home.join("config/config.toml"),
                    "[[permissions.rules]]\neffect='deny'\ntool={name='read'}\n",
                )
                .unwrap();
            }
            "hidden" => {
                fs::write(fixture.repo.join(".veronaignore"), ".verona/packages/\n").unwrap();
            }
            _ => {
                let manifest = fixture.package.join("package.yaml");
                let private = fs::read_to_string(&manifest)
                    .unwrap()
                    .replace("public: true", "public: false");
                fs::write(manifest, private).unwrap();
            }
        }
        // The loading and empty rows share a cell in "visible". Wait
        // for its changed suffix, then check the full repainted row.
        session(
            &fixture,
            &json!({
                "steps": [["see","Inspector"], ["key","p"], ["see","sible"], ["resize", [60,18]],
                          ["see", "No visible commands"], ["key","q"]],
                "absent":["reviewer", "retry behavior", "Private", "Revision", "verona tui:"],
                "exit":0
            }),
        );
    }
}

#[test]
fn package_selection_is_explicit_even_when_the_conventional_directory_exists() {
    let fixture = Fixture::new();
    let home = fixture.temp.path().join("verona");
    check(&mut terminal(
        &fixture.repo,
        &home,
        &json!({
            "steps": [["see","Inspector"], ["key","p"], ["see","--packages"], ["key","q"]],
            "absent":["reviewer", "Private", "Revision", "verona tui:"],
            "exit":0
        }),
    ));
    assert!(!home.exists());
}
