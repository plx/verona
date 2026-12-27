//! Journeys over a single live Lipan application (#144).

use super::*;
use tui_lipan::automation::{AutomationOptions, AutomationSession, AutomationStep};

#[test]
fn native_tour() {
    for (w, h) in [(60, 18), (96, 28), (140, 42)] {
        let mut session = AutomationSession::with_app(
            app(),
            inspector(GATE),
            (),
            AutomationOptions::default().viewport(w, h),
        )
        .unwrap();
        let plan: serde_json::Value = serde_json::from_slice(include_bytes!(
            "../../../../docs/tui-lipan/inputs/gallery.json"
        ))
        .unwrap();
        for scene in plan["scenes"].as_array().unwrap() {
            for step in scene["steps"].as_array().unwrap() {
                let value = step[1].as_str().unwrap();
                let action = match step[0].as_str().unwrap() {
                    "type" => AutomationStep::type_text(value),
                    "key" => AutomationStep::key(press(match value {
                        "Enter" => KeyCode::Enter,
                        "Escape" => KeyCode::Esc,
                        _ => panic!("{value}"),
                    })),
                    _ => panic!("unknown action"),
                };
                session.execute(action).unwrap();
            }
            let current = session.snapshot();
            let frame = current.frame.plain_text();

            assert_eq!(current.generation, current.semantics.generation);
            assert_eq!(
                current.semantics.nodes().filter(|n| n.focused).count(),
                1,
                "{frame}"
            );
            for landmark in scene["see"].as_array().unwrap() {
                assert!(
                    frame.contains(landmark.as_str().unwrap()),
                    "missing {landmark}\n{frame}"
                );
            }
        }
    }
}

#[test]
fn c1_checkout_provenance() {
    let mut ui = Ui::new(GATE);
    ui.focus("list");
    ui.filter("budgets.session.tokens");
    ui.focus("list");
    assert_eq!(ui.selected().as_deref(), Some("key/budget"));
    ui.enter();
    ui.focus("detail");
    ui.see(&[
        "Checkout",
        "budgets.session.tokens",
        "Merged",
        "5",
        "project · config.toml:7",
        "Applied",
        "50000",
        "user · user.toml:18",
        "host only",
        "Earlier",
    ]);
    ui.esc();
    ui.focus("list");
}

#[test]
fn h1_inclusive() {
    let mut ui = Ui::new(GATE);
    ui.type_text("2");
    ui.see(&[
        "24/24",
        "Review the meeting note",
        "Entrance review complete",
        "West gate confirmed",
    ]);
    ui.jump(10);
    ui.see(&["10/24", "Reading note", "In progress"]);
    ui.absent(&[
        "West gate confirmed",
        "West entrance review",
        "The note says north",
    ]);
    ui.filter("West gate confirmed");
    ui.see(&["No matches"]);
    ui.esc();
    ui.type_text("]");
    ui.see(&["11/24", "North gate", "Completed"]);
    ui.absent(&["Reading note"]);
}

#[test]
fn h3_atomic_transition() {
    let mut ui = Ui::new(GATE);
    ui.type_text("2");
    ui.jump(14);
    ui.see(&["14/24", "R2", "Review A1", "Entrance B1"]);
    ui.type_text("]");
    ui.see(&["15/24", "R3", "Review A1", "Entrance B2"]);
    ui.absent(&["Entrance B1", "R2"]);
    ui.type_text("3 ");
    ui.focus("detail");
    ui.see(&[
        "Retry gate check",
        "context.transition_committed",
        "No client projection",
    ]);
    ui.esc();
    ui.type_text("2[");
    ui.see(&["14/24", "R2", "Review A1", "Entrance B1"]);
    ui.absent(&["Entrance B2", "R3"]);
}

