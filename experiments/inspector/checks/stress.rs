//! The unchanged kit generator supplies the load case. Times include every submitted key (#144).

use super::*;
use serde_json::json;
use std::{fs, time::Instant};

#[expect(
    clippy::disallowed_methods,
    reason = "explicit test-only path to the external synthetic stress fixture"
)]
fn stress_path() -> PathBuf {
    std::env::var_os("INSPECTOR_STRESS")
        .expect("set INSPECTOR_STRESS to the packet generator's output")
        .into()
}

#[test]
#[ignore = "requires the separate 10,000-event bundle from check.py --stress"]
fn u4_stress_journey() {
    let mut r = Rig::mount(Bundle::read(&stress_path()).unwrap(), 96, 28);
    r.type_text("2");
    r.sees(&["10000/10000", "Review batch 10000"]);
    assert_eq!(r.app.page().rows.len(), 1000);
    r.go(10);
    r.sees(&["10/10000", "Review batch 00010"]);
    assert_eq!(r.app.page().rows.len(), 1);
    r.go(9999);
    assert_eq!(r.app.page().rows.len(), 999);
    r.key(KeyCode::End);
    r.sees(&["Review batch 09990", "999 / 999"]);
    r.lacks(&["Review batch 10000"]);
    assert!(
        !serde_json::to_string(r.tree())
            .unwrap()
            .contains("Review batch 10000")
    );
    let last = r.node("card/m9990");
    assert_eq!((last.position, last.total), (Some(999), Some(999)));
    r.key(KeyCode::PageUp);
    assert_ne!(r.selected(), "card/m9990");
    r.key(KeyCode::PageDown);
    assert_eq!(r.selected(), "card/m9990");
    r.filter("Review batch 10000");
    r.sees(&["No matches"]);
    r.key(KeyCode::Esc);
    r.filter("Review batch 09990");
    r.sees(&["1 / 1", "Review batch 09990"]);
    r.key(KeyCode::Enter);
    r.type_text("o");
    r.sees(&["Browsing #9990", "Pinned #9999", "Review batch 09990"]);
    r.key(KeyCode::Esc);
    assert_eq!(r.focus(), "detail/card/m9990");
    r.key(KeyCode::Esc);
    r.key(KeyCode::Esc);
    r.type_text("3");
    assert_eq!(r.app.page().rows.len(), 10000);
    r.filter("Review batch 10000");
    r.sees(&["Browsing #10000", "9999/10000"]);
    r.key(KeyCode::Esc);
    r.type_text("2h");
    assert_eq!(r.app.page().rows.len(), 1000);
    r.key(KeyCode::End);
    r.sees(&["Review batch 10000", "1000 / 1000"]);
}

#[expect(
    clippy::disallowed_methods,
    reason = "the release benchmark needs elapsed real time on the synchronous host"
)]
fn clock() -> Instant {
    Instant::now()
}

fn metrics(mut nanos: Vec<u64>) -> serde_json::Value {
    assert_eq!(nanos.len(), 100);
    nanos.sort_unstable();
    json!({"median_us": (nanos[49]+nanos[50]) as f64/2000.0,
        "p95_us":nanos[94] as f64/1000.0, "max_us":nanos[99] as f64/1000.0})
}

#[test]
#[ignore = "release only, requires the separate stress fixture"]
fn alternating_release_frames() {
    if cfg!(debug_assertions) {
        panic!("use cargo test --release");
    }
    let path = stress_path();
    let started = clock();
    let data = Bundle::read(&path).unwrap();
    let load = started.elapsed();
    let start = clock();
    let mut app = App::new(data, themes(), false);
    let mut term = Terminal::new(TestBackend::new(96, 28)).unwrap();
    term.draw(|f| ui::draw(f, &mut app, &mut Noop)).unwrap();
    let first = start.elapsed();

    let mut send = |key| {
        app.handle(key_event(key), &mut Local);
        term.draw(|f| ui::draw(f, &mut app, &mut Noop)).unwrap();
        (app.n, app.page().rows.len())
    };
    send(KeyCode::Char('2'));
    for c in "g9999".chars() {
        send(KeyCode::Char(c));
    }
    assert_eq!(send(KeyCode::Enter), (9999, 999)); // One untimed warm-up.
    let mut jumps = Vec::with_capacity(100);
    let mut submit = Vec::with_capacity(100);
    for i in 0..100 {
        let (input, expected) = if i % 2 == 0 {
            ("g10", (10, 1))
        } else {
            ("g9999", (9999, 999))
        };
        let all = clock();
        for c in input.chars() {
            send(KeyCode::Char(c));
        }
        let enter = clock();
        let result = send(KeyCode::Enter);
        let end = clock();
        assert_eq!(result, expected);
        submit.push((end - enter).as_nanos() as u64);
        jumps.push((end - all).as_nanos() as u64);
    }
    let report = json!({"grid":[96,28], "fixture_bytes":fs::metadata(path).unwrap().len(),
        "load_ms":load.as_secs_f64()*1000., "first_frame_and_setup_ms":first.as_secs_f64()*1000.,
        "whole_jump":metrics(jumps.clone()), "enter_only":metrics(submit.clone()),
        "whole_jump_ns":jumps,"enter_only_ns":submit});
    if let Some(out) = output() {
        fs::write(
            out.join("timings.json"),
            serde_json::to_vec_pretty(&report).unwrap(),
        )
        .unwrap();
    }
    println!(
        "load {} ms, full jump {}, Enter only {}",
        report["load_ms"], report["whole_jump"], report["enter_only"]
    );
}
