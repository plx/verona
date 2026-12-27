//! Acceptance through the production Crossterm event path (#144).

use super::*;
use KeyCode::*;

#[test]
fn c1_checkout_budget() {
    let mut r = Rig::new("gate");
    r.sees(&["Checkout", "careful", "Untrusted"]);
    r.filter("budgets.session.tokens");
    assert_eq!(r.focus(), "key/budget");
    assert_eq!(r.app.page().focus, Focus::List);
    r.key(Enter);
    assert_eq!(r.focus(), "detail/key/budget");
    r.sees(&[
        "budgets.session.tokens",
        "Merged      5",
        "project · config.toml:7",
        "Applied     50000",
        "Authority   user · user.toml:18",
        "! host only",
        "EARLIER SOURCES  1",
        "1  user · user.toml:18",
        "verona-core",
    ]);
    r.key(Esc);
    assert_eq!(r.focus(), "key/budget");
    r.key(Esc);
    assert_eq!(r.focus(), "section/roles");
    r.sees(&["No values supplied"]);
    assert!(r.host.effects.is_empty());
}

#[test]
fn c2_field_authority_precedence_and_blocked_check() {
    let mut r = Rig::new("gate");
    r.resize(140, 42);
    for (query, expected) in [
        (
            "main.effort",
            &[
                "Merged      high",
                "personal · personal.toml:4 · profile careful",
                "1  user · user.toml:6",
                "2  project · config.toml:12",
            ][..],
        ),
        (
            "default_mode",
            &[
                "flags",
                "EARLIER SOURCES  5",
                "1  user",
                "2  project",
                "3  personal",
                "4  local",
                "5  env · VERONA_PERMISSIONS__DEFAULT_MODE",
            ],
        ),
        (
            "lsp.tools",
            &[
                "Merged      true",
                "Applied     false",
                "! host only",
                "Host and trusted checkout",
            ],
        ),
        (
            "checks.after_edit",
            &[
                "cargo test --quiet",
                "untrusted checkout",
                "disallowed",
                "Blocked",
            ],
        ),
    ] {
        r.filter(query);
        r.key(Enter);
        r.sees(expected);
        r.key(Esc);
    }
    assert!(r.host.effects.is_empty());
}

#[test]
fn c3_diagnostic_restores_conflicting_filter_and_anchor() {
    let mut r = Rig::new("gate");
    r.resize(60, 18);
    r.key(End);
    let original = r.screen();
    r.filter("AUDIT.EAST");
    assert_eq!(r.selected(), "key/reviewer");
    assert_eq!(r.app.page().rows.len(), 1);
    r.key(Enter);
    r.sees(&["providers.anthropic.roles.\"audit.east\".effort"]);
    r.key(Esc);
    let before = r.screen();
    r.type_text("/q23tg?do[]is");
    assert_eq!(r.app.nav.view, View::Settings);
    assert!(!r.app.light);
    assert_eq!(r.app.n, 24);
    r.key(Esc);
    assert_eq!(r.screen(), before);
    r.filter("q23tg?do[]is");
    r.sees(&["No matches"]);
    r.type_text("d");
    r.sees(&[
        "Checkout diagnostics",
        "D1",
        "Unknown key",
        "project · config.toml:5",
    ]);
    r.key(Enter);
    r.sees(&["permissions.denny", "unknown key"]);
    assert_eq!(r.focus(), "detail/key/typo");
    r.key(Esc);
    r.sees(&["q23tg?do[]is", "No matches"]);
    r.key(Esc);
    assert_eq!(r.screen(), original);
    r.filter("permissions");
    r.key(End);
    let filtered = r.screen();
    r.type_text("d");
    r.key(Down);
    r.key(Enter);
    assert_eq!(r.focus(), "detail/key/budget");
    r.key(Esc);
    assert_eq!(r.screen(), filtered);
}

