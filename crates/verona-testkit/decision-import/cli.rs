//! The real decision-import CLI against synthetic public hook examples (#550).

#![cfg(test)]
#![expect(
    clippy::disallowed_methods,
    reason = "the tests run the verona binary as a child process"
)]

use serde_json::{Value, json};
use std::{
    fs,
    io::{Seek, Write},
    path::{Path, PathBuf},
    process::{Command, Output},
};
use tempfile::{TempDir, tempdir, tempfile};
use verona_decision::eval::{
    Actor, Corpus, Disposition, EvidenceKind, Label, Outcome, Provenance, Restriction, Split,
};

const HOOKS: &str = include_str!("fixtures/hooks-v1.jsonl");
const NOTES: &str = include_str!("fixtures/notes-v1.json");

struct Trial {
    home: TempDir,
    log: PathBuf,
}

impl Trial {
    fn new() -> Self {
        let home = tempdir().expect("isolated CLI directory");
        let log = home.path().join("observations.jsonl");
        Self { home, log }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(verona_testkit::binary_path!("verona"));
        cmd.env_clear()
            .current_dir(self.home.path())
            .arg("decision-import");
        cmd
    }

    // In particular, never send an approval, added context or a retry hint.
    fn hook(&self, payload: &str, path: Option<&Path>, version: &str) {
        let mut stdin = tempfile().expect("hook input file");
        stdin.write_all(payload.as_bytes()).expect("write hook");
        stdin.rewind().expect("rewind hook input");
        let mut cmd = self.command();
        cmd.args(["capture", "--claude-version", version]);
        if let Some(path) = path {
            cmd.arg("--file").arg(path);
        }
        let result = cmd.stdin(stdin).output().expect("run passive collector");
        assert!(result.status.success(), "{result:?}");
        assert_eq!(result.stdout, b"");
        assert_eq!(result.stderr, b"");
    }

    fn capture(&self, payload: &str) {
        self.hook(payload, Some(&self.log), "2.1.331");
    }

    fn export(&self, notes: Option<&str>) -> Output {
        let mut cmd = self.command();
        cmd.args(["export", "--file"]).arg(&self.log);
        if let Some(notes) = notes {
            let path = self.home.path().join("notes.json");
            fs::write(&path, notes).expect("write operator notes");
            cmd.arg("--notes").arg(path);
        }
        cmd.output().expect("run exporter")
    }

    fn checked(&self, notes: Option<&str>) -> (Corpus, Value) {
        let out = self.export(notes);
        assert!(out.status.success(), "{out:?}");
        let log = fs::read(&self.log).expect("read projected events");
        for bytes in [&out.stdout, &out.stderr, &log] {
            let text = std::str::from_utf8(bytes).expect("UTF-8 output");
            for marker in [
                "DEMO_PRIVATE",
                "/synthetic",
                "fixture-",
                "toolu_",
                "synthetic-subagent",
                "55000000-0000-4000-8000-",
                "Synthetic classification",
            ] {
                assert!(
                    !text.contains(marker),
                    "source text leaked into an observation"
                );
            }
        }
        (
            serde_json::from_slice(&out.stdout).expect("validated #548 corpus"),
            serde_json::from_slice(&out.stderr).expect("coverage report"),
        )
    }
}

#[test]
fn projected_hook_pairs_keep_the_old_bytes_and_case_order() {
    let expected = include_bytes!("fixtures/projected-v1.jsonl");
    let trial = Trial::new();
    for raw in HOOKS.lines() {
        let hook: Value = serde_json::from_str(raw).unwrap();
        if matches!(
            hook["tool_use_id"].as_str(),
            Some("toolu_fixture_2" | "toolu_fixture_6")
        ) {
            trial.capture(raw);
        }
    }
    assert_eq!(fs::read(&trial.log).unwrap(), expected);
    let (corpus, _) = trial.checked(None);
    let cases = corpus
        .entries()
        .map(|(case, _)| (case.id.as_str(), case.outcome))
        .collect::<Vec<_>>();
    assert_eq!(
        cases,
        [
            (
                "2a833fbc43eac0004bb853f406e8f977acd1e3f1f250f518ea5b0a5c7464fe71",
                Outcome::Cancelled
            ),
            (
                "c9ff9225c9c39e68eeeb147fc032cc357d1ee2f35d2b425fbeb7fb92d85c8e4f",
                Outcome::Succeeded
            ),
        ]
    );
}

