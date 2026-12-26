//! Variants of the public bundle exercising the decode and rendering boundary (#144).
use super::*;
use serde_json::{Value, json};

fn variant(bytes: &[u8], change: impl FnOnce(&mut Value)) -> Ui {
    let mut value: Value = serde_json::from_slice(bytes).unwrap();
    change(&mut value);
    Ui::new(&serde_json::to_vec(&value).unwrap())
}

#[test]
fn opaque_versions_never_enter_search_or_detail() {
    let mut ui = variant(GAP, |v| {
        let e = &mut v["session"]["journal"][24];
        e["client"] = json!({"untrusted":"hidden-client"});
        e["detail"] = json!([{"unknown":"hidden-body"}]);
        e["summary"] = "New shape".into();
    });
    ui.type_text("3[ ");
    ui.see(&[
        "New shape",
        "artifact.recorded",
        "v99",
        "Unsupported version 99",
        "09:00:25Z",
    ]);
    ui.absent(&[
        "hidden-client",
        "hidden-body",
        "Client projection",
        "Recorded detail",
    ]);
    ui.esc();
    ui.filter("hidden-");
    ui.see(&["No matches"]);
}

#[test]
fn sparse_states_and_independent_ids() {
    let mut ui = variant(GATE, |v| {
        let session = &mut v["session"];
        session["id"] = "archive-β".into();
        session["title"] = "A future title".into();
        session["cards"][0]["id"] = "ticket-a".into();
        session["cards"][0]["title"] = "Different request".into();
        session["cards"].as_array_mut().unwrap().reverse();
        let snapshots = session["states"].as_array_mut().unwrap();
        snapshots.retain(|s| s["from"] != 5 && s["from"] != 6);
        for s in snapshots {
            if s["items"][0] == "request" {
                s["items"][0] = "ticket-a".into();
            }
        }
    });
    ui.type_text("2");
    ui.see(&["A future title"]);
    ui.jump(6);
    ui.see(&["archive-β", "6/24", "Different request", "1 active"]);
    ui.absent(&["A future title", "West gate confirmed"]);
    assert_eq!(ui.selected().as_deref(), Some("card/ticket-a"));
    ui.type_text("]");
    ui.see(&["7/24", "2 active"]);
    ui.jump(1);
    ui.see(&["No entries yet at this event."]);
    ui.type_text("[");
    ui.at(1);
    ui.type_text("h]");
    ui.at(24);
}

#[test]
fn reordered_keys_diagnostics_and_safe_values() {
    let mut ui = variant(GATE, |v| {
        let keys = v["checkout"]["settings"].as_array_mut().unwrap();
        keys.reverse();
        for (id, path) in [("a", "\"aaa.one\".number"), ("z", "zoo.count")] {
            keys.push(
                json!({"id":id,"key":path,"type":"integer","merged":"0","source":null,
                "overridden":[],"use":"active","applied":"0","applied_source":null}),
            );
        }
        let diagnostics = &mut v["checkout"]["diagnostics"];
        diagnostics[0]["message"] = "unsafe \x1b]8;;tag\x07 \u{2066}test\u{2069}".into();
        v["session"]["states"][23]["recorded"]["model_override"] = "model-alternative".into();
    });
    let checkout = &ui.0.component().data.checkout;
    let extra = checkout.sections[20..]
        .iter()
        .map(|s| s.id.text())
        .collect::<Vec<_>>();
    assert_eq!(extra, ["\"aaa.one\"", "lab", "zoo"]);
    ui.filter("aaa.one");
    ui.enter();
    ui.see(&[
        "\"aaa.one\".number",
        "Merged     0",
        "Applied    0",
        "Winner     absent",
    ]);
    ui.esc();
    ui.type_text("d");
    ui.see(&[r"\u{1b}]8;;tag\u{7}", r"\u{2066}test\u{2069}"]);
    ui.absent(&["\x1b", "\x07", "\u{2066}"]);
    ui.enter();
    assert_eq!(ui.selected().as_deref(), Some("key/typo"));
    ui.esc();
    ui.esc();
    ui.filter(".veronaignore");
    ui.see(&["1 match"]);
    ui.enter();
    ui.see(&["array", ".observer-ignore"]);
    ui.type_text("2i");
    ui.see(&["Override", "model-alternative"]);
}

#[test]
fn controls_in_errors_and_inconsistent_facts_fail_closed() {
    let mut ui = variant(GAP, |v| {
        v["session"]["states"][24]["error"] = "\x1b[31mCannot reconstruct\u{202e}".into();
    });
    ui.type_text("2i");
    ui.see(&[r"\u{1b}[31mCannot reconstruct\u{202e}"]);
    ui.absent(&["\x1b", "\u{202e}", "VT_PRIVATE_"]);
    let mut value: Value = serde_json::from_slice(GATE).unwrap();
    value["session"]["cards"][0]["sources"] = json!([24]);
    let result = decode::<Bundle>("bundle", &serde_json::to_vec(&value).unwrap())
        .unwrap()
        .prepare();
    assert!(matches!(
        result,
        Err(Problem::Invalid("duplicate or future card"))
    ));
    let bad = br#"{"format":"VT_PRIVATE_\u001b[31m","checkout":{}}"#;
    let Err(e) = decode::<Bundle>("bundle", bad) else {
        panic!("expected failure")
    };
    assert!(!format!("{e:?} {e}").contains("VT_PRIVATE_"));
}