#[test]
fn h5_distinct_cursor() {
    let mut ui = Ui::new(GATE);
    ui.type_text("3");
    ui.filter("CONFIG.APPLIED");
    ui.see(&["24/24", "4 matches"]);
    assert_eq!(
        ui.0.state()
            .page()
            .rows
            .iter()
            .map(|r| r.id(&ui.0.component().data))
            .collect::<Vec<_>>(),
        ["event/2", "event/3", "event/12", "event/14"]
    );
    ui.key(KeyCode::Down);
    ui.key(KeyCode::Down);
    ui.type_text(" ");
    ui.at(24);
    ui.focus("detail");
    ui.see(&["#12", "Refresh ambient settings"]);
    ui.enter();
    ui.at(12);
    assert_eq!(ui.0.state().view(), View::Resolved);
    ui.type_text("3]");
    ui.at(13);
    assert!(ui.0.state().page().query.is_empty());
    assert_eq!(ui.selected().as_deref(), Some("event/13"));
    for value in ["0", "25", "+2", "abc", "18446744073709551616", ""] {
        ui.type_text("g");
        ui.type_text(value);
        ui.enter();
        ui.at(13);
        ui.focus("input");
        ui.see(&["1 to 24"]);
        ui.esc();
    }
    ui.type_text("h");
    ui.at(24);
}

#[test]
fn h6_read_gap() {
    let mut ui = Ui::new(GAP);
    ui.type_text("2");
    ui.see(&["26/26", "State unavailable"]);
    ui.type_text("[3 ");
    ui.see(&["25/26", "Unsupported version", "99"]);
    ui.esc();
    ui.jump(24);
    ui.see(&["24/26", "West gate confirmed"]);
    ui.type_text("h");
    ui.see(&["26/26", "State unavailable"]);
    ui.absent(&["West gate", "R4"]);
    let mut ui = Ui::new(EMPTY);
    ui.see(&["20 sections", "No values supplied"]);
    ui.type_text("2");
    ui.see(&["No session"]);
    ui.type_text("3");
    ui.see(&["No session"]);
    ui.type_text("1");
    ui.focus("list");
}

#[test]
fn c2_key_authority() {
    let mut ui = Ui::new(GATE);
    for (key, id, expected) in [
        (
            "main.effort",
            "effort",
            &[
                "careful",
                "high",
                "personal · personal.toml:4 · profile",
                "careful",
            ][..],
        ),
        (
            "permissions.default_mode",
            "mode",
            &[
                "flags",
                "Earlier sources  ·  5",
                "user.toml:1",
                "config.toml:4",
                "personal.toml:5",
                "local.toml:2",
                "VERONA_PERMISSIONS__DEFAULT_MODE",
            ][..],
        ),
        (
            "lsp.tools",
            "tools",
            &[
                "true",
                "false",
                "host only",
                "local.toml:5",
                "user.toml:27",
                "Host and trusted checkout",
            ][..],
        ),
        (
            "checks.after_edit",
            "check",
            &[
                "untrusted checkout",
                "disallowed",
                "Never run",
                "cargo test --quiet",
            ][..],
        ),
    ] {
        ui.filter(key);
        ui.enter();
        ui.focus("detail");
        assert_eq!(ui.selected(), Some(format!("key/{id}")));
        ui.see(expected);
        ui.esc();
        ui.esc();
    }
}

#[test]
fn c3_diagnostic_return() {
    let mut ui = Ui::new(GATE);
    ui.key(KeyCode::End);
    let before = ui.0.state().page().place();
    ui.filter("AuDiT.EAST");
    ui.see(&["1 match"]);
    assert_eq!(ui.selected().as_deref(), Some("key/reviewer"));
    ui.enter();
    ui.see(&["providers.anthropic.roles.\"audit.east\".effort"]);
    ui.esc();
    ui.type_text("/q123tgdi?[]ho");
    ui.focus("input");
    ui.esc();
    assert_eq!(ui.0.state().view(), View::Settings);
    assert!(ui.0.state().dark);
    assert_eq!(ui.0.state().page().query, "AuDiT.EAST");
    ui.filter("impossible");
    ui.see(&["No matches"]);
    ui.esc();
    assert_eq!(ui.0.state().page().place(), before);
    ui.filter("audit.east");
    let saved = ui.0.state().page().place();
    ui.type_text("d");
    ui.focus("choices");
    ui.see(&[
        "D1",
        "Unknown key. Check the spelling of deny.",
        "project · config.toml:5",
    ]);
    ui.enter();
    ui.focus("detail");
    ui.see(&["permissions.denny", "unknown key"]);
    assert_eq!(ui.selected().as_deref(), Some("key/typo"));
    ui.esc();
    ui.focus("list");
    assert_eq!(ui.0.state().page().query, "audit.east");
    assert_eq!(ui.0.state().page().place(), saved);
    ui.esc();
    assert_eq!(ui.0.state().page().place(), before);
}

