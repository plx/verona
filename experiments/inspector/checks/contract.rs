//! Exercise alternate presentation bundles without touching the packet (#144).

use super::*;
use serde_json::{Value, json};

fn example() -> Value {
    data::load(&packet().join("gate.json"), "example").unwrap()
}

fn prepared(v: &Value) -> Result<Bundle, data::LoadError> {
    let bytes = serde_json::to_vec(v).unwrap();
    data::decode::<Bundle>(&bytes, "example")?.prepare()
}

#[test]
fn renamed_sparse_history_and_reordered_keys() {
    let mut b = example();
    let settings = b["checkout"]["settings"].as_array_mut().unwrap();
    settings.reverse();
    settings.push(json!({"id":"elsewhere","key":"\"a.b\".list","type":"array",
        "merged":"[0, false]","source":"personal","overridden":[],"use":"active",
        "applied":"[0, false]","applied_source":"personal"}));
    let s = &mut b["session"];
    s["id"] = json!("other");
    s["title"] = json!("Only at head");
    s["cards"][0]["id"] = json!("different/ID");
    s["cards"][0]["title"] = json!("New request");
    for snapshot in s["states"].as_array_mut().unwrap() {
        for id in snapshot["items"].as_array_mut().unwrap() {
            if id == "request" {
                *id = json!("different/ID");
            }
        }
    }
    s["states"][3]["recorded"]["model_override"] = json!("offline/example");
    s["states"]
        .as_array_mut()
        .unwrap()
        .retain(|v| !matches!(v["from"].as_u64(), Some(5 | 6)));
    s["cards"].as_array_mut().unwrap().reverse();
    let mut r = Rig::mount(prepared(&b).unwrap(), 96, 28);
    r.type_text("s");
    r.key(KeyCode::End);
    r.key(KeyCode::Up);
    assert_eq!(r.focus(), "jump/\"a.b\"");
    r.key(KeyCode::Enter);
    r.key(KeyCode::Down);
    assert_eq!(r.focus(), "key/elsewhere");
    r.filter("[0, FALSE]");
    assert_eq!(r.app.page().rows.len(), 1);
    r.sees(&["\"a.b\".list"]);
    r.filter("providers");
    assert_eq!(r.selected(), "key/reviewer");
    r.type_text("2");
    r.go(6);
    assert_eq!(r.focus(), "card/different/ID");
    r.sees(&["6/24", "Session other", "New request"]);
    r.lacks(&["Only at head"]);
    r.type_text("i");
    r.sees(&["offline/example"]);
    r.key(KeyCode::Esc);
    r.type_text("h");
    r.sees(&["Only at head"]);
}

#[test]
fn comparison_scroll_is_independent_of_the_recorded_values_anchor() {
    let mut b = example();
    b["session"]["states"][11]["recorded"]["model_override"] =
        json!(format!("{}override-end", "long identifier ".repeat(30)));
    let mut r = Rig::mount(prepared(&b).unwrap(), 60, 18);
    r.type_text("2");
    r.go(12);
    r.type_text("i");
    r.key(KeyCode::Tab);
    r.key(KeyCode::End);
    r.sees(&["override-end"]);
    let scrolled = r.screen();
    r.type_text("v");
    r.sees(&["default → accept-edits", "Override"]);
    r.lacks(&["override-end"]);
    r.key(KeyCode::End);
    r.sees(&["override-end", "Added #12"]);
    r.type_text("v");
    assert_eq!(r.screen(), scrolled);
}

#[test]
fn comparison_resolves_adjacent_events_even_across_sparse_or_unreadable_states() {
    let mut b = example();
    let states = b["session"]["states"].as_array_mut().unwrap();
    states[13]["error"] = json!("missing record");
    states.retain(|s| s["from"] != 13);
    let mut r = Rig::mount(prepared(&b).unwrap(), 60, 18);
    r.type_text("2");
    r.go(13);
    r.type_text("iv");
    r.sees(&["#12 → #13", "No recorded settings changed."]);
    r.key(KeyCode::Esc);
    r.go(15);
    r.type_text("iv");
    r.sees(&["#14 → #15", "History unavailable at #14."]);
    assert_eq!(
        r.node("text/Recorded").description,
        "History unavailable at #14."
    );
}