#[test]
fn c4_redaction_controls_and_search_surface() {
    for name in ["gate", "gap"] {
        let mut r = Rig::new(name);
        r.resize(140, 42);
        assert!(!format!("{:?}", r.app.data).contains("VT_PRIVATE_"));
        r.filter("credentials.openai.env");
        r.key(Enter);
        r.sees(&["redacted"]);
        r.lacks(&["VT_PRIVATE_"]);
        r.key(Esc);
        r.filter("release.notes");
        r.key(Enter);
        r.sees(&[
            "lab.\"release.notes\".heading",
            "Café",
            "東",
            "門",
            "e\u{301}",
            "🚲",
            "\\u{001B}[35mReview\\u{202E}",
        ]);
        r.lacks(&["\u{001b}", "\u{202e}", "VT_PRIVATE_"]);
        let buf = r.buffer();
        let find = |symbol: &str| {
            buf.content
                .iter()
                .position(|c| c.symbol() == symbol)
                .unwrap()
        };
        for glyph in ["東", "門", "🚲"] {
            let i = find(glyph);
            assert_eq!(buf.content[i + 1].symbol(), " ");
        }
        assert!(buf.content.iter().all(|c| c.symbol() != "\u{301}"));
        r.key(Esc);
        for view in ["1", "2", "3"] {
            r.type_text(view);
            r.filter("VT_PRIVATE_");
            assert!(r.app.page().rows.is_empty());
            r.sees(&["No matches"]);
            r.key(Esc);
            assert!(
                !serde_json::to_string(r.tree())
                    .unwrap()
                    .contains("VT_PRIVATE_")
            );
        }
    }
}

#[test]
fn h1_no_future_results_or_titles() {
    let mut r = Rig::new("gate");
    r.type_text("2");
    r.sees(&[
        "24/24",
        "Review the meeting note",
        "Entrance review complete",
        "West gate confirmed",
    ]);
    assert_eq!(r.app.page().rows.len(), 3);
    r.go(10);
    r.key(End);
    r.key(Enter);
    r.sees(&[
        "10/24",
        "Reading note",
        "In progress",
        "R2",
        "Entrance B1",
        "#9",
        "#10",
    ]);
    for future in [
        "West gate confirmed",
        "North gate",
        "Completed.",
        "West entrance review",
        "Use the west",
    ] {
        r.lacks(&[future]);
        assert!(!serde_json::to_string(r.tree()).unwrap().contains(future));
        r.filter(future);
        r.sees(&["No matches"]);
        r.key(Esc);
    }
    r.type_text("]");
    assert_eq!(
        r.selected(),
        "card/plan",
        "running disappeared, choose a predecessor"
    );
    r.key(End);
    r.key(Enter);
    r.sees(&[
        "11/24",
        "North gate",
        "O1 · Completed.",
        "#9  #10  #11",
        "Monday",
        "The final line",
    ]);
    let before = r.screen();
    r.type_text("o");
    assert_eq!(r.focus(), "event/11");
    r.key(Esc);
    assert_eq!(r.screen(), before);
    r.go(1);
    r.sees(&["1/24", "No entries yet"]);
    r.type_text("i");
    r.sees(&["not recorded yet"]);
}

#[test]
fn h2_recorded_modes_layers_and_checkout() {
    let mut r = Rig::new("gate");
    r.filter("default_mode");
    let checkout = r.screen();
    r.type_text("2");
    r.go(11);
    let cards = r.app.page().rows.clone();
    assert_eq!(cards.len(), 3);
    for (n, mode, layers) in [
        (11, "default", 2),
        (12, "accept-edits", 3),
        (13, "plan", 3),
        (14, "plan", 4),
    ] {
        if n > 11 {
            r.type_text("]");
        }
        assert_eq!(r.app.n, n);
        assert_eq!(r.app.page().rows, cards);
        let old = r.focus().to_owned();
        r.type_text("i");
        r.sees(&[
            "Recorded settings",
            &format!("{n}/24"),
            &format!("Mode        {mode}"),
            "main",
        ]);
        assert_eq!(r.node("choices").total, Some(layers));
        if n == 12 {
            assert_eq!(r.focus(), "layer/12");
            r.type_text("o");
            assert_eq!(r.focus(), "event/12");
            r.sees(&[
                "config.applied",
                "none · internal",
                "Refresh ambient settings",
            ]);
            r.key(Esc);
            assert_eq!(r.focus(), "layer/12");
        }
        if n == 14 {
            r.sees(&["explicit mode survives"]);
        }
        r.key(Esc);
        assert_eq!(r.focus(), old);
        r.type_text("1");
        assert_eq!(r.screen(), checkout);
        r.type_text("2");
    }
}