#[test]
fn c4_private_and_controls() {
    let mut ui = Ui::new(GATE);
    ui.filter("credentials.openai.env");
    ui.enter();
    ui.see(&["redacted"]);
    ui.absent(&["VT_PRIVATE_"]);
    ui.esc();
    ui.esc();
    ui.filter("release.notes");
    ui.enter();
    ui.see(&[
        "lab.\"release.notes\".heading",
        "Café",
        "東門",
        "e\u{301}",
        "🚲",
        r"\u{1b}",
        r"\u{202e}",
    ]);
    ui.absent(&["\x1b", "\u{202e}", "VT_PRIVATE_"]);
    ui.esc();
    ui.esc();
    for view in ["1", "2", "3"] {
        ui.type_text(view);
        ui.filter("VT_PRIVATE_");
        ui.see(&["No matches"]);
        assert!(ui.0.state().page().rows.is_empty());
        ui.esc();
    }
}

#[test]
fn h2_recorded_only() {
    let mut ui = Ui::new(GATE);
    ui.type_text("2");
    ui.jump(11);
    let active = ui.0.state().page().rows.clone();
    for (n, mode, count) in [
        (11, "default", 2),
        (12, "accept-edits", 3),
        (13, "plan", 3),
        (14, "plan", 4),
    ] {
        if n != 11 {
            ui.type_text("]");
        }
        ui.at(n);
        assert_eq!(ui.0.state().page().rows, active);
        assert_eq!(active.len(), 3);
        ui.type_text("i");
        ui.focus("choices");
        ui.see(&[
            "Recorded settings",
            &format!("{n}/24"),
            "main",
            "Override",
            "not recorded yet",
            "Mode",
            mode,
        ]);
        assert_eq!(ui.0.state().dialog.as_ref().unwrap().count, count);
        if n == 12 {
            ui.key(KeyCode::End);
            ui.type_text("o");
            ui.focus("list");
            assert_eq!(ui.selected().as_deref(), Some("event/12"));
            ui.type_text(" ");
            ui.see(&["No client projection"]);
            ui.esc();
            ui.esc();
            ui.focus("choices");
            ui.at(12);
        }
        ui.esc();
        ui.focus("list");
        ui.type_text("1");
        ui.see(&["Checkout", "careful", "Untrusted"]);
        ui.type_text("2");
    }
    ui.jump(1);
    ui.type_text("i");
    ui.focus("notes");
    ui.see(&["1/24", "not recorded yet"]);
    ui.absent(&["careful", "default"]);
}

#[test]
fn h4_fold_and_origin() {
    let mut ui = Ui::new(GATE);
    ui.type_text("2");
    ui.jump(19);
    ui.key(KeyCode::End);
    ui.see(&["Updated the note", "O2 · Completed"]);
    ui.type_text("]");
    ui.at(20);
    ui.see(&["No open scopes", "2 active", "Entrance review complete"]);
    ui.absent(&["Updated the note", "Entrance B2", "Review A1"]);
    assert_eq!(
        ui.selected().as_deref(),
        Some("card/request"),
        "nearest preceding survivor"
    );
    ui.key(KeyCode::End);
    ui.enter();
    ui.see(&["#20", "Source events"]);
    let place = ui.0.state().page().place();
    ui.type_text("o");
    assert_eq!(ui.selected().as_deref(), Some("event/20"));
    ui.see(&["Journal", "20/24", "Fold the review"]);
    ui.esc();
    ui.focus("detail");
    assert_eq!(ui.0.state().page().place(), place);
    ui.esc();
    ui.type_text("3");
    ui.filter("Updated the note");
    assert_eq!(ui.selected().as_deref(), Some("event/19"));
    ui.at(20);
    ui.esc();
    ui.type_text("2h");
    ui.see(&["24/24", "West gate confirmed"]);
    assert_eq!(ui.selected().as_deref(), Some("card/summary"));
}