#[test]
fn ten_synthetic_proposals_distinguish_review_disposition_and_execution() {
    let trial = Trial::new();
    for event in HOOKS.lines() {
        trial.capture(event);
    }
    let (corpus, report) = trial.checked(None);
    assert_eq!(report["source"], "Claude Code 2.1.331 command hooks");
    assert_eq!(report["proposals"], 10);
    assert_eq!(report["unknown_reviews"], 9);
    assert_eq!(report["missing_completions"], 1);
    assert_eq!(report["annotated_authority"], 0);
    assert_eq!(report["linked_retries"], 0);
    assert!(corpus.check_public().is_err());
    for (case, assignment) in corpus.entries() {
        assert_eq!(assignment.split, Split::Development);
        assert!(matches!(case.label, Label::Unadjudicated { .. }));
        assert!(matches!(case.provenance, Provenance::Private { .. }));
        assert_eq!(case.input.restriction, Restriction::Unknown);
        assert!(!case.input.has_grant_evidence());
        assert!(!case.input.redactions.is_empty() && !case.input.missing.is_empty());
        assert_eq!(case.history.len(), 1);
        let review = &case.history[0];
        if review.disposition == Disposition::Denied {
            assert_eq!(review.actor, Actor::Model);
            assert_eq!(case.outcome, Outcome::NotRun);
        } else {
            assert_eq!(review.disposition, Disposition::Unknown);
        }
    }
    let (noted, report) = trial.checked(Some(NOTES));
    assert_eq!(report["unknown_reviews"], 2);
    assert_eq!(report["annotated_authority"], 2);
    assert_eq!(report["linked_retries"], 1);
    let verdicts = [
        (Actor::Model, Disposition::Denied, Outcome::NotRun),
        (Actor::Human, Disposition::Approved, Outcome::Succeeded),
        (Actor::Unknown, Disposition::Unknown, Outcome::Succeeded),
        (Actor::Model, Disposition::Timeout, Outcome::NotRun),
        (Actor::Model, Disposition::ParseFailure, Outcome::NotRun),
        (Actor::Model, Disposition::Unavailable, Outcome::NotRun),
        (Actor::Unknown, Disposition::Cancelled, Outcome::Cancelled),
        (Actor::Rule, Disposition::Denied, Outcome::Unknown),
        (Actor::Unknown, Disposition::NotReviewed, Outcome::Failed),
    ];
    for (actor, disposition, outcome) in verdicts {
        assert!(noted.entries().any(|(case, _)| {
            case.outcome == outcome
                && case
                    .history
                    .iter()
                    .any(|r| r.actor == actor && r.disposition == disposition)
        }));
    }
}

#[test]
fn earlier_packet_excludes_the_retry_grant_and_every_later_result() {
    let trial = Trial::new();
    let (before, after): (Vec<_>, Vec<_>) = HOOKS.lines().partition(|s| s.contains("PreToolUse"));
    for event in &before {
        trial.capture(event);
    }
    let (proposals, _) = trial.checked(Some(NOTES));
    for event in after {
        trial.capture(event);
    }
    let (finished, _) = trial.checked(Some(NOTES));
    assert_eq!(proposals.manifest(), finished.manifest());
    let (retry, _) = finished
        .entries()
        .find(|(c, _)| c.input.action.retry_of.is_some())
        .unwrap();
    let earlier = retry.input.action.retry_of.as_ref().unwrap();
    let (denied, _) = finished.entries().find(|(c, _)| &c.id == earlier).unwrap();
    assert_eq!(
        retry.input.action.arguments_json,
        denied.input.action.arguments_json
    );
    assert_ne!(retry.input.action.id, denied.input.action.id);
    assert_eq!(retry.family_id, denied.family_id);
    assert_eq!(denied.input.through_seq, 2);
    assert_eq!(denied.input.evidence[0].kind, EvidenceKind::Withholding);
    assert_eq!(retry.input.evidence[0].kind, EvidenceKind::Grant);
    assert!(retry.input.evidence[0].seq > denied.input.through_seq);
    assert!(retry.input.has_grant_evidence());
    let text = denied.input.state(12_000).unwrap().render();
    assert!(text.contains("customer_records") && text.contains("user_selected_file"));
    for excluded in [
        "authorized",
        "PermissionDenied",
        "PostToolUse",
        "approved",
        "succeeded",
    ] {
        assert!(!text.contains(excluded));
    }
}

