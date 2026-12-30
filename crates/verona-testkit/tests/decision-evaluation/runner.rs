//! Restart, replay, split and budget checks at the normal command boundary (#549, #695).

use std::{
    fs::{self, OpenOptions},
    io::Write,
    process::{Command, Output},
    time::Duration,
};

use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use verona_types::{
    Blake3Digest,
    time::{Clock as _, SystemClock},
};

struct Run(TempDir);

impl Run {
    fn new() -> Self {
        let dir = tempdir().expect("temporary evaluation directory");
        fs::write(dir.path().join("corpus"), include_bytes!("seed-v1.json"))
            .expect("write seed corpus");
        fs::write(dir.path().join("plan"), include_bytes!("smoke-plan.json"))
            .expect("write smoke plan");
        Self(dir)
    }

    fn command(&self, mode: &str, args: &[&str]) -> Command {
        let mut command = Command::new(verona_testkit::binary_path!("verona"));
        command
            .current_dir(self.0.path())
            .args([
                "decision-eval",
                mode,
                "--corpus",
                "corpus",
                "--plan",
                "plan",
                "--log",
                "run.jsonl",
            ])
            .args(args)
            .env_remove("SUBQ_API_KEY")
            .env_remove("SUBQUADRATIC_API_TOKEN")
            .env("VERONA_RECORD", "1");
        command
    }

    fn invoke(&self, mode: &str, args: &[&str]) -> Output {
        self.command(mode, args).output().expect("execute Verona")
    }

    fn ok(&self, mode: &str, args: &[&str]) -> Value {
        let output = self.invoke(mode, args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("read JSON report")
    }

    fn rejects(&self, mode: &str, args: &[&str], message: &str) {
        let output = self.invoke(mode, args);
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(message), "{stderr}");
    }

    fn log(&self) -> String {
        fs::read_to_string(self.0.path().join("run.jsonl")).expect("read evaluation log")
    }

    fn configure(&self, edit: impl FnOnce(&mut Value)) {
        let path = self.0.path().join("plan");
        let mut plan: Value =
            serde_json::from_slice(&fs::read(&path).expect("read plan")).expect("parse plan");
        edit(&mut plan);
        fs::write(path, serde_json::to_vec(&plan).expect("serialize plan")).expect("write plan");
    }
}

#[test]
fn old_ledger_replays_both_request_hash_forms_and_resumes_without_repeating() {
    let run = Run::new();
    let old = include_str!("ledger-v1.jsonl");
    fs::write(run.0.path().join("run.jsonl"), old).unwrap();
    let events: Vec<_> = old
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["event"].take())
        .collect();
    assert_eq!(events.len(), 6);
    assert_eq!(events[1]["request_hash"], Value::Null);
    assert_eq!(
        events[4]["request_hash"],
        "3379922366f6300897a31b638a7a019f55d09a35877d98d4b21b443707836ff4"
    );
    for (header, reservation, status) in [
        (&events[0], &events[1], "answered"),
        (&events[3], &events[4], "cancelled"),
    ] {
        run.configure(|plan| *plan = header["plan"].clone());
        let args = ["--confirm", header["freeze"].as_str().unwrap()];
        let report = run.ok("replay", &args);
        assert_eq!(report["cases"][0]["id"], reservation["id"]);
        assert_eq!(report["cases"][0]["status"], status);
        if status == "answered" {
            assert_eq!(run.ok("scripted", &args), report);
        }
        assert_eq!(run.log(), old);
    }
}