#[test]
fn help_isolates_background() {
    let mut ui = Ui::new(GATE);
    ui.type_text("3?");
    ui.focus("notes");
    ui.see(&["Keyboard help"]);
    let page = ui.0.state().page().place();
    ui.key(KeyCode::Up);
    ui.type_text("1g/2h[ti ");
    ui.key(KeyCode::Tab);
    ui.key(KeyCode::BackTab);
    ui.click(29, 0);
    ui.click(1, 5);
    ui.mouse(1, 6, MouseKind::ScrollUp);
    ui.focus("notes");
    ui.at(24);
    assert!(ui.0.state().dark);
    assert!(ui.0.state().edit.is_none());
    assert_eq!(ui.0.state().view(), View::Journal);
    assert_eq!(ui.0.state().page().place(), page);
    ui.esc();
    ui.focus("list");
    ui.absent(&["Keyboard help"]);
}

#[test]
fn pointer_region_and_clipping() {
    let mut ui = Ui::new(GATE);
    ui.click(43, 0);
    assert_eq!(ui.0.state().view(), View::Resolved, "{}", ui.text());
    let first = ui.selected();
    ui.click(10, 3);
    assert_eq!(ui.selected(), first, "caption cannot select a clipped row");
    ui.click(10, 10);
    assert_eq!(
        ui.selected().as_deref(),
        Some("card/summary"),
        "{}",
        ui.text()
    );
    ui.focus("list");
    ui.click(70, 8);
    ui.focus("detail");
    ui.type_text("3");
    ui.at(24);
    ui.key(KeyCode::Home);
    assert_eq!(ui.selected().as_deref(), Some("event/1"));
    ui.mouse(10, 8, MouseKind::ScrollDown);
    assert!(
        ui.0.state().page().top > 0,
        "list wheel should scroll overflowing content"
    );
    let before = ui.selected();
    ui.click(10, 6);
    assert_ne!(ui.selected(), before);
    ui.at(24);
    ui.focus("list");
}

#[test]
fn u1_live_resize() {
    let mut ui = Ui::new(GATE);
    ui.type_text("2");
    ui.jump(15);
    ui.filter("North gate");
    ui.key(KeyCode::End);
    ui.type_text("t");
    assert!(!ui.0.state().dark);
    ui.enter();
    for help in [false, true] {
        if help {
            ui.type_text("?");
        }
        for (w, h) in [
            (140, 42),
            (96, 28),
            (60, 18),
            (38, 9),
            (60, 18),
            (96, 28),
            (140, 42),
        ] {
            ui.resize(w, h);
            ui.at(15);
            assert_eq!(ui.selected().as_deref(), Some("card/read"));
            assert_eq!(ui.0.state().page().query, "North gate");
            assert_eq!(ui.0.state().dialog.is_some(), help);
            if w < 60 {
                ui.see(&["Resize"]);
                ui.focus("resize");
                continue;
            }
            ui.focus(if help { "notes" } else { "detail" });
            ui.see(&["15/24"]);
            if help {
                ui.see(&["Keyboard help"])
            } else {
                ui.see(&["North gate", "Completed"])
            }
        }
    }
    ui.esc();
    ui.focus("detail");
    ui.esc();
    ui.focus("list");
}

#[test]
fn focus_marker_follows_tab() {
    let mut ui = Ui::new(GATE);
    ui.focus("list");
    ui.see(&["▸ Settings", "› roles", "! Untrusted"]);
    let selected = ui.selected();
    let text = ui.text();
    ui.type_text("t");
    assert_eq!(ui.text(), text);
    ui.key(KeyCode::Tab);
    ui.focus("detail");
    ui.see(&["▸ Section", "› roles"]);
    ui.absent(&["▸ Settings"]);
    ui.key(KeyCode::BackTab);
    ui.focus("list");
    assert_eq!(ui.selected(), selected);
    ui.see(&["▸ Settings"]);
}