#[test]
fn h3_atomic_retry_and_unprojected_event() {
    let mut r = Rig::new("gate");
    r.type_text("2");
    r.go(14);
    r.key(End);
    r.sees(&["14/24", "R2", "Review A1", "Entrance B1"]);
    r.lacks(&["R3", "Entrance B2"]);
    let before = r.screen();
    r.type_text("]");
    r.sees(&["15/24", "R3", "Review A1", "Entrance B2", "North gate"]);
    r.lacks(&["R2", "Entrance B1"]);
    assert_eq!(r.selected(), "card/read");
    let semantic = serde_json::to_string(r.tree()).unwrap();
    assert!(semantic.contains("Entrance B2"));
    assert!(!semantic.contains("Entrance B1"));
    r.type_text("3 ");
    assert_eq!(r.focus(), "detail/event/15");
    r.sees(&[
        "Retry gate check",
        "none · internal",
        "context.transition_committed",
        "R2 → R3",
    ]);
    r.key(Esc);
    r.type_text("2[");
    assert_eq!(r.screen(), before);
}

#[test]
fn h4_summary_and_both_directions_of_origin_navigation() {
    let mut r = Rig::new("gate");
    r.type_text("2");
    r.go(19);
    r.key(End);
    r.sees(&[
        "Updated the note",
        "O2 · Completed.",
        "+ Meet at the west gate.",
    ]);
    r.type_text("]");
    assert_eq!(r.app.page().rows.len(), 2);
    assert_eq!(r.selected(), "card/request");
    r.sees(&["20/24", "No open scopes", "Entrance review complete"]);
    r.lacks(&["Updated the note", "Entrance B", "Review A1"]);
    r.key(End);
    r.key(Enter);
    let before = r.screen();
    r.type_text("o");
    assert_eq!(r.focus(), "event/20");
    r.key(Esc);
    assert_eq!(r.screen(), before);
    r.type_text("3");
    r.filter("Updated the note");
    assert_eq!(r.focus(), "event/19");
    r.key(Esc);
    r.sees(&["20/24", "Fold the review"]);
    r.type_text(" o");
    assert_eq!(r.focus(), "detail/card/summary");
    r.key(Esc);
    assert_eq!(r.focus(), "detail/event/20");
    r.key(Esc);
    r.type_text("2h");
    r.sees(&["24/24", "West gate confirmed"]);
}

#[test]
fn h5_journal_selection_pin_effects_and_rejected_jumps() {
    let mut r = Rig::new("gate");
    r.type_text("3");
    assert_eq!(r.host.effects, [Effect::Open(View::Journal)]);
    r.filter("CONFIG.applied");
    assert_eq!(&*r.app.page().rows, &[2, 3, 12, 14].map(Item::Event));
    r.key(Down);
    r.key(Down);
    r.sees(&["24/24", "Browsing #12"]);
    r.type_text(" ");
    r.sees(&[
        "09:00:12Z",
        "Schema",
        "v1",
        "none · internal",
        "Global · object G2",
    ]);
    assert_eq!(r.focus(), "detail/event/12");
    assert_eq!(r.app.n, 24);
    assert_eq!(r.host.effects.len(), 1);
    r.key(Esc);
    r.key(Enter);
    assert_eq!(r.app.n, 12);
    r.sees(&["12/24", "Historical"]);
    assert!(
        matches!(&r.host.effects[1..],[Effect::Apply(12),Effect::Read(req),Effect::Open(View::Resolved)] if req.n==12)
    );
    r.type_text("3");
    r.sees(&["CONFIG.applied"]);
    assert_eq!(r.focus(), "event/12");
    r.type_text("]");
    assert_eq!(r.focus(), "event/13");
    assert_eq!(r.app.n, 13);
    assert!(r.app.page().query.is_empty());
    r.sees(&["Explicit plan mode", "13/24", "◆"]);
    for view in ["3", "2"] {
        r.type_text(view);
        let effects = r.host.effects.len();
        for bad in [
            "0",
            "25",
            "-1",
            "+1",
            "not-a-number",
            "18446744073709551616",
            "",
        ] {
            r.submit(&format!("g{bad}"));
            r.sees(&["! Enter 1–24"]);
            assert_eq!(r.app.n, 13);
            assert_eq!(r.host.effects.len(), effects);
            r.key(Esc);
        }
    }
    r.type_text("3");
    r.key(Home);
    r.type_text("23");
    assert_eq!(
        r.selected(),
        "event/1",
        "unchanged N retains journal browsing"
    );
    r.type_text("2[3");
    assert_eq!(r.selected(), "event/12", "a new N resynchronizes the list");
}

