//! Full-size workload and release timing on the packet's own generator (#144).

use super::*;
use std::{fs, path::PathBuf, process::Command, time::Instant};

fn workload() -> Vec<u8> {
    if let Some(path) = test_option("INSPECTOR_LOAD") {
        return fs::read(path).unwrap();
    }
    // Invoke the generator itself, leaving the read-only packet and source directories untouched.
    #[expect(
        clippy::disallowed_methods,
        reason = "the offline trial invokes only the packet's Python generator and has no Verona dependencies"
    )]
    let result = Command::new("python3")
        .args([
            "-B",
            "-c",
            r#"
import json, runpy, sys
packet = runpy.run_path(sys.argv[1])
data = packet["stress"]()
packet["validate"](data)
print(json.dumps(data, ensure_ascii=False, separators=(",", ":")))
"#,
            "../../docs/tui-lipan/tools/check.py",
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "stress generator failed");
    result.stdout
}

#[test]
fn u4_full_workload() {
    let mut ui = Ui::new(&workload());
    ui.type_text("2");
    ui.at(10_000);
    ui.see(&["1000 active"]);
    assert_eq!(ui.0.state().page().rows.len(), 1_000);
    ui.key(KeyCode::End);
    ui.see(&["Review batch 10000"]);
    ui.jump(9_999);
    ui.see(&["9999/10000", "999 active", "Review batch 09990"]);
    assert_eq!(ui.selected().as_deref(), Some("card/m9990"));
    assert_eq!(ui.0.state().page().rows.len(), 999);
    ui.absent(&["Review batch 10000"]);
    ui.filter("Review batch 10000");
    ui.see(&["No matches"]);
    ui.esc();
    ui.jump(10);
    ui.see(&["1 active", "Review batch 00010"]);
    ui.absent(&["Review batch 09990", "Review batch 10000"]);
    ui.jump(9_999);
    ui.filter("review BATCH 09990");
    assert_eq!(ui.selected().as_deref(), Some("card/m9990"));
    ui.enter();
    ui.type_text("o");
    ui.at(9_999);
    ui.see(&["9999/10000", "Highlight #9990", "Review batch 09990"]);
    assert_eq!(ui.selected().as_deref(), Some("event/9990"));
    assert_eq!(ui.0.state().page().rows.len(), 10_000);
    ui.esc();
    ui.focus("detail");
    assert_eq!(ui.selected().as_deref(), Some("card/m9990"));
    ui.esc();
    ui.esc();
    ui.type_text("3");
    ui.key(KeyCode::Home);
    ui.see(&["Review batch 00001"]);
    for _ in 0..3 {
        ui.key(KeyCode::PageDown)
    }
    let before = ui.0.state().page().place();
    ui.filter("09990");
    ui.see(&["1 match", "Review batch 09990"]);
    ui.esc();
    assert_eq!(ui.0.state().page().place(), before);
    ui.key(KeyCode::End);
    ui.at(9_999);
    ui.see(&["Review batch 10000", "Highlight #10000"]);
    ui.type_text("2");
    ui.key(KeyCode::End);
    ui.absent(&["Review batch 10000"]);
    ui.type_text("h");
    ui.key(KeyCode::End);
    ui.see(&["10000/10000", "1000 active", "Review batch 10000"]);
}

#[expect(
    clippy::disallowed_methods,
    reason = "measure real elapsed latency in the standalone synchronous release benchmark"
)]
fn start_timer() -> Instant {
    Instant::now()
}

#[test]
#[ignore = "explicit release timing run with INSPECTOR_LOAD and INSPECTOR_EVIDENCE"]
fn navigation_latency() {
    let path = test_option("INSPECTOR_LOAD").expect("use check.py --stress PATH");
    let dir = PathBuf::from(test_option("INSPECTOR_EVIDENCE").expect("evidence directory"));
    let start = start_timer();
    let input = fs::read(path).unwrap();
    let file_us = start.elapsed().as_micros();
    let start = start_timer();
    let component = inspector(&input);
    let prepare_us = start.elapsed().as_micros();
    let start = start_timer();
    let mut ui = Ui::mount(component, 96, 28);
    ui.type_text("2");
    let mount_us = start.elapsed().as_micros();
    ui.jump(9_999);
    ui.see(&["999 active"]);
    let mut samples_ns = Vec::with_capacity(100);
    for i in 0..100 {
        let (keys, n, count) = if i % 2 == 0 {
            ("g10", 10, 1)
        } else {
            ("g9999", 9_999, 999)
        };
        let start = start_timer();
        ui.type_text(keys);
        ui.enter();
        let frame = ui.0.capture_frame();
        let time = start.elapsed().as_nanos();
        assert!(frame.plain_text().contains(&format!("{n}/10000")));
        assert_eq!(ui.0.state().page().rows.len(), count);
        ui.at(n);
        samples_ns.push(time);
    }
    let mut sorted = samples_ns.clone();
    sorted.sort_unstable();
    let report = serde_json::json!({
        "debug_assertions":cfg!(debug_assertions),"cols":96,"rows":28,
        "file_us":file_us,"decode_and_prepare_us":prepare_us,"mount_and_open_us":mount_us,
        "warmup":9999,"alternating":[10,9999],"samples_ns":samples_ns,
        "median_ms":(sorted[49]+sorted[50]) as f64/2e6,
        "p95_ms":sorted[94] as f64/1e6,"max_ms":sorted[99] as f64/1e6
    });
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("navigation.json"),
        serde_json::to_vec_pretty(&report).unwrap(),
    )
    .unwrap();
    println!(
        "median {} ms, p95 {} ms, max {} ms",
        report["median_ms"], report["p95_ms"], report["max_ms"]
    );
}