#[test]
fn anchor_survives_reflow_search_and_link() {
    let mut fixture: serde_json::Value = serde_json::from_slice(GATE).unwrap();
    let long = (0..80)
        .map(|n| format!("row-{n:02}   Review the meeting note and check which gate they used.\n"))
        .collect::<String>();
    fixture["session"]["cards"][0]["body"] = long.into();
    let mut ui = Ui::new(&serde_json::to_vec(&fixture).unwrap());
    ui.type_text("2");
    ui.enter();
    ui.key(KeyCode::PageDown);
    ui.key(KeyCode::PageDown);
    let anchor = ui.0.state().page().anchor;
    assert!(anchor.line > 10);
    let frame = ui.text();
    ui.type_text("?");
    ui.key(KeyCode::End);
    ui.esc();
    ui.focus("detail");
    assert_eq!(ui.text(), frame);
    for (w, h) in [(140, 42), (60, 18), (38, 9), (60, 18), (88, 24), (96, 28)] {
        ui.resize(w, h);
        assert_eq!(ui.0.state().page().anchor, anchor);
        if w >= 60 {
            ui.focus("detail");
            ui.see(&[&format!("row-{:02}", anchor.line - 2)]);
        }
    }
    assert_eq!(ui.text(), frame);
    ui.type_text("o");
    ui.see(&["Highlight #4"]);
    ui.esc();
    assert_eq!(ui.0.state().page().anchor, anchor);
    assert_eq!(ui.text(), frame);
    ui.type_text("/incomplete");
    ui.resize(38, 9);
    ui.resize(96, 28);
    ui.focus("input");
    ui.see(&["incomplete"]);
    ui.esc();
    assert_eq!(ui.text(), frame);
    ui.filter("summary");
    ui.focus("list");
    ui.esc();
    ui.enter();
    assert_eq!(ui.0.state().page().anchor, anchor);
    assert_eq!(ui.text(), frame);
    ui.key(KeyCode::Home);
    ui.esc();
    let before = ui.0.state().page().place();
    ui.mouse(70, 9, MouseKind::ScrollDown);
    assert!(ui.0.state().page().anchor.line > 0);
    assert_eq!(ui.0.state().page().selected(), before.item);
    ui.focus("list");
}

#[test]
fn earlier_sources_and_journal_return() {
    let mut ui = Ui::new(GATE);
    ui.type_text("2");
    ui.jump(11);
    ui.key(KeyCode::End);
    ui.enter();
    ui.see(&[
        "North gate",
        "#9",
        "#10",
        "› #11",
        "Café",
        "The final line belongs",
    ]);
    ui.type_text("o");
    ui.see(&["Highlight #11"]);
    ui.esc();
    ui.key(KeyCode::Left);
    ui.see(&["› #10"]);
    ui.type_text("o");
    assert_eq!(ui.selected().as_deref(), Some("event/10"));
    ui.at(11);
    ui.type_text(" ");
    ui.see(&["Active at #11", "› North gate"]);
    ui.type_text("o");
    assert_eq!(ui.selected().as_deref(), Some("card/read"));
    ui.esc();
    ui.focus("detail");
    assert_eq!(ui.selected().as_deref(), Some("event/10"));
    ui.esc();
    ui.focus("list");
    ui.esc();
    ui.focus("detail");
    ui.see(&["› #10"]);
    ui.key(KeyCode::Right);
    ui.see(&["› #11"]);
}

#[test]
fn section_jump_and_preserved_places() {
    let mut ui = Ui::new(GATE);
    ui.type_text("s");
    ui.see(&["Jump to section", "roles", "providers"]);
    ui.focus("choices");
    ui.key(KeyCode::End);
    ui.enter();
    assert_eq!(ui.selected().as_deref(), Some("section/lab"));
    ui.see(&["Custom", "Unregistered"]);
    ui.key(KeyCode::Down);
    ui.enter();
    ui.see(&["unknown section"]);
    let checkout = ui.0.state().page().place();
    ui.type_text("3");
    ui.key(KeyCode::PageUp);
    let journal = ui.0.state().page().place();
    ui.type_text("1");
    ui.focus("detail");
    assert_eq!(ui.0.state().page().place(), checkout);
    ui.type_text("23");
    assert_eq!(ui.0.state().page().place(), journal);
    ui.type_text("2[3");
    assert_eq!(ui.selected().as_deref(), Some("event/23"));
    ui.type_text("1s");
    ui.key(KeyCode::Home);
    ui.enter();
    ui.focus("list");
    ui.see(&["roles", "No values supplied."]);
}

#[test]
fn gap_replaces_recorded_settings() {
    let mut ui = Ui::new(GAP);
    ui.type_text("2i");
    ui.see(&["26/26", "Recorded settings unavailable"]);
    ui.absent(&["default", "plan", "main"]);
    ui.esc();
    ui.type_text("[");
    ui.see(&["State unavailable", "25/26"]);
    ui.type_text("3i");
    ui.see(&["25/26", "Recorded settings unavailable"]);
    ui.esc();
    ui.jump(24);
    ui.type_text("i");
    ui.see(&["24/26", "main", "default"]);
    ui.esc();
    ui.type_text("hi");
    ui.see(&["26/26", "Recorded settings unavailable"]);
    ui.absent(&["main", "default"]);
}