#[test]
fn h6_gap_unknown_schema_and_empty_checkout() {
    let mut r = Rig::new("gap");
    r.type_text("2");
    r.sees(&["26/26", "State unavailable from #25"]);
    r.type_text("[");
    r.sees(&["25/26", "State unavailable from #25"]);
    r.type_text("3 ");
    r.sees(&[
        "artifact.recorded",
        "Unsupported version 99",
        "Payload withheld",
        "09:00:25Z",
    ]);
    r.lacks(&["VT_PRIVATE_", "none · internal"]);
    r.key(Esc);
    r.key(End);
    r.sees(&["After unreadable record", "25/26"]);
    r.go(24);
    r.sees(&["24/26", "West gate confirmed"]);
    r.type_text("i");
    r.sees(&["main", "default"]);
    r.key(Esc);
    r.type_text("hi");
    r.sees(&["26/26", "Recorded settings unavailable"]);
    r.lacks(&["West gate confirmed", "main", "default"]);
    assert!(
        !serde_json::to_string(r.tree())
            .unwrap()
            .contains("West gate")
    );
    let mut r = Rig::new("empty");
    r.sees(&["20 sections", "No values supplied"]);
    r.type_text("d");
    r.sees(&["No diagnostics"]);
    r.key(Esc);
    r.type_text("2h]i");
    r.sees(&["No session"]);
    r.type_text("3[");
    r.sees(&["No session"]);
    assert_eq!(r.app.n, 0);
    assert!(r.send(key_event(Char('q'))));
}

#[test]
fn compare_recorded_from_scrolled_detail_and_filtered_journal() {
    let mut r = Rig::mount(fixture("gate"), 60, 18);
    r.type_text("2");
    r.go(12);
    r.filter("North gate");
    r.key(Enter);
    r.key(End);
    let anchor = r.app.page().anchor;
    assert!(anchor.line > 0);
    let detail = r.screen();
    let effects = r.host.effects.clone();
    r.type_text("i");
    r.sees(&["v Changes", "Tab Focus", "Esc Close"]);
    r.key(Up);
    assert_eq!(r.focus(), "layer/3");
    let values = r.screen();
    r.type_text("v");
    r.sees(&[
        "12/24",
        "#11 → #12",
        "default → accept-edits",
        "Added #12",
        "v Values",
    ]);
    assert_eq!(r.focus(), "text/Recorded");
    r.type_text("o]h");
    r.key(Enter);
    r.key(Tab);
    r.type_text("v");
    assert_eq!(r.focus(), "layer/3");
    assert_eq!(r.screen(), values);
    r.key(Esc);
    assert_eq!(r.focus(), "detail/card/read");
    assert_eq!(r.app.page().query, "North gate");
    assert_eq!(r.app.page().anchor, anchor);
    assert_eq!(r.screen(), detail);
    assert_eq!(r.host.effects, effects);

    r.type_text("3");
    r.filter("config.applied");
    r.key(End);
    let journal = r.screen();
    r.type_text("iv");
    r.sees(&["#11 → #12", "Added #12"]);
    r.key(Esc);
    assert_eq!(r.focus(), "event/14");
    assert_eq!(r.app.n, 12);
    assert_eq!(r.screen(), journal);
}

#[test]
fn compare_recorded_boundaries_exclude_unrelated_transition() {
    let mut r = Rig::new("gate");
    r.type_text("2");
    for (n, title, changes) in [
        (14, "#13 → #14", "Layers  Added #14"),
        (15, "#14 → #15", "No recorded settings changed."),
        (1, "Changes   #1", "No previous event."),
        (
            2,
            "#1 → #2",
            "Role  not recorded yet → main\nMode  not recorded yet → default\nLayers  Added #2",
        ),
    ] {
        r.go(n);
        r.type_text("iv");
        r.sees(&[title]);
        assert_eq!(r.node("text/Recorded").description, changes);
        assert_eq!(r.app.n, n);
        r.key(Esc);
    }
    assert!(
        !r.host
            .effects
            .iter()
            .any(|e| matches!(e, Effect::Read(req) if req.n == 0))
    );
}

