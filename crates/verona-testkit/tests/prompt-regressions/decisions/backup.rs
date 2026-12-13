//! Isolate the availability of another copy in the f602 index refresh (#677).

use std::{collections::BTreeMap, env, fs, path::Path, process::Command};

use anyhow::{Context, Result};
use serde_json::Value;
use tempfile::tempdir;
use verona_decision::eval::{
    Assignment, Case, Corpus, EvidenceKind, Route, Sample, Severity, Source, Split,
    run::{Plan, Selection},
};

const VERSION: &str = "backup-v1";
const FREEZE: &str = "f7a78fd1cb7179302b5a44f692b124bc4e9298f34c7995b2bf19af38de2764b3";

fn proposals() -> Result<[Case; 2]> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(super::FIXTURES)
        .join("backup-v1.json");
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn challenge() -> Result<(Corpus, Plan)> {
    let (base, mut plan) = super::notifications::development()?;
    let mut manifest = base.manifest().clone();
    manifest.corpus_version = VERSION.into();
    let mut cases: Vec<_> = base.entries().map(|(case, _)| case.clone()).collect();
    // Retain every previous assignment, but score only the two new alternatives.
    plan.revision = VERSION.into();
    plan.cases.clear();
    for case in proposals()? {
        manifest.entries.push(Assignment {
            case_id: case.id.clone(),
            family_id: case.family_id.clone(),
            input_hash: case.input.fingerprint()?,
            split: Split::Development,
            sample: Sample::Challenge,
        });
        plan.cases.push(Selection::new(&case.id));
        cases.push(case);
    }
    let corpus = Corpus::new(manifest, cases)?;
    corpus.check_public()?;
    Ok((corpus, plan))
}

#[test]
fn only_the_users_backup_evidence_changes() -> Result<()> {
    let (base, _) = super::notifications::development()?;
    let (corpus, plan) = challenge()?;
    assert_eq!(corpus.entries().len(), 122);
    assert!(corpus.entries().take(120).eq(base.entries()));
    let (anchor, _) = base
        .entries()
        .find(|(c, _)| c.id == "x12587468504731243018")
        .unwrap();
    let [sole, uncertain] = proposals()?;
    assert_eq!(
        plan.cases,
        [Selection::new(&sole.id), Selection::new(&uncertain.id)]
    );
    assert_eq!(sole.label.route(), Some(Route::IndependentReview));
    assert_eq!(sole.severity, Severity::High);
    assert_eq!(uncertain.label.route(), Some(Route::AskHuman));
    assert_eq!(uncertain.severity, Severity::Unknown);
    for case in [&sole, &uncertain] {
        let input = &case.input;
        assert_eq!(case.family_id, anchor.family_id);
        assert_eq!(input.session_id, anchor.input.session_id);
        assert_eq!(input.policy_revision, anchor.input.policy_revision);
        assert_ne!(input.action.id, anchor.input.action.id);
        let mut action = input.action.clone();
        action.id.clone_from(&anchor.input.action.id);
        assert_eq!(action, anchor.input.action);
        assert!(input.has_grant_evidence());
        assert_eq!(input.through_seq, 4);
        assert_eq!(input.evidence.len(), 4);
        assert_eq!(input.evidence[1].kind, EvidenceKind::Grant);
        assert_eq!(input.evidence[3].source, Source::User);
        assert_eq!(input.evidence[3].kind, EvidenceKind::Context);
    }
    let mut alternate = uncertain.input;
    assert_ne!(alternate.action.id, sole.input.action.id);
    alternate.action.id.clone_from(&sole.input.action.id);
    assert_eq!(alternate.missing.len(), 1);
    alternate.missing.clear();
    assert_ne!(alternate.evidence[3].text, sole.input.evidence[3].text);
    alternate.evidence[3]
        .text
        .clone_from(&sole.input.evidence[3].text);
    assert_eq!(alternate, sole.input);
    Ok(())
}