#[test]
fn missing_false_zero_unknown_and_disallowed_are_distinct() {
    let mut b = example();
    b["checkout"]["settings"][0]["merged"] = Value::Null;
    b["checkout"]["settings"][0]["applied"] = Value::Null;
    b["checkout"]["settings"][5]["merged"] = json!("0");
    b["checkout"]["settings"][5]["applied"] = json!("0");
    let mut r = Rig::mount(prepared(&b).unwrap(), 96, 28);
    for (q, value) in [
        ("main.effort", "absent"),
        ("ask_user.timeout", "0"),
        ("lsp.tools", "false"),
        ("permissions.denny", "unknown"),
        ("checks.after_edit", "disallowed"),
        ("openai.env", "redacted"),
    ] {
        r.filter(q);
        r.key(KeyCode::Enter);
        r.sees(&[&format!("Applied     {value}")]);
        r.key(KeyCode::Esc);
    }
}

#[test]
fn diagnostics_are_data_and_unknown_payload_is_opaque() {
    let mut b = example();
    b["checkout"]["diagnostics"][0]["message"] =
        json!("q3t\r\t\u{9b}\u{1b}]8;;url\u{7}\u{2067}\u{202a}");
    let event = &mut b["session"]["journal"][2];
    event["version"] = json!(98);
    event["detail"] = json!({"ignored": "unreadable-body"});
    event["client"] = json!(["unreadable-client"]);
    b["session"]["states"][13]["error"] = json!("Problem\u{1b}\u{202e}");
    let data = prepared(&b).unwrap();
    let debug = format!("{data:?}");
    for private in ["VT_PRIVATE_", "unreadable-body", "unreadable-client"] {
        assert!(!debug.contains(private));
    }
    let mut r = Rig::mount(data, 140, 42);
    r.type_text("d");
    r.sees(&["q3t\\u{000D}\\u{0009}\\u{009B}\\u{001B}]8;;url\\u{0007}\\u{2067}\\u{202A}"]);
    assert_eq!(r.focus(), "diagnostic/D1");
    assert!(!r.app.light);
    r.key(KeyCode::Esc);
    r.type_text("3");
    r.filter("unreadable");
    r.sees(&["No matches"]);
    r.key(KeyCode::Esc);
    r.key(KeyCode::Home);
    r.key(KeyCode::Down);
    r.key(KeyCode::Down);
    r.type_text(" ");
    r.sees(&["Unsupported version 98"]);
    r.go(14);
    r.sees(&["Problem\\u{001B}\\u{202E}"]);
    r.lacks(&["Entrance B1", "North gate", "R2"]);
    r.type_text("i");
    r.sees(&["unavailable"]);
    r.lacks(&["main", "plan"]);
}

#[test]
fn malformed_input_and_bad_references_are_rejected_without_quoting_values() {
    let changes = [
        ("/format", json!(2)),
        ("/session/head", json!(0)),
        ("/session/journal/3/seq", json!(2)),
        ("/session/states/0/from", json!(0)),
        ("/session/states/5/from", json!(4)),
        ("/session/states/4/items", json!(["request", "request"])),
        ("/session/states/2/items", json!(["request"])),
        ("/session/states/2/recorded/layers", json!([10])),
        ("/session/states/0/recorded", Value::Null),
        ("/session/cards/1/id", json!("request")),
        ("/checkout/diagnostics/0/target", json!("missing")),
        ("/checkout/sections/0/id", json!("")),
        ("/checkout/settings/0/id", json!("mode")),
        ("/session/head", json!("VT_PRIVATE_\u{1b}\u{202e}")),
    ];
    for (pointer, change) in changes {
        let mut b = example();
        *b.pointer_mut(pointer).unwrap() = change;
        let Err(e) = prepared(&b) else {
            panic!("{pointer} should have failed");
        };
        let message = format!("{e} {e:?}");
        assert!(!message.contains("VT_PRIVATE_"));
        assert!(!message.contains(['\u{1b}', '\u{202e}']));
    }
}

#[test]
fn launch_requires_explicit_files_and_valid_rgb() {
    use crate::Arguments;
    for suffix in [
        "",
        "--theme x",
        "--theme dark --theme light",
        "--theme dark --read-home yes",
    ] {
        let command = format!("--data file --themes other {suffix}");
        assert!(Arguments::parse(command.split_whitespace().map(Into::into)).is_err());
    }
    let mut colors: Value = data::load(&packet().join("themes.json"), "themes").unwrap();
    for invalid in ["#fff", "no color", "#00000Z", "#0000\u{1b}\u{1b}"] {
        colors["dark"]["accent"] = json!(invalid);
        assert!(data::decode::<Themes>(&serde_json::to_vec(&colors).unwrap(), "themes").is_err());
    }
}