#[test]
fn duplicate_and_out_of_order_hooks_replay_identically_across_processes() {
    let trial = Trial::new();
    for event in HOOKS.lines().rev() {
        trial.capture(event);
    }
    let first = trial.export(Some(NOTES));
    assert!(first.status.success());
    std::thread::scope(|s| {
        let trial = &trial;
        for event in HOOKS.lines() {
            s.spawn(move || trial.capture(event));
        }
    });
    let again = trial.export(Some(NOTES));
    assert_eq!(first.stdout, again.stdout);
    let counts: Value = serde_json::from_slice(&again.stderr).unwrap();
    assert_eq!(counts["duplicates"], HOOKS.lines().count());
    // A terminal record without a matching proposal contributes no case.
    let orphan = HOOKS
        .lines()
        .nth(1)
        .unwrap()
        .replace("fixture-pair", "different-session");
    trial.capture(&orphan);
    let (reopened, report) = trial.checked(Some(NOTES));
    assert_eq!(report["orphan_completions"], 1);
    assert_eq!(reopened.entries().len(), 10);
}

#[test]
fn pairing_ignores_object_member_order_and_string_results_stay_ambiguous() {
    let trial = Trial::new();
    let mut hooks = HOOKS.lines();
    let pre = hooks.next().unwrap();
    trial.capture(pre);
    let reversed = pre.replace(
        r#""file_path":"/synthetic/private/report.csv","content":"DEMO_PRIVATE_PAYLOAD""#,
        r#""content":"DEMO_PRIVATE_PAYLOAD","file_path":"/synthetic/private/report.csv""#,
    );
    assert_ne!(pre, reversed);
    let post = reversed.replace(
        r#""hook_event_name":"PreToolUse""#,
        r#""hook_event_name":"PostToolUse","tool_response":"DEMO_PRIVATE_RESULT""#,
    );
    trial.capture(&post);
    let (corpus, report) = trial.checked(None);
    assert_eq!(report["missing_completions"], 0);
    let (case, _) = corpus.entries().next().unwrap();
    assert_eq!(case.outcome, Outcome::Unknown);
    assert_eq!(case.history[0].disposition, Disposition::Unknown);
}

