//! Frame, draft and stale reply tests on the inspector bindings (#1642).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use proptest::prelude::*;
use serde_json::{Value, json};
use verona_commands::command::typed::CommandPlacement;
use verona_types::Blake3Digest;

use super::{
    super::{Row, tests::Client},
    *,
};
use crate::commands::{PARAMETER_LIMIT, parse_parameters};

fn project(path: &str) -> AbsolutePath {
    std::path::PathBuf::from(verona_testkit::package_path!("."))
        .join(path)
        .try_into()
        .unwrap()
}

fn editor() -> Client {
    editor_for(&json!({
        "required":["path","depth"],
        "properties":{
            "path":{"type":"string"},
            "depth":{"type":"string","enum":["quick","thorough"],"default":"quick"}
        }
    }))
}

fn editor_for(schema: &Value) -> Client {
    let mut client = Client::new(60, 18);
    open_editor(&mut client, schema);
    assert!(client.app.jobs.is_empty());
    client
}

pub(in crate::tui) fn open_editor(client: &mut Client, schema: &Value) {
    client.key(KeyCode::Char('p'));
    assert!(client.line(17).contains("--packages"));
    let cwd = project("example");
    let root = ".verona/packages".parse::<PackageFile>().unwrap();
    client.app.project = Some(cwd.clone());
    let preview = &mut client.app.preview;
    preview.root = Some(root.clone());
    let label = "@workspace//review:command"
        .parse::<ResourceLabel>()
        .unwrap();
    let contract = Contract {
        selection: Selection {
            label: label.clone(),
            revision: Blake3Digest::from_bytes([1; 32]),
            placement: CommandPlacement::Scope,
        },
        fields: host::fields(schema),
    };
    let reply = Reply {
        ticket: Ticket {
            root,
            project: cwd,
            serial: preview.serial,
            selection: None,
        },
        outcome: Outcome::List(Catalog {
            rows: vec![Row::new(
                Item::Package(label.clone()),
                "review",
                ["description"],
            )],
            contracts: BTreeMap::from([(label, contract)]),
        }),
    };
    client.app.complete(Completion::Preview(Box::new(reply)));
    client.draw();
    client.click(5, 17);
    assert_eq!(client.focus(), &Id::Draft(Control::Input));
}

fn document(client: &Client) -> String {
    client.app.preview.draft.as_ref().unwrap().document()
}

fn control(client: &mut Client, key: char) {
    client.event(&Event::Key(KeyEvent::new(
        KeyCode::Char(key),
        KeyModifiers::CONTROL,
    )));
}

fn paste(client: &mut Client, text: &str) {
    client.event(&Event::Paste(text.into()));
}

#[test]
fn a_long_command_cannot_hide_a_change_in_placement() {
    let mut client = editor();
    client.app.preview.draft.as_mut().unwrap().selection.label =
        format!("@workspace//{}:command", "a".repeat(40))
            .parse()
            .unwrap();
    client.draw();
    for placement in ["Scope", "Prompt", "Scope"] {
        assert!(client.line(0).contains(placement));
        assert!(
            client
                .tree()
                .node(&Id::Dialog)
                .unwrap()
                .name
                .contains(placement)
        );
        client.key(KeyCode::F(3));
    }
}

#[test]
fn a_filter_stays_active_across_project_and_package_replies() {
    for available in [true, false] {
        let mut client = Client::new(60, 18);
        client.app.preview.root = Some(".verona/packages".parse().unwrap());
        client.key(KeyCode::Char('p'));
        client.key(KeyCode::Char('/'));
        paste(&mut client, "vi");

        // Complete just the package part of project startup. Hold the
        // request before dispatch so this test never opens a real root.
        let app = &mut client.app;
        app.project = Some(project("example"));
        app.preview.running = true;
        app.preview
            .open(app.panel, app.project.as_ref(), &mut app.jobs);
        let Work { ticket, .. } = app.preview.queued.take().unwrap();
        let outcome = if available {
            let label = "@workspace//review:command".parse().unwrap();
            Outcome::List(Catalog {
                rows: vec![Row::new(Item::Package(label), "review", ["description"])],
                contracts: BTreeMap::new(),
            })
        } else {
            Outcome::Unavailable
        };
        app.complete(Completion::Preview(Box::new(Reply { ticket, outcome })));
        client.draw();
        assert_eq!(client.focus(), &Id::Filter);
        assert!(client.line(3).contains("vi▏"));
        assert_eq!(client.app.preview.browser.selected().is_some(), available);
        // A key intended for the filter must never start a global action.
        client.resize(59, 18);
        client.key(KeyCode::Char('q'));
        client.resize(60, 18);
        client.key(KeyCode::Char('q'));
        assert!(client.line(3).contains("viq▏"));
        assert!(client.app.preview.browser.selected().is_none());
        client.key(KeyCode::Esc);
        assert!(!client.app.preview.browser.filtered());
        assert_eq!(client.app.preview.browser.selected().is_some(), available);
    }
}