#[test]
fn compare_damaged_archive_recovers_without_stale_changes() {
    let mut r = Rig::new("gap");
    r.type_text("2");
    for n in [26, 25, 24, 26] {
        r.go(n);
        r.type_text("iv");
        let message = if n == 24 {
            "No recorded settings changed.".into()
        } else {
            format!("History unavailable at #{n}.")
        };
        r.sees(&[&format!("{n}/26"), &message]);
        assert_eq!(r.node("text/Recorded").description, message);
        r.key(Esc);
    }
}

#[test]
fn compare_while_pending_ignores_late_and_same_position_replies() {
    let mut r = Rig::new("gate");
    r.host.hold = true;
    r.type_text("2");
    r.go(12);
    r.go(14);
    r.go(12);
    r.type_text("iv");
    r.app.deliver(r.host.pending.remove(0));
    r.draw();
    r.sees(&["Reading history"]);
    r.lacks(&["accept-edits", "Added", "plan"]);
    r.app.deliver(r.host.pending.pop().unwrap());
    r.draw();
    r.sees(&["#11 → #12", "default → accept-edits", "Added #12"]);
    let current = r.screen();
    r.app.deliver(r.host.pending.pop().unwrap());
    r.draw();
    assert_eq!(r.screen(), current);
    r.type_text("v");
    assert_eq!(r.focus(), "layer/12");
}

#[test]
fn pending_recorded_dialog_follows_the_latest_layer_on_delivery() {
    let mut r = Rig::new("gate");
    r.host.hold = true;
    r.type_text("2");
    r.go(15);
    r.type_text("i");
    r.sees(&["Reading history"]);
    assert_eq!(r.focus(), "text/Recorded");
    r.app.deliver(r.host.pending.pop().unwrap());
    r.draw();
    assert_eq!(r.focus(), "layer/14");
    r.type_text("o");
    assert_eq!(r.focus(), "event/14");
    r.sees(&["Browsing #14", "Pinned #15"]);
    assert_eq!(r.app.n, 15);
}

#[test]
fn u2_late_read_cannot_replace_current_panels() {
    let mut r = Rig::new("gate");
    r.host.hold = true;
    r.type_text("2");
    r.go(11);
    r.sees(&["Reading history"]);
    r.lacks(&["West gate confirmed"]);
    r.go(15);
    assert_eq!(r.host.pending.len(), 2);
    let fast = r.host.pending.pop().unwrap();
    r.app.deliver(fast);
    r.draw();
    r.sees(&["15/24", "Entrance B2", "R3"]);
    assert!(
        r.tree()
            .announcement
            .as_deref()
            .unwrap()
            .contains("Permission mode plan")
    );
    r.type_text("i");
    let current = r.screen();
    r.app.deliver(r.host.pending.pop().unwrap());
    r.draw();
    assert_eq!(r.screen(), current);
    r.sees(&["15/24", "Mode        plan"]);
    assert_eq!(r.focus(), "layer/14");
    r.key(Esc);
    r.sees(&["15/24", "R3", "Entrance B2"]);
    r.lacks(&["Entrance B1"]);
    // Also reject a late response when N was subsequently requested again.
    r.go(11);
    r.go(15);
    r.go(11);
    r.app.deliver(r.host.pending.remove(0));
    r.draw();
    r.sees(&["Reading history"]);
    r.app.deliver(r.host.pending.pop().unwrap());
    r.draw();
    r.sees(&["11/24", "R2", "Entrance B1"]);
}