#[test]
fn diagnostics_own_arrow_keys() {
    let mut ui = Ui::new(GATE);
    ui.key(KeyCode::End);
    let before = ui.0.state().page().place();
    ui.type_text("d");
    ui.focus("choices");
    ui.key(KeyCode::Down);
    ui.see(&[
        "D2",
        "The project supplied a host-only budget.",
        "config.toml:7",
    ]);
    assert_eq!(ui.0.state().dialog.as_ref().unwrap().cursor, 1);
    assert_eq!(
        ui.0.state().page().place(),
        before,
        "Down in Diagnostics moved Settings"
    );
    ui.key(KeyCode::Tab);
    ui.focus("notes");
    ui.key(KeyCode::BackTab);
    ui.focus("choices");
    ui.esc();
    ui.focus("list");
    assert_eq!(ui.0.state().page().place(), before);
}

#[test]
fn text_entry_keeps_ownership() {
    let mut ui = Ui::new(GATE);
    ui.type_text("/qq");
    ui.key(KeyCode::Backspace);
    ui.click(43, 0);
    ui.click(12, 8);
    ui.focus("input");
    ui.0.send_paste("1\n2di?[]hoq").unwrap();
    ui.focus("input");
    ui.see(&["Enter  Accept", "2di?[]hoq"]);
    assert_eq!(ui.0.state().view(), View::Settings);
    ui.esc();
    ui.see(&["▸ Settings", "› roles"]);
    ui.esc();
    ui.focus("list");
}

#[test]
fn split_width_after_single_pane_transition() {
    let mut ui = Ui::new(GATE);
    ui.type_text("2");
    ui.resize(60, 18);
    ui.jump(14);
    ui.resize(88, 24);
    ui.jump(20);
    ui.key(KeyCode::Tab);
    ui.focus("detail");
    ui.see(&[
        "▸ Entry",
        "Entrance review complete",
        "Review the meeting note",
        "20/24",
    ]);
}

#[test]
fn clear_search_falls_back_in_the_unfiltered_order() {
    let mut ui = Ui::new(GATE);
    ui.type_text("2");
    ui.jump(11);
    ui.key(KeyCode::End);
    assert_eq!(ui.selected().as_deref(), Some("card/read"));
    ui.filter("North gate");
    ui.type_text("[");
    ui.see(&["10/24", "No matches"]);
    ui.esc();
    ui.see(&["Reading note", "Check both entrances"]);
    assert_eq!(ui.selected().as_deref(), Some("card/plan"));
    ui.enter();
    ui.type_text("o");
    assert_eq!(ui.selected().as_deref(), Some("event/7"));
}

#[test]
fn selecting_a_visible_row_keeps_the_resized_window() {
    let mut ui = Ui::mount(inspector(GATE), 140, 42);
    ui.type_text("3");
    ui.key(KeyCode::Home);
    ui.key(KeyCode::End);
    ui.resize(60, 18);
    let first = ui
        .text()
        .lines()
        .position(|s| s.contains("Updated the note"))
        .unwrap();
    for (line, event) in [(first, 19), (first + 5, 21), (first + 10, 24)] {
        ui.click(12, line as u16);
        ui.at(24);
        assert_eq!(ui.selected(), Some(format!("event/{event}")));
        assert!(
            ui.text()
                .lines()
                .nth(first)
                .unwrap()
                .contains("Updated the note")
        );
    }
}

#[test]
fn comparison_checkbox_uses_the_theme_and_accepts_clicks() {
    let mut ui = Ui::new(GATE);
    ui.type_text("2");
    ui.jump(12);
    for _ in 0..2 {
        ui.type_text("ti");
        let p = ui.0.component().palette(ui.0.state());
        for marker in ["[ ] v", "[x] v"] {
            let text = ui.text();
            let (y, line) = text
                .lines()
                .enumerate()
                .find(|(_, line)| line.contains(marker))
                .unwrap();
            let x = line.chars().position(|c| c == 'v').unwrap() as u16;
            let frame = ui.0.capture_frame();
            let cell = frame.cell(x, y as u16);
            assert_eq!((cell.fg, cell.bg), (p.text, p.surface));
            ui.click(x, y as u16);
        }
        ui.focus("choices");
        ui.see(&["Applied layers"]);
        ui.esc();
    }
}