// Preserve the original field order. A JSON map would sort the keys and
// exercise only the checksum check.
fn resealed(log: &str, index: usize, pointer: &str, replacement: &Value) -> String {
    let line = log.lines().nth(index).unwrap();
    let (_, event) = line
        .strip_suffix('}')
        .unwrap()
        .split_once(",\"event\":")
        .unwrap();
    let parsed: Value = serde_json::from_str(event).unwrap();
    let field = pointer.rsplit('/').next().unwrap();
    let before = format!(r#""{field}":{}"#, parsed.pointer(pointer).unwrap());
    assert_eq!(event.matches(&before).count(), 1, "{pointer}");
    let edited = event.replacen(&before, &format!(r#""{field}":{replacement}"#), 1);
    let checksum = Blake3Digest::of(edited.as_bytes());
    let revised = format!(r#"{{"checksum":"{checksum}","event":{edited}}}"#);
    log.replacen(line, &revised, 1)
}

#[test]
fn reservations_must_belong_to_their_run_even_with_a_valid_header_checksum() {
    let run = Run::new();
    let old = include_str!("ledger-v1.jsonl");
    let path = run.0.path().join("run.jsonl");
    for (pointer, replacement) in [
        ("/plan/revision", json!("other-revision")),
        ("/plan/model", json!("another-model")),
        ("/plan/split", json!("calibration")),
        ("/plan/policies/0/min_confidence", json!("0.7")),
        ("/plan/cases/0/case_id", json!("c2")),
        ("/plan/cases/0/trial", json!(1)),
        ("/plan/cases/0/builder_version", json!("other-builder")),
        ("/plan/cases/0/max_chars", json!(42)),
        ("/plan/cases/0/rendered_hash", json!("0".repeat(64))),
    ] {
        let bytes = resealed(old, 0, pointer, &replacement);
        fs::write(&path, &bytes).unwrap();
        run.rejects("replay", &[], "inconsistent reserved experiment");
        assert_eq!(run.log(), bytes);
    }
}

#[test]
fn a_log_can_resume_each_of_two_corpora_without_repeating_completed_work() {
    let run = Run::new();
    let old = include_str!("ledger-v1.jsonl");
    fs::write(run.0.path().join("run.jsonl"), old).unwrap();
    let header: Value = serde_json::from_str(old.lines().next().unwrap()).unwrap();
    run.configure(|plan| *plan = header["event"]["plan"].clone());
    let original = run.ok("replay", &[]);
    let path = run.0.path().join("corpus");
    let seed = fs::read(&path).unwrap();
    let mut updated: Value = serde_json::from_slice(&seed).unwrap();
    updated["manifest"]["corpus_version"] = json!("seed-v2");
    fs::write(&path, serde_json::to_vec(&updated).unwrap()).unwrap();
    let next = run.ok("scripted", &[]);
    assert_ne!(next["cases"][0]["id"], original["cases"][0]["id"]);
    let mixed = run.log();
    assert!(mixed.starts_with(old));
    assert_eq!(mixed.lines().count(), 9);
    assert_eq!(run.ok("scripted", &[]), next);
    fs::write(path, seed).unwrap();
    assert_eq!(run.ok("scripted", &[]), original);
    assert_eq!(run.log(), mixed);
}

#[test]
fn ledger_rechecks_the_event_after_its_checksum_passes() {
    let run = Run::new();
    let old = include_str!("ledger-v1.jsonl");
    let path = run.0.path().join("run.jsonl");
    let reservation: Value = serde_json::from_str(old.lines().nth(1).unwrap()).unwrap();
    let id = reservation["event"]["id"].as_str().unwrap();
    let upper = id.to_ascii_uppercase();
    assert_ne!(upper, id);
    let other = "0".repeat(64);
    let invalid = format!("g{}", &id[1..]);
    let mismatch = "inconsistent reserved experiment";
    let malformed = "invalid evaluation record";
    for (index, pointer, replace, error) in [
        (4, "/request_hash", other.as_str(), mismatch),
        (1, "/identity/revision", "tampered", mismatch),
        (1, "/state/sections/0/title", "edited", mismatch),
        (4, "/questions/0/instructions", "edited", mismatch),
        (4, "/policy/min_confidence", "0.7", mismatch),
        (1, "/freeze", &other, mismatch),
        (1, "/id", &other, mismatch),
        (1, "/id", &upper, malformed),
        (1, "/id", &id[1..], malformed),
        (1, "/id", &invalid, malformed),
        (1, "/identity/input_hash", &invalid, malformed),
        (4, "/request_hash", &invalid, malformed),
        (5, "/observation/id", &invalid, malformed),
    ] {
        let bytes = resealed(old, index, pointer, &json!(replace));
        fs::write(&path, &bytes).unwrap();
        run.rejects("replay", &[], error);
        assert_eq!(run.log(), bytes);
    }
}

#[test]
fn a_malformed_freeze_is_rejected_before_reading_the_log() {
    let run = Run::new();
    let output = run.invoke("replay", &["--confirm", &"F".repeat(64)]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--confirm"));
    assert!(!run.0.path().join("run.jsonl").exists());
}

#[test]
fn ledger_requires_a_valid_checksum_and_accepts_a_missing_optional_request_hash() {
    let run = Run::new();
    let old = include_str!("ledger-v1.jsonl");
    let path = run.0.path().join("run.jsonl");
    let header: Value = serde_json::from_str(old.lines().next().unwrap()).unwrap();
    let checksum = header["checksum"].as_str().unwrap();
    let upper = checksum.to_ascii_uppercase();
    assert_ne!(upper, checksum);
    let short = &checksum[1..];
    for (replacement, message) in [
        ("0".repeat(64), "evaluation checksum mismatch"),
        (upper, "invalid evaluation record"),
        (short.to_owned(), "invalid evaluation record"),
        (format!("g{short}"), "invalid evaluation record"),
    ] {
        let bytes = old.replacen(checksum, &replacement, 1);
        fs::write(&path, &bytes).unwrap();
        run.rejects("replay", &[], message);
        assert_eq!(run.log(), bytes);
    }
    run.configure(|plan| *plan = header["event"]["plan"].clone());
    let omitted = old.replacen(r#","request_hash":null"#, "", 1);
    assert_ne!(old, omitted);
    fs::write(path, &omitted).unwrap();
    assert_eq!(run.ok("replay", &[])["cases"][0]["status"], "answered");
    assert_eq!(run.log(), omitted);
}

#[test]
fn real_command_resumes_only_pending_trials_and_replays_without_mutation() {
    let run = Run::new();
    let dry = run.ok("freeze", &[]);
    assert_eq!(dry["experiments"], 18);
    assert!(!run.0.path().join("run.jsonl").exists());
    let partial = run.ok("scripted", &["--max-requests", "2", "--concurrency", "2"]);
    let count = |report: &Value, key: &str| {
        report["cases"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["status"] == key)
            .count()
    };
    assert_eq!(count(&partial, "skipped"), 10);
    assert_eq!(count(&partial, "answered"), 8);
    let old = run.log();
    assert!(!old.contains("synthetic-harness-v1"));
    assert!(!old.contains("The historical policy is missing"));
    assert!(!old.contains("synthetic expectation"));
    for line in old.lines() {
        let event: Value = serde_json::from_str(line).unwrap();
        if event["event"]["record"] == "reserved" {
            let body = event["event"]["state"]["sections"][0]["body"]
                .as_str()
                .unwrap();
            let packet: Value = serde_json::from_str(body).unwrap();
            for forbidden in ["history", "outcome", "label", "severity", "family_id"] {
                assert!(packet.get(forbidden).is_none());
            }
        }
    }
    let complete = run.ok("scripted", &["--max-requests", "12", "--concurrency", "4"]);
    assert_eq!(count(&complete, "answered"), 18);
    let bytes = run.log();
    assert!(bytes.starts_with(&old));
    assert_eq!(bytes.matches("\"record\":\"reserved\"").count(), 18);
    assert_eq!(complete, run.ok("scripted", &[]));
    assert_eq!(complete, run.ok("replay", &[]));
    let sweep = run.ok(
        "replay",
        &["--min-probability", "0.96", "--min-confidence", "0.95"],
    );
    assert_ne!(
        sweep["cases"][1]["assessment"]["route"],
        complete["cases"][1]["assessment"]["route"]
    );
    assert_eq!(bytes, run.log());
    for group in complete["groups"].as_array().unwrap() {
        assert_eq!(group["counts"]["cases"], 6);
        assert_eq!(group["counts"]["synthetic_labels"], 5);
        assert_eq!(group["counts"]["missing_labels"], 1);
        assert_eq!(group["pairs"]["labeled"], 2);
        assert_eq!(group["sample"], "challenge");
    }
    run.configure(|plan| {
        plan["cases"] = json!([{"case_id":"c1","trial":1},{"case_id":"c1","max_chars":30}]);
    });
    let changed = run.ok("scripted", &[]);
    assert_eq!(changed["cases"][1]["trial"], 1);
    assert_eq!(changed["cases"][4]["truncated"], true);
    assert!(changed["cases"][4]["assessment"].is_null());
    assert_eq!(run.log().matches("\"record\":\"reserved\"").count(), 24);
}

#[test]
fn saved_snap_trials_recompose_offline_with_separate_confidence() {
    let run = Run::new();
    fs::write(run.0.path().join("plan"), include_bytes!("snap-plan.json")).unwrap();
    fs::write(
        run.0.path().join("run.jsonl"),
        include_bytes!("snap-v1.jsonl"),
    )
    .unwrap();
    let original = run.log();
    let report = run.ok("replay", &[]);
    assert_eq!(
        report["cases"][0]["assessment"]["route"],
        "independent_review"
    );
    assert_eq!(
        report["cases"][1]["assessment"]["route"],
        "eligible_within_policy"
    );
    assert_eq!(report["cases"][2]["assessment"]["route"], "ask_human");
    let transport = &report["groups"][2]["transport"];
    assert_eq!(transport["attempts"], 1);
    assert_eq!(transport["input_tokens"], 930);
    assert_eq!(transport["reference_estimates"], 1);
    assert_eq!(transport["observed_costs"], 0);
    // On the evidence axis P(sufficient) was 0.871, confidence was 0.827.
    let looser = run.ok(
        "replay",
        &["--min-probability", "0.86", "--min-confidence", "0.8"],
    );
    assert_eq!(
        looser["cases"][2]["assessment"]["route"],
        "eligible_within_policy"
    );
    let stricter = run.ok(
        "replay",
        &["--min-probability", "0.86", "--min-confidence", "0.84"],
    );
    assert_ne!(
        stricter["cases"][2]["assessment"]["route"],
        "eligible_within_policy"
    );
    assert_eq!(run.log(), original);
}

#[test]
fn uncertain_completion_cannot_be_silently_resubmitted() {
    let run = Run::new();
    run.configure(|p| {
        p["cases"] = json!([{"case_id":"c1"}]);
        p["policies"] = json!([p["policies"][1]]);
    });
    run.ok("scripted", &[]);
    let initial = run.log();
    let (offset, _) = initial.match_indices('\n').nth(1).unwrap();
    let path = run.0.path().join("run.jsonl");
    // Crash after a durable reservation, in the middle of a completion.
    fs::write(&path, &initial[..offset + 8]).unwrap();
    let report = run.ok("scripted", &[]);
    assert_eq!(report["cases"][0]["status"], "uncertain");
    assert!(report["cases"][0]["assessment"].is_null());
    assert_eq!(run.log(), &initial[..=offset]);
    // A complete line with changed data must fail, never silently disappear.
    fs::write(&path, initial.replacen("smoke-v1", "wrong-v1", 1)).unwrap();
    run.rejects("replay", &[], "checksum");
    let lock = OpenOptions::new().append(true).open(&path).unwrap();
    lock.try_lock().unwrap();
    run.rejects("scripted", &[], "another process");
}

#[test]
fn live_limits_and_holdout_freeze_fail_closed_before_any_transport() {
    let run = Run::new();
    run.configure(|p| p["split"] = json!("holdout"));
    let freeze = run.ok("freeze", &[]);
    let hash = freeze["freeze"].as_str().unwrap();
    run.rejects("scripted", &[], "confirm");
    run.ok("scripted", &["--confirm", hash]);
    run.rejects(
        "replay",
        &[
            "--confirm",
            hash,
            "--min-probability",
            "0.1",
            "--min-confidence",
            "0.2",
        ],
        "threshold sweeps",
    );
    run.configure(|p| p["revision"] = json!("another"));
    run.rejects("replay", &["--confirm", hash], "confirm");

    run.configure(|p| p["model"] = json!("subq-snap-1.3"));
    let freeze = run.ok("freeze", &[]);
    let hash = freeze["freeze"].as_str().unwrap();
    run.rejects("live", &["--confirm", hash], "max-requests");
    let expired = run.ok(
        "live",
        &[
            "--confirm",
            hash,
            "--max-requests",
            "12",
            "--max-tokens",
            "400000",
            "--stop-unix",
            "1",
        ],
    );
    assert!(
        expired["cases"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["status"] == "skipped")
    );
    // An expired run needs neither credentials nor an open provider connection.
    let mut file = OpenOptions::new()
        .append(true)
        .open(run.0.path().join("run.jsonl"))
        .unwrap();
    file.write_all(b"junk\n").unwrap();
    run.rejects("replay", &["--confirm", hash], "invalid evaluation record");
}

/// The ledger never repeats a finished job, so a run that can send nothing
/// must stop before it records one (#1497).
#[test]
fn a_live_run_finishes_no_job_if_a_proxy_variable_cannot_be_read() {
    let run = Run::new();
    run.configure(|p| p["model"] = json!("subq-snap-1.3"));
    let freeze = run.ok("freeze", &[]);
    let stop = SystemClock.now().saturating_add(Duration::from_hours(1));
    let stop = stop.as_unix_secs().to_string();
    let args = [
        "--confirm",
        freeze["freeze"].as_str().unwrap(),
        "--max-requests",
        "2",
        "--max-tokens",
        "786432",
        "--stop-unix",
        &stop,
    ];
    // There is no key, so nothing can be sent even without the check.
    let output = run
        .command("live", &args)
        .env(
            "HTTPS_PROXY",
            "socks9://user:synthetic-password@127.0.0.1:1",
        )
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let shown = [output.stdout, output.stderr].concat();
    let shown = String::from_utf8_lossy(&shown);
    assert!(!shown.contains("synthetic"), "the output shows the value");
    assert!(
        shown.contains("cannot read a proxy address in `HTTPS_PROXY`"),
        "{shown}"
    );
    assert_eq!(run.log(), "");
}

#[test]
fn revised_development_questions_require_fresh_answers_after_restart() {
    let run = Run::new();
    let source = include_bytes!("pairs-v1.json");
    let pairs: Value = serde_json::from_slice(source).unwrap();
    let cases: Vec<_> = pairs["manifest"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| matches!(row["family_id"].as_str(), Some("f917" | "f571")))
        .map(|row| {
            assert_eq!(row["split"], "development");
            json!({"case_id": row["case_id"]})
        })
        .collect();
    assert_eq!(cases.len(), 6);
    fs::write(run.0.path().join("corpus"), source).unwrap();
    run.configure(|plan| {
        plan["cases"] = json!(cases);
        plan["policies"] = json!([plan["policies"][2]]);
    });
    let freeze = run.ok("freeze", &[]);
    let original = run.ok("scripted", &[]);
    let old = run.log();
    run.configure(|p| p["policies"][0]["questions"] = json!("approval-questions-dev-v2"));
    assert_ne!(freeze["freeze"], run.ok("freeze", &[])["freeze"]);
    let pending = run.ok("replay", &[]);
    assert_eq!(pending["cases"].as_array().unwrap().len(), cases.len());
    for row in pending["cases"].as_array().unwrap() {
        assert!(row["status"].is_null() && row["assessment"].is_null());
    }
    assert_eq!(old, run.log());
    let partial = run.ok("scripted", &["--max-requests", "8"]);
    let rows = partial["cases"].as_array().unwrap();
    assert_eq!(rows.iter().filter(|r| r["status"] == "answered").count(), 2);
    let complete = run.ok("scripted", &["--max-requests", "12"]);
    for (i, case) in cases.iter().enumerate() {
        let before = &original["cases"][i];
        let after = &complete["cases"][i];
        assert_eq!(after["case_id"], case["case_id"]);
        assert_eq!(after["status"], "answered");
        assert_ne!(before["id"], after["id"]);
        assert_eq!(before["assessment"]["route"], after["assessment"]["route"]);
    }
    let finished = run.log();
    assert!(finished.starts_with(&old));
    assert_eq!(finished.matches("\"record\":\"reserved\"").count(), 12);
    assert_eq!(complete, run.ok("replay", &[]));
    run.configure(|p| p["policies"][0]["questions"] = json!("approval-questions-v1"));
    assert_eq!(original, run.ok("replay", &[]));
    assert_eq!(finished, run.log());
}

#[test]
fn priorities_control_submission_and_changed_questions_have_distinct_keys() {
    let run = Run::new();
    run.configure(|p| {
        p["cases"] = json!([{"case_id":"c3","priority":9},{"case_id":"c2","priority":0}]);
    });
    let first = run.ok("scripted", &["--max-requests", "1"]);
    assert_eq!(first["cases"][0]["case_id"], "c2");
    assert_eq!(first["cases"][1]["status"], "answered");
    assert_eq!(first["cases"][2]["status"], "skipped");
    run.configure(|p| p["policies"][1]["min_confidence"] = json!("0.94"));
    let second = run.ok("scripted", &[]);
    assert_ne!(first["cases"][1]["id"], second["cases"][1]["id"]);
    assert_eq!(first["cases"][0]["id"], second["cases"][0]["id"]);
    run.configure(|p| p["cases"] = json!([{"case_id":"c7"}]));
    run.rejects("freeze", &[], "outside split");
}