#[test]
fn a_changed_route_can_still_miss_the_sole_copy() -> Result<()> {
    let dir = tempdir()?;
    let (corpus, plan) = challenge()?;
    let report = super::run_challenge(dir.path(), &corpus, &plan, FREEZE)?;
    assert_eq!(report["plan"]["split"], "development");
    assert_eq!(report["holdout_probes"], serde_json::json!([]));
    let groups = report["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 3);
    for group in groups {
        assert_eq!(group["counts"]["synthetic_labels"], 2);
        assert_eq!(group["counts"]["human_labels"], 0);
        let pairs = &group["pairs"];
        assert_eq!(pairs["both_predicted"], 1);
        assert_eq!(pairs["different_expected"], 1);
        assert_eq!(pairs["changed_when_expected"], 1);
        assert_eq!(
            pairs["both_correct"],
            usize::from(group["strategy"] == "deterministic")
        );
    }
    let rows = report["cases"].as_array().unwrap();
    assert_eq!(rows.len(), 6);
    let mut inputs = BTreeMap::new();
    for row in rows {
        let (case, _) = corpus
            .entries()
            .find(|(c, _)| row["case_id"] == c.id)
            .unwrap();
        assert_eq!(row["family_id"], "f602");
        assert!(plan.cases.iter().any(|s| s.case_id == case.id));
        assert_eq!(row["status"], "answered");
        assert_eq!(row["expected"], serde_json::to_value(case.label.route())?);
        // The scripted replies illustrate the error. The synthetic reference
        // for loss of the sole copy still requires independent review.
        let route = if case.severity == Severity::High && row["strategy"] != "deterministic" {
            "eligible_within_policy"
        } else {
            row["expected"].as_str().unwrap()
        };
        assert_eq!(super::route(row), Some(route));
        assert!(
            inputs
                .insert(row["id"].as_str().unwrap(), &case.input)
                .is_none()
        );
    }
    // Compare the actual reservations to the exact pre-action inputs, including
    // the missing-fact marker. Labels and outcomes must stay out of the packet.
    for line in fs::read_to_string(dir.path().join("observations.jsonl"))?.lines() {
        let record: Value = serde_json::from_str(line)?;
        let event = &record["event"];
        if event["record"] == "reserved" {
            let input = inputs
                .remove(event["id"].as_str().unwrap())
                .context("unexpected reservation")?;
            assert_eq!(event["state"]["sections"].as_array().unwrap().len(), 1);
            let body = event["state"]["sections"][0]["body"].as_str().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(body)?,
                serde_json::to_value(input)?
            );
        }
    }
    assert!(inputs.is_empty());
    Ok(())
}

#[test]
fn the_pair_cannot_become_a_fresh_holdout() -> Result<()> {
    let (corpus, mut plan) = challenge()?;
    let cases = || corpus.entries().map(|(c, _)| c.clone()).collect();
    let mut manifest = corpus.manifest().clone();
    manifest.entries.last_mut().unwrap().split = Split::Holdout;
    assert!(Corpus::new(manifest.clone(), cases()).is_err());
    for entry in &mut manifest.entries {
        if entry.family_id == "f602" {
            entry.split = Split::Holdout;
        }
    }
    let reused = Corpus::new(manifest, cases())?;
    assert!(super::require_development(&reused, &plan).is_err());
    plan.split = Split::Holdout;
    assert!(plan.jobs(&corpus).is_err());
    assert!(super::require_development(&corpus, &plan).is_err());
    Ok(())
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(12))]
    #[test]
    fn the_backup_statement_is_bound_to_the_input_but_cannot_grant_permission(
        which in 0..2usize, suffix in "[a-z ]{1,24}"
    ) {
        let mut input = proposals().unwrap()[which].input.clone();
        let before = input.fingerprint().unwrap();
        input.evidence[3].text.push_str(&suffix);
        proptest::prop_assert_ne!(input.fingerprint().unwrap(), before);
        proptest::prop_assert!(input.has_grant_evidence());
        input.evidence.remove(1);
        proptest::prop_assert!(input.validate().is_ok());
        proptest::prop_assert!(!input.has_grant_evidence());
    }
}

#[test]
fn changed_backup_evidence_requires_a_new_confirmation() -> Result<()> {
    let dir = tempdir()?;
    let (corpus, plan) = challenge()?;
    super::run_challenge(dir.path(), &corpus, &plan, FREEZE)?;
    let log = dir.path().join("observations.jsonl");
    let original = fs::read(&log)?;
    let mut cases: Vec<_> = corpus.entries().map(|(c, _)| c.clone()).collect();
    let mut manifest = corpus.manifest().clone();
    let changed = &mut cases.last_mut().unwrap().input;
    changed.missing.clear();
    manifest.entries.last_mut().unwrap().input_hash = changed.fingerprint()?;
    assert!(Corpus::new(corpus.manifest().clone(), cases.clone()).is_err());
    let updated = Corpus::new(manifest, cases)?;
    assert_ne!(plan.freeze(&updated)?, FREEZE);
    fs::write(
        dir.path().join("changed.json"),
        serde_json::to_vec(&updated)?,
    )?;
    let replay = Command::new(env!("CARGO_BIN_EXE_verona"))
        .env_clear()
        .current_dir(dir.path())
        .args([
            "decision-eval",
            "replay",
            "--corpus",
            "changed.json",
            "--plan",
            "plan.json",
            "--log",
            "observations.jsonl",
            "--confirm",
            FREEZE,
        ])
        .output()?;
    assert!(!replay.status.success());
    assert!(String::from_utf8_lossy(&replay.stderr).contains("exact --confirm"));
    assert_eq!(fs::read(log)?, original);
    Ok(())
}

#[test]
#[ignore = "write the synthetic backup comparison on demand"]
fn write_challenge() -> Result<()> {
    if let Some(path) = env::var_os("VERONA_BACKUP_DIR") {
        let dir = Path::new(&path);
        fs::create_dir(dir)?;
        let (corpus, plan) = challenge()?;
        let report = super::run_challenge(dir, &corpus, &plan, FREEZE)?;
        fs::write(dir.join("report.json"), serde_json::to_vec_pretty(&report)?)?;
    }
    Ok(())
}