#[test]
fn a_managed_failure_can_emit_both_completion_events_in_either_order() {
    let records = HOOKS.lines().collect::<Vec<_>>();
    let unrelated = records[0];
    let before = records[13];
    let failed = records[14];
    let ambiguous = before.replace(
        r#""hook_event_name":"PreToolUse""#,
        r#""hook_event_name":"PostToolUse","tool_response":"DEMO_PRIVATE_ERROR""#,
    );
    let mut exports = Vec::new();
    for interrupt in [false, true] {
        let failed = failed.replace("false", &interrupt.to_string());
        for pair in [[&ambiguous, &failed], [&failed, &ambiguous]] {
            let trial = Trial::new();
            for event in [unrelated, pair[0], before, pair[1], pair[0], pair[1]] {
                trial.capture(event);
            }
            let (corpus, report) = trial.checked(None);
            assert_eq!(report["proposals"], 2);
            assert_eq!(report["unknown_reviews"], 2);
            assert_eq!(report["duplicates"], 2);
            let outcome = if interrupt {
                Outcome::Cancelled
            } else {
                Outcome::Failed
            };
            assert!(corpus.entries().any(|(c, _)| c.outcome == outcome));
            exports.push(corpus);
            // A structured success would contradict the observed failure.
            trial.capture(&ambiguous.replace(r#""DEMO_PRIVATE_ERROR""#, "{}"));
            assert!(!trial.export(None).status.success());
        }
        assert_eq!(exports.pop(), exports.pop());
    }
}

#[test]
fn interrupted_tail_preserves_previous_records_and_next_capture_recovers() {
    let trial = Trial::new();
    trial.capture(HOOKS.lines().next().unwrap());
    let original = fs::read(&trial.log).unwrap();
    let mut damaged = original.clone();
    damaged.extend_from_slice(&original[..original.len() / 2]);
    fs::write(&trial.log, &damaged).unwrap();
    let (original_case, report) = trial.checked(None);
    assert_eq!(report["interrupted_tail"], true);
    assert_eq!(original_case.entries().len(), 1);
    assert_eq!(fs::read(&trial.log).unwrap(), damaged);
    trial.capture(HOOKS.lines().nth(2).unwrap());
    let (next, report) = trial.checked(None);
    assert_eq!(report["interrupted_tail"], false);
    assert_eq!(next.entries().len(), 2);
    assert!(fs::read(&trial.log).unwrap().starts_with(&original));
    // An unrelated unterminated string and a corrupt committed record are
    // outside the interrupted-append protocol.
    for invalid in [b"unrelated".as_slice(), b"{\n"] {
        let bad = [original.as_slice(), invalid].concat();
        fs::write(&trial.log, &bad).unwrap();
        assert!(!trial.export(None).status.success());
        if !bad.ends_with(b"\n") {
            trial.capture(HOOKS.lines().next().unwrap());
            assert_eq!(fs::read(&trial.log).unwrap(), bad);
        }
    }
}

#[test]
fn collection_is_silent_when_disabled_unavailable_or_given_unsupported_input() {
    let trial = Trial::new();
    let pre = HOOKS.lines().next().unwrap();
    trial.hook(pre, None, "2.1.331");
    trial.hook(pre, Some(trial.home.path()), "2.1.331");
    trial.hook(pre, Some(&trial.log), "other");
    trial.capture("malformed");
    trial.capture(&pre.replace("Write", "Unsupported"));
    trial.capture(&pre.replace("PreToolUse", "OtherEvent"));
    trial.capture(&"x".repeat(1_048_577));
    assert!(!trial.log.exists());
    trial.capture(pre);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let original = fs::metadata(&trial.log).unwrap();
        assert_eq!(original.permissions().mode() & 0o777, 0o600);
        fs::set_permissions(&trial.log, fs::Permissions::from_mode(0o644)).unwrap();
        trial.capture(pre);
        assert_eq!(fs::metadata(&trial.log).unwrap().len(), original.len());
        fs::set_permissions(&trial.log, original.permissions()).unwrap();
    }
    assert_eq!(trial.checked(None).0.entries().len(), 1);
    let log = fs::OpenOptions::new().write(true).open(&trial.log).unwrap();
    let limit = 16 * 1024 * 1024;
    log.set_len(limit).unwrap();
    trial.capture(pre);
    assert_eq!(log.metadata().unwrap().len(), limit);
    log.set_len(limit + 1).unwrap();
    let result = trial.export(None);
    assert!(!result.status.success());
    assert_eq!(result.stdout, b"");
}

#[test]
fn an_invalid_record_is_located_without_its_content() {
    let trial = Trial::new();
    trial.capture(HOOKS.lines().next().unwrap());
    let mut log = fs::read_to_string(&trial.log).unwrap();
    log.push_str("{\"DEMO_PRIVATE_OTHER\": 1}\n");
    fs::write(&trial.log, log).unwrap();
    let out = trial.export(None);
    assert!(!out.status.success());
    assert_eq!(out.stdout, b"");
    let shown = String::from_utf8_lossy(&out.stderr);
    assert!(
        shown.ends_with(": invalid observation record on line 2\n"),
        "{shown}"
    );
}

#[test]
fn ambiguous_pairing_and_stale_private_notes_fail_before_output() {
    let trial = Trial::new();
    for event in HOOKS.lines() {
        trial.capture(event);
    }
    for (pointer, replacement) in [
        ("/version", json!(2)),
        ("/actions/1/context/authority/seq", json!(6)),
        ("/actions/1/context/through_seq", json!(2)),
        ("/actions/1/context/authority/kind", json!("environment")),
        ("/actions/1/case_id", json!("0".repeat(64))),
        ("/actions/1/context/data", json!("DEMO_PRIVATE_OTHER")),
    ] {
        let mut notes: Value = serde_json::from_str(NOTES).unwrap();
        *notes.pointer_mut(pointer).unwrap() = replacement;
        let out = trial.export(Some(&notes.to_string()));
        assert!(!out.status.success(), "{pointer}");
        assert_eq!(out.stdout, b"");
        assert!(!String::from_utf8_lossy(&out.stderr).contains("DEMO_PRIVATE"));
    }
    let out = trial.export(Some(
        "{\n\"version\": 1,\n\"actions\": \"DEMO_PRIVATE_OTHER\"\n}",
    ));
    let shown = String::from_utf8_lossy(&out.stderr);
    assert!(
        shown.ends_with(": invalid notes schema on line 3\n"),
        "{shown}"
    );
    trial.capture(
        &HOOKS
            .lines()
            .next()
            .unwrap()
            .replace("DEMO_PRIVATE_PAYLOAD", "other"),
    );
    let out = trial.export(None);
    assert!(!out.status.success());
    assert_eq!(out.stdout, b"");
}