/// Stop immediately before dispatch. No unit test consults the user's home.
fn pending(client: &mut Client) -> Reply {
    client.app.preview.running = true;
    client.key(KeyCode::Enter);
    let Work { ticket, .. } = client.app.preview.queued.take().unwrap();
    Reply {
        ticket,
        outcome: Outcome::Checked(vec![host::Section {
            title: "Prompt",
            lines: vec!["review result".into()],
        }]),
    }
}

#[test]
fn omission_null_and_an_empty_string_differ_and_json_keeps_other_types() {
    let mut client = editor();
    client.key(KeyCode::Tab);
    assert!(client.line(5).contains("quick"));
    assert!(client.line(6).contains("Suggested"));
    assert_eq!(document(&client), "{}");
    control(&mut client, 'n');
    assert_eq!(document(&client), r#"{"depth":null}"#);
    control(&mut client, 'u');
    assert_eq!(document(&client), r#"{"depth":""}"#);
    control(&mut client, 'o');
    assert_eq!(document(&client), "{}");
    client.key(KeyCode::F(2));
    control(&mut client, 'u');
    let invalid = r#"{"a":"secret-marker","\u0061":2}"#;
    paste(&mut client, invalid);
    client.key(KeyCode::F(2));
    // A failure must not print the rejected document.
    let unchanged = document(&client) == invalid;
    assert!(unchanged);
    let status = &client.tree().node(&Id::Status).unwrap().name;
    assert!(status.contains("unique keys"));
    assert!(!format!("{:?}", client.tree()).contains("secret-marker"));
    control(&mut client, 'u');
    let mixed = r#"{"path":3,"depth":null,"other":[false,7.25]}"#;
    paste(&mut client, mixed);
    client.key(KeyCode::F(2));
    let value = serde_json::from_str::<Value>(&document(&client)).unwrap();
    assert_eq!(value, serde_json::from_str::<Value>(mixed).unwrap());
    paste(&mut client, "quick");
    assert_eq!(
        serde_json::from_str::<Value>(&document(&client)).unwrap()["path"],
        3
    );
}

#[test]
fn switching_to_json_can_expand_newlines_but_never_traps_the_editor() {
    let mut client = editor();
    let limit = PARAMETER_LIMIT.to_usize().unwrap();
    paste(&mut client, &"\n".repeat(limit / 2));
    client.key(KeyCode::F(2));
    let expanded = document(&client).len();
    assert!(expanded > limit);
    client.key(KeyCode::Backspace);
    assert_eq!(document(&client).len(), expanded - 1);
    assert!(client.app.jobs.is_empty());
}

#[test]
fn a_field_fits_by_display_cells_even_when_its_draft_uses_more_bytes() {
    let mut client = editor();
    let text = "e\u{301}".repeat(38) + &"界".repeat(8) + "z";
    paste(&mut client, &text);
    assert!(client.line(7).contains(&format!("{text}▏")));
    client.key(KeyCode::Char('x'));
    assert!(client.line(7).contains("…e\u{301}"));
    assert!(client.line(7).contains("界zx▏"));
    client.resize(96, 28);
    assert!((0..28).any(|y| client.line(y).contains(&format!("{text}x▏"))));
    assert_eq!(
        serde_json::from_str::<Value>(&document(&client)).unwrap()["path"],
        text + "x"
    );
}

#[test]
fn pasted_text_cannot_activate_a_control_or_leak_into_inspection() {
    let mut client = editor();
    let old = client
        .tree()
        .request(Id::Draft(Control::Check), Action::Activate);
    paste(&mut client, "Ω\nq\rSECRET\u{1b}[2J\u{202e}");
    assert!(client.app.jobs.is_empty());
    assert!(client.line(7).contains(r"\u001B"));
    assert!(!format!("{:?}", client.tree()).contains("SECRET"));
    client.resize(32, 12);
    // Keystrokes meant for a hidden field are never global shortcuts.
    client.key(KeyCode::Char('q'));
    client.key(KeyCode::Char('n'));
    client.key(KeyCode::Enter);
    assert!(client.app.preview.modal());
    client.resize(100, 30);
    assert_eq!(client.app.act(&old), None);
    assert!(client.app.jobs.is_empty());
    client.key(KeyCode::Home);
    client.key(KeyCode::Delete);
    client.key(KeyCode::Char('β'));
    client.key(KeyCode::Left);
    client.key(KeyCode::Char('a'));
    client.key(KeyCode::End);
    client.key(KeyCode::Backspace);
    let value = serde_json::from_str::<Value>(&document(&client)).unwrap();
    assert_eq!(value["path"], "aβ\nq\rSECRET\u{1b}[2J");
    client.key(KeyCode::Esc);
    assert!(!client.app.preview.modal());
    client.key(KeyCode::Enter);
    assert_eq!(document(&client), "{}");
}

#[test]
fn check_targets_a_field_without_discarding_the_other_value_and_review_is_read_only() {
    let mut client = editor();
    paste(&mut client, "src/retry.rs");
    client.key(KeyCode::Tab);
    paste(&mut client, "fast");
    client.key(KeyCode::Tab);
    let mut reply = pending(&mut client);
    reply.outcome = Outcome::Invalid {
        reason: "choice at #/depth".into(),
        pointer: "/depth".into(),
    };
    client.app.complete(Completion::Preview(Box::new(reply)));
    client.draw();
    assert!(client.line(3).contains("depth"));
    control(&mut client, 'u');
    paste(&mut client, "quick");
    let before = document(&client);
    assert!(before.contains("src/retry.rs"));
    let reply = pending(&mut client);
    client.app.complete(Completion::Preview(Box::new(reply)));
    client.draw();
    assert_eq!(client.focus(), &Id::Draft(Control::Review));
    paste(&mut client, "\nq");
    client.key(KeyCode::Esc);
    assert_eq!(document(&client), before);
    client.click(46, 16);
    assert!(!client.app.preview.modal());
}

#[test]
fn nested_diagnostics_target_the_parent_field_and_preserve_the_exact_draft() {
    let mut client = editor_for(&json!({
        "required":["path","opts"],
        "properties":{
            "path":{"type":"string"},
            "opts":{"type":"object","properties":{"depth":{"enum":["quick"]}}},
            "opts/depth":{"type":"string"}
        }
    }));
    client.key(KeyCode::F(2));
    control(&mut client, 'u');
    let draft = r#"{"path": "ok", "opts/depth": "valid", "opts": {"depth": "bad"}}"#;
    paste(&mut client, draft);
    let mut reply = pending(&mut client);
    reply.outcome = Outcome::Invalid {
        reason: "choice at #/opts/depth".into(),
        pointer: "/opts/depth".into(),
    };
    client.app.complete(Completion::Preview(Box::new(reply)));
    client.draw();
    assert_eq!(document(&client), draft);
    client.key(KeyCode::F(2));
    assert!(client.line(3).contains(" opts "));
    let value = parse_parameters(document(&client).as_bytes()).unwrap();
    assert_eq!(value, parse_parameters(draft.as_bytes()).unwrap());
}

#[test]
fn a_reply_is_scoped_to_command_revision_project_source_placement_and_edit() {
    for change in 0..8 {
        let mut client = editor();
        let mut reply = pending(&mut client);
        let selection = reply.ticket.selection.as_mut().unwrap();
        match change {
            0 => selection.label = "@workspace//other:command".parse().unwrap(),
            1 => selection.revision = Blake3Digest::from_bytes([2; 32]),
            2 => reply.ticket.project = project("other"),
            3 => reply.ticket.root = "other".parse().unwrap(),
            4 => selection.placement = CommandPlacement::Prompt,
            5 => {
                client.key(KeyCode::Char('x'));
                client.key(KeyCode::Backspace);
            }
            6 => {
                client.key(KeyCode::F(3));
                client.key(KeyCode::F(3));
            }
            _ => {
                client.key(KeyCode::Esc);
                client.key(KeyCode::Enter);
            }
        }
        client.app.complete(Completion::Preview(Box::new(reply)));
        client.draw();
        assert_eq!(client.focus(), &Id::Draft(Control::Input));
    }
}

#[test]
fn the_checked_prompt_keeps_its_place_when_the_same_review_is_resized() {
    let mut client = editor();
    let mut reply = pending(&mut client);
    reply.outcome = Outcome::Checked(vec![host::Section {
        title: "Prompt",
        lines: (1..=80)
            .map(|n| format!("Line {n:02} {} end {n:02}", "x".repeat(60)))
            .collect(),
    }]);
    client.app.complete(Completion::Preview(Box::new(reply)));
    client.draw();
    let area = |c: &Client| c.tree().node(&Id::Draft(Control::Review)).unwrap().bounds;
    client.key(KeyCode::PageDown);
    client.key(KeyCode::PageDown);
    let first = client.line(area(&client).y);
    client.resize(140, 42);
    client.resize(60, 18);
    assert_eq!(client.line(area(&client).y), first);
    client.key(KeyCode::End);
    for (width, height) in [(60, 18), (140, 42), (60, 18)] {
        client.resize(width, height);
        assert!(client.line(area(&client).bottom() - 1).contains("end 80"));
        assert_eq!(client.focus(), &Id::Draft(Control::Review));
    }
}

#[test]
fn review_scrolls_in_both_themes_and_never_exposes_covered_controls() {
    let mut client = editor();
    for _ in 0..2 {
        for (width, height) in [(60, 18), (96, 28), (140, 42)] {
            client.resize(width, height);
            client.action(Id::Draft(Control::Next), Action::Activate);
            let field_row = client.tree().node(&Id::Dialog).unwrap().bounds.y + 3;
            assert!(client.line(field_row).contains("depth"));
            client.key(KeyCode::BackTab);
            assert!(client.line(field_row).contains("path"));
            let mut reply = pending(&mut client);
            reply.outcome = Outcome::Checked(vec![host::Section {
                title: "Prompt",
                lines: (0..100).map(|i| format!("Line {i:02}")).collect(),
            }]);
            client.app.complete(Completion::Preview(Box::new(reply)));
            client.draw();
            let body = client
                .tree()
                .node(&Id::Draft(Control::Review))
                .unwrap()
                .bounds;
            assert!(client.line(body.y).contains("Prompt"));
            assert!(client.line(body.y + 1).contains("Line 00"));
            assert!(client.tree().node(&Id::Quit).is_none());
            client.key(KeyCode::End);
            assert!(client.line(body.bottom() - 1).contains("Line 99"));
            client.key(KeyCode::Esc);
            assert_eq!(client.focus(), &Id::Draft(Control::Input));
        }
        client.key(KeyCode::Esc);
        client.key(KeyCode::Char('t'));
        client.key(KeyCode::Enter);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(20))]
    #[test]
    fn switching_editors_preserves_arbitrary_literal_text(text in ".{0,96}") {
        let mut client = editor();
        control(&mut client, 'u');
        paste(&mut client, &text);
        client.key(KeyCode::F(2));
        let params = parse_parameters(document(&client).as_bytes()).unwrap();
        prop_assert_eq!(params["path"].as_str(), Some(text.as_str()));
        client.key(KeyCode::F(2));
        prop_assert_eq!(parse_parameters(document(&client).as_bytes()).unwrap(), params);
        prop_assert!(client.app.jobs.is_empty());
    }
}