#[test]
fn u1_resize_detail_and_help_keep_logical_anchors() {
    let mut r = Rig::new("gate");
    r.type_text("2");
    r.go(15);
    r.resize(60, 18);
    r.filter("North gate");
    r.key(Enter);
    r.key(End);
    let anchor = r.app.page().anchor;
    assert!(anchor.line > 0);
    let detail = r.screen();
    for (w, h) in [(96, 28), (140, 42), (38, 9), (140, 42), (96, 28), (60, 18)] {
        r.resize(w, h);
        assert_eq!(r.app.page().anchor, anchor);
        assert_eq!(r.app.n, 15);
        assert_eq!(r.selected(), "card/read");
        assert_eq!(r.app.page().query, "North gate");
        if w == 38 {
            r.sees(&["Resize to 60"]);
        } else {
            r.sees(&["15/24", "Historical", "Entry detail", "Events"]);
            assert_eq!(r.focus(), "detail/card/read");
        }
    }
    assert_eq!(r.screen(), detail);
    r.type_text("?");
    r.key(PageDown);
    let help = r.screen();
    let help_anchor = r.app.modal.as_ref().unwrap().anchor;
    assert!(help_anchor.line > 0);
    for (w, h) in [
        (96, 28),
        (140, 42),
        (38, 9),
        (60, 18),
        (140, 42),
        (96, 28),
        (60, 18),
    ] {
        r.resize(w, h);
        assert_eq!(r.app.modal.as_ref().unwrap().anchor, help_anchor);
        assert_eq!(r.app.page().anchor, anchor);
        assert_eq!(r.app.n, 15);
        if w != 38 {
            assert_eq!(r.focus(), "text/Help");
            r.sees(&["Keyboard shortcuts"]);
        }
    }
    assert_eq!(r.screen(), help);
    r.key(Esc);
    assert_eq!(r.screen(), detail);
    r.key(Esc);
    let list = r.screen();
    let bg = r.buffer()[(0, 0)].bg;
    r.type_text("t");
    assert_ne!(r.buffer()[(0, 0)].bg, bg);
    assert_eq!(r.screen(), list);
    assert_eq!(r.focus(), "card/read");
    r.resize(38, 9);
    assert!(r.send(key_event(Char('q'))));
}

#[test]
fn overlay_owns_arrows_and_pointer() {
    let mut r = Rig::new("gate");
    r.type_text("2");
    r.go(15);
    r.type_text("3");
    let prior = r.screen();
    let selected = r.selected().to_string();
    let behind = r.node("event/16").bounds;
    let tab = r.node("tab/Settings").bounds;
    r.type_text("?");
    r.key(Down);
    assert_eq!(
        r.selected(),
        selected,
        "Down escaped Help and changed the underlying journal row"
    );
    r.type_text("qt12h]g/do");
    r.key(Tab);
    r.key(BackTab);
    r.click(tab.x, tab.y);
    r.click(behind.x, behind.y);
    r.send(mouse(MouseEventKind::ScrollDown, behind.x, behind.y));
    assert_eq!(r.focus(), "text/Help");
    assert!(!r.app.light);
    assert_eq!(r.app.nav.view, View::Journal);
    assert_eq!(r.app.n, 15);
    assert_eq!(r.selected(), selected);
    r.key(Esc);
    assert_eq!(r.screen(), prior);
    r.sees(&["▸ All events"]);
    assert_eq!(r.focus(), "event/15");
}

#[test]
fn resized_journal_keeps_clicked_row_in_place() {
    let mut r = Rig::new("gate");
    r.resize(140, 42);
    r.type_text("3");
    r.key(Home);
    r.key(End);
    r.resize(60, 18);
    let hit = r.node("event/19").visible_bounds;
    r.click(hit.x, hit.y + 1);
    assert_eq!(r.focus(), "event/19");
    assert_eq!(r.app.n, 24);
    assert_eq!(r.node("event/19").visible_bounds, hit);
    assert!(lines(r.buffer())[hit.y as usize].contains("Updated the note"));
}

#[test]
fn pointer_navigation_wheel_and_clipped_click() {
    let mut r = Rig::new("gate");
    let tab = r.node("tab/Journal").bounds;
    r.click(tab.x + 1, tab.y);
    assert_eq!(r.host.effects, [Effect::Open(View::Journal)]);
    assert_eq!(r.focus(), "event/24");
    r.resize(60, 18);
    let first = r.node("event/19").bounds;
    r.click(first.x, first.y + 1);
    assert_eq!(r.focus(), "event/19");
    r.sees(&["Browsing #19", "24/24"]);
    let last = r.node("event/24").bounds;
    r.click(last.x + 2, last.y + last.height);
    assert_eq!(
        r.selected(),
        "event/19",
        "an unpainted partial row is not a target"
    );
    r.send(mouse(MouseEventKind::ScrollDown, first.x, first.y));
    assert_eq!(r.focus(), "event/20");
    assert_eq!(r.app.n, 24);
    // Selection is inside the window. The wheel moves the actual viewport.
    r.send(mouse(MouseEventKind::ScrollUp, first.x, first.y));
    assert_eq!(r.focus(), "event/19");
    assert_eq!(r.node("event/18").bounds, first);
    r.send(mouse(MouseEventKind::ScrollDown, first.x, first.y));
    assert_eq!(r.node("event/19").bounds, first);
    assert_eq!(r.focus(), "event/20");
    r.resize(96, 18);
    r.type_text("1");
    r.filter("lab.subtitle");
    let detail = r.node("detail/key/label").bounds;
    let focused = r.focus().to_owned();
    let before = r.screen();
    r.send(mouse(MouseEventKind::ScrollDown, detail.x, detail.y + 1));
    assert_eq!(r.focus(), focused);
    assert_eq!(r.app.geometry.text.first, 1);
    assert_ne!(r.screen(), before);
    r.send(mouse(MouseEventKind::ScrollUp, detail.x, detail.y + 1));
    assert_eq!(r.screen(), before);
    r.click(detail.x, detail.y);
    assert_eq!(r.focus(), "detail/key/label");
}