#[test]
fn recorded_comparison_round_trip() {
    let mut ui = Ui::mount(inspector(GATE), 60, 18);
    ui.type_text("2");
    ui.jump(12);
    ui.filter("North gate");
    ui.enter();
    ui.key(KeyCode::End);
    let before = ui.0.state().page().place();
    assert!(before.anchor.line > 0);
    let frame = ui.text();
    ui.type_text("i");
    ui.see(&["v  Changes since previous event", "12/24", "Applied layers"]);
    ui.key(KeyCode::End);
    let layers = ui.text();
    ui.type_text("v");
    ui.focus("notes");
    ui.see(&[
        "12/24",
        "Event #11 → #12",
        "default → accept-edits",
        "Added #12",
    ]);
    ui.type_text("o]h3");
    ui.enter();
    ui.key(KeyCode::Tab);
    ui.focus("notes");
    ui.at(12);
    ui.resize(96, 28);
    ui.see(&["Event #11 → #12", "default → accept-edits"]);
    ui.resize(60, 18);
    ui.type_text("v");
    ui.focus("choices");
    assert_eq!(ui.text(), layers);
    ui.type_text("v");
    ui.esc();
    ui.focus("detail");
    assert_eq!(ui.0.state().page().query, "North gate");
    assert_eq!(ui.0.state().page().place(), before);
    assert_eq!(ui.text(), frame);

    ui.type_text("3");
    ui.filter("config.applied");
    ui.key(KeyCode::End);
    let journal = ui.text();
    ui.type_text("iv");
    ui.see(&["Event #11 → #12", "Added #12"]);
    ui.esc();
    ui.focus("list");
    ui.at(12);
    assert_eq!(ui.selected().as_deref(), Some("event/14"));
    assert_eq!(ui.text(), journal);
}

#[test]
fn comparison_across_damage_and_first_event() {
    let mut ui = Ui::new(GAP);
    ui.type_text("2");
    for n in [26, 25, 24, 1, 26] {
        ui.jump(n);
        ui.type_text("iv");
        ui.at(n);
        match n {
            1 => {
                ui.see(&["No previous event"]);
                ui.absent(&["#0", "unavailable"]);
            }
            24 => {
                ui.see(&["Event #23 → #24", "No recorded settings changed"]);
                ui.absent(&["unavailable"]);
            }
            _ => {
                ui.see(&[&format!("Recorded settings unavailable at #{n}")]);
                ui.absent(&["No recorded settings changed", "default", "main"]);
            }
        }
        ui.esc();
    }
}

#[test]
fn comparison_uses_adjacent_events_even_with_sparse_states() {
    let mut fixture: serde_json::Value = serde_json::from_slice(GATE).unwrap();
    let states = fixture["session"]["states"].as_array_mut().unwrap();
    states[10]["error"] = "damaged".into();
    states[12]["recorded"]["model_override"] = "small".into();
    states[12]["recorded"]["role"] = serde_json::Value::Null;
    states[12]["recorded"]["layers"] = serde_json::json!([2, 3]);
    states[13]["recorded"]["layers"] = serde_json::json!([3, 2]);
    states.remove(14);
    let mut ui = Ui::new(&serde_json::to_vec(&fixture).unwrap());
    ui.type_text("2");
    ui.jump(12);
    ui.type_text("iv");
    ui.see(&["Event #11 → #12", "Recorded settings unavailable at #11"]);
    ui.absent(&["Added #12", "default → accept-edits"]);
    ui.esc();
    ui.type_text("]iv");
    ui.see(&[
        "main → not recorded yet",
        "not recorded yet → small",
        "Removed #12",
    ]);
    ui.esc();
    ui.type_text("]iv");
    ui.see(&["small → not recorded yet", "#2 #3 → #3 #2"]);
    ui.esc();
    ui.type_text("]iv");
    ui.see(&["Event #14 → #15", "No recorded settings changed"]);
    ui.absent(&["small"]);
}