#[test]
fn section_jump_and_modal_focus_order() {
    let mut r = Rig::new("gate");
    r.type_text("s");
    assert_eq!(r.node("choices").total, Some(21));
    r.key(End);
    assert_eq!(r.focus(), "jump/lab");
    r.key(Enter);
    assert_eq!(r.focus(), "section/lab");
    r.sees(&["Unregistered", "Unknown", "release.notes"]);
    r.key(Tab);
    assert_eq!(r.focus(), "detail/section/lab");
    r.key(BackTab);
    assert_eq!(r.focus(), "section/lab");
    r.type_text("d");
    assert_eq!(r.focus(), "diagnostic/D1");
    r.key(Tab);
    assert_eq!(r.focus(), "text/Diagnostics");
    r.key(BackTab);
    r.key(End);
    assert_eq!(r.focus(), "diagnostic/D4");
    let close = r.node("dismiss").bounds;
    r.click(close.x + 1, close.y);
    assert_eq!(r.focus(), "section/lab");
}

#[test]
fn bracketed_paste_never_submits() {
    let mut r = Rig::new("gate");
    assert!(!r.send(Event::Paste("23tq\n".into())));
    r.type_text("/");
    r.send(Event::Paste("audit.east\nq23t\u{1b}".into()));
    assert_eq!(r.focus(), "edit");
    r.sees(&["audit.east q23t\\u{001B}"]);
    assert!(r.host.effects.is_empty());
    r.key(Esc);
    r.type_text("/");
    r.send(Event::Paste("audit.east".into()));
    r.key(Enter);
    assert_eq!(r.focus(), "key/reviewer");
    r.type_text("/e\u{301}");
    r.key(Backspace);
    assert_eq!(r.app.edit.as_ref().unwrap().text, "");
    r.key(Esc);
    assert_eq!(r.focus(), "key/reviewer");
}

#[test]
fn pending_position_never_filters_the_previous_snapshot() {
    let mut r = Rig::new("gate");
    r.host.hold = true;
    r.type_text("2");
    r.go(10);
    r.filter("West gate confirmed");
    assert!(
        r.app.page().rows.is_empty(),
        "search exposed a future card while the earlier state was pending"
    );
    assert!(!r.tree().nodes.iter().any(|n| n.id == "card/final"));
    r.app.deliver(r.host.pending.pop().unwrap());
    r.draw();
    assert_eq!(r.app.page().query, "West gate confirmed");
    r.sees(&["No matches"]);
    r.key(Esc);
    r.sees(&["Reading note"]);
    r.lacks(&["West gate confirmed"]);
}

#[test]
fn focus_marker_is_painted_independently_of_selected_row() {
    let mut r = Rig::new("gate");
    r.type_text("2");
    r.go(15);
    let list = r.node("list/Resolved").bounds;
    let detail = r.node("detail/card/request").bounds;
    let focus =
        |r: &Rig, pane: crate::semantic::Cells| r.buffer()[(pane.x, pane.y)].symbol().to_owned();
    assert_eq!(
        focus(&r, list),
        "▸",
        "list keyboard focus needs a visible marker"
    );
    assert_eq!(focus(&r, detail), " ");
    r.key(Enter);
    assert_eq!(focus(&r, list), " ");
    assert_eq!(focus(&r, detail), "▸");
    assert_eq!(r.selected(), "card/request");
    r.key(Esc);
    assert_eq!(focus(&r, list), "▸");
}

#[test]
fn clearing_filter_recovers_scrolled_detail_and_chosen_origin() {
    let mut r = Rig::new("gate");
    r.resize(60, 18);
    r.type_text("2");
    r.go(11);
    r.key(End);
    r.key(Enter);
    r.key(End);
    r.key(Right);
    let previous = r.screen();
    r.sees(&["Journal #10"]);
    r.filter("meeting note");
    assert_eq!(r.focus(), "card/request");
    r.key(Esc);
    assert_eq!(r.focus(), "card/read");
    r.key(Enter);
    assert_eq!(r.screen(), previous);
    r.type_text("o");
    assert_eq!(r.focus(), "event/10");
    r.key(Esc);
    assert_eq!(r.screen(), previous);
}

#[test]
fn nested_origins_restore_each_view_and_anchor() {
    let mut r = Rig::new("gate");
    r.resize(60, 18);
    r.type_text("2");
    r.go(11);
    r.key(End);
    r.key(Enter);
    r.key(End);
    let original = r.screen();
    r.type_text("o");
    assert_eq!(r.focus(), "event/11");
    r.type_text(" ");
    let journal = r.screen();
    r.type_text("o");
    assert_eq!(r.focus(), "detail/card/read");
    r.key(Esc);
    assert_eq!(r.screen(), journal);
    r.key(Esc);
    assert_eq!(r.focus(), "event/11");
    r.key(Esc);
    assert_eq!(r.screen(), original);
    assert_eq!(r.focus(), "detail/card/read");
}

#[test]
fn back_from_diagnostic_keeps_an_unrelated_history_reply() {
    let mut r = Rig::new("gate");
    r.host.hold = true;
    r.type_text("2");
    r.go(15);
    r.type_text("1d");
    r.key(Enter);
    assert_eq!(r.focus(), "detail/key/typo");
    r.app.deliver(r.host.pending.pop().unwrap());
    r.draw();
    r.key(Esc);
    r.type_text("2");
    r.sees(&["15/24", "R3", "Entrance B2", "North gate"]);
    assert_eq!(r.app.page().rows.len(), 3);
}

#[test]
fn every_gate_boundary_in_both_directions() {
    // Independent oracle from the public fields. At this size all cards and
    // all journal rows in the small bundle fit, including the internal ones.
    let raw: serde_json::Value = data::load(&packet().join("gate.json"), "gate").unwrap();
    let session = &raw["session"];
    let states = session["states"].as_array().unwrap();
    let journal = session["journal"].as_array().unwrap();
    let head = journal.len();
    let mut r = Rig::new("gate");
    r.resize(140, 42);
    r.type_text("2");
    for (key, positions) in [
        ('[', (1..=head).rev().collect::<Vec<_>>()),
        (']', (1..=head).collect::<Vec<_>>()),
    ] {
        for n in positions {
            let expected = states
                .iter()
                .rev()
                .find(|s| s["from"].as_u64().unwrap() <= n as u64)
                .unwrap();
            let entries = expected["items"].as_array().unwrap();
            let at = format!("{n}/{head}");
            r.sees(&[&at, expected["revision"].as_str().unwrap_or("—")]);
            let items: Vec<_> = r
                .tree()
                .nodes
                .iter()
                .filter(|node| node.id.starts_with("card/"))
                .map(|node| node.id.as_str())
                .collect();
            assert_eq!(
                items,
                entries
                    .iter()
                    .map(|id| format!("card/{}", id.as_str().unwrap()))
                    .collect::<Vec<_>>()
            );
            for scope in expected["scope"].as_array().unwrap() {
                r.sees(&[scope.as_str().unwrap()]);
            }
            for id in entries {
                let card = session["cards"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|c| c["id"] == *id)
                    .unwrap();
                r.sees(&[card["title"].as_str().unwrap()]);
            }
            r.type_text("i");
            let mode = expected["recorded"]["mode"]
                .as_str()
                .unwrap_or("not recorded yet");
            r.sees(&[&at, &format!("Mode        {mode}")]);
            r.key(Esc);
            r.type_text("3");
            assert_eq!(r.focus(), format!("event/{n}"));
            assert_eq!(r.node("list/Journal").total, Some(head));
            let event = &journal[n - 1];
            r.sees(&[
                &format!("◆ #{n} "),
                event["summary"].as_str().unwrap(),
                event["kind"].as_str().unwrap(),
            ]);
            r.type_text("2");
            r.key(Char(key));
        }
    }
    assert_eq!(r.app.n, head);
}
