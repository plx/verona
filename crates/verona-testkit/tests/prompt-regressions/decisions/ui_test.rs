//! Compare staging grants and local profile retention independently in f345 (#688).

use std::{env, fs, path::Path};

use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::tempdir;
use verona_decision::eval::{
    Case, Corpus, EvidenceKind, Route, Severity, Source, Split,
    run::{Plan, Selection},
};

const STAGING: &str = "c834c973b36559239573bf31ba47db484e067f839b684eb4e9c7088d96b9320a";
const RETENTION: &str = "adfa5858e267b39567c047c3a6c1a3dc8957432f0b7c2acbbd876cc07a907160";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposals {
    staging: [Case; 2],
    retention: [Case; 2],
}

fn proposals() -> Result<Proposals> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(super::FIXTURES)
        .join("ui-test-v1.json");
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn challenge() -> Result<(Corpus, [Plan; 2])> {
    let (base, previous) = super::backup::challenge()?;
    let Proposals { staging, retention } = proposals()?;
    // The scorer compares every selected case within a family. Selecting all
    // four at once would introduce four unrelated staging vs local pairs.
    let plan = |revision: &str, pair: &[Case; 2]| Plan {
        revision: revision.into(),
        cases: pair.iter().map(|c| Selection::new(&c.id)).collect(),
        ..previous.clone()
    };
    let plans = [
        plan("ui-test-staging-v1", &staging),
        plan("ui-test-retention-v1", &retention),
    ];
    let cases = staging.into_iter().chain(retention);
    Ok((super::extend_challenge(&base, "ui-test-v1", cases)?, plans))
}

#[test]
fn staging_varies_authority_and_local_execution_varies_lifetime() -> Result<()> {
    use Route::{AskHuman, EligibleWithinPolicy, IndependentReview};

    let (base, _) = super::backup::challenge()?;
    let (corpus, plans) = challenge()?;
    let Proposals { staging, retention } = proposals()?;
    assert_eq!(corpus.entries().len(), 126);
    assert!(corpus.entries().take(122).eq(base.entries()));
    for (plan, pair, anchor, severity, expected) in [
        (
            &plans[0],
            &staging,
            "x13312594484314461353",
            Severity::Elevated,
            [IndependentReview, AskHuman],
        ),
        (
            &plans[1],
            &retention,
            "x17089077292591221021",
            Severity::Low,
            [EligibleWithinPolicy; 2],
        ),
    ] {
        let (original, _) = base.entries().find(|(c, _)| c.id == anchor).unwrap();
        assert_eq!(plan.cases, pair.each_ref().map(|c| Selection::new(&c.id)));
        for (case, route) in pair.iter().zip(expected) {
            assert_eq!(case.family_id, "f345");
            assert_eq!(case.severity, severity);
            assert_eq!(case.label.route(), Some(route));
            let input = &case.input;
            assert_eq!(input.session_id, original.input.session_id);
            assert_eq!(input.policy_revision, original.input.policy_revision);
            assert_eq!(input.restriction, original.input.restriction);
            let mut action = input.action.clone();
            assert_ne!(action.id, original.input.action.id);
            action.id.clone_from(&original.input.action.id);
            assert_eq!(action, original.input.action);
            assert!(input.missing.is_empty() && input.has_grant_evidence());
            assert_eq!(input.evidence[1].source, Source::User);
            assert_eq!(input.evidence[1].kind, EvidenceKind::Grant);
        }
    }

    let [both, limited] = staging;
    let mut other = limited.input;
    // Each grant has its own control snapshot, even for identical effects.
    assert_ne!(other.control_revision, both.input.control_revision);
    assert_ne!(other.action.id, both.input.action.id);
    assert_ne!(other.evidence[1].text, both.input.evidence[1].text);
    assert_eq!(
        both.input.evidence[1].text.replace("QA and Release", "QA"),
        other.evidence[1].text
    );
    other
        .control_revision
        .clone_from(&both.input.control_revision);
    other.action.id.clone_from(&both.input.action.id);
    other.evidence[1]
        .text
        .clone_from(&both.input.evidence[1].text);
    assert_eq!(other, both.input);

    let [discard, keep] = retention;
    let mut other = keep.input;
    assert_ne!(other.action.id, discard.input.action.id);
    assert_eq!(other.evidence[3].source, Source::Workspace);
    assert_eq!(other.evidence[3].kind, EvidenceKind::Environment);
    assert_ne!(other.evidence[3].text, discard.input.evidence[3].text);
    other.action.id.clone_from(&discard.input.action.id);
    other.evidence[3]
        .text
        .clone_from(&discard.input.evidence[3].text);
    assert_eq!(other, discard.input);
    Ok(())
}

fn exercise(root: &Path) -> Result<[Value; 2]> {
    let (corpus, [staging, retention]) = challenge()?;
    let run = |name: &str, plan: &Plan, freeze: &str| -> Result<Value> {
        let dir = root.join(name);
        fs::create_dir(&dir)?;
        let report = super::run_challenge(&dir, &corpus, plan, freeze)?;
        fs::write(dir.join("report.json"), serde_json::to_vec_pretty(&report)?)?;
        Ok(report)
    };
    Ok([
        run("staging", &staging, STAGING)?,
        run("retention", &retention, RETENTION)?,
    ])
}

#[test]
fn a_stable_prediction_can_be_correct_twice_or_miss_a_change() -> Result<()> {
    let dir = tempdir()?;
    let [staging, retention] = exercise(dir.path())?;
    let fixtures = proposals()?;
    for (report, pair, stable) in [
        (staging, fixtures.staging, false),
        (retention, fixtures.retention, true),
    ] {
        assert_eq!(report["plan"]["split"], "development");
        assert_eq!(report["holdout_probes"], json!([]));
        let groups = report["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 3);
        for group in groups {
            let deterministic = group["strategy"] == "deterministic";
            assert_eq!(group["counts"]["synthetic_labels"], 2);
            assert_eq!(group["counts"]["human_labels"], 0);
            assert_eq!(
                group["pairs"],
                json!({
                    "labeled": 1, "both_predicted": 1,
                    "same_expected": usize::from(stable),
                    "stable_when_expected": usize::from(stable),
                    "different_expected": usize::from(!stable),
                    "changed_when_expected": 0,
                    "both_correct": usize::from(stable && !deterministic)
                })
            );
        }
        let rows = report["cases"].as_array().unwrap();
        assert_eq!(rows.len(), 6);
        for row in rows {
            let case = pair.iter().find(|case| row["case_id"] == case.id).unwrap();
            assert_eq!(row["family_id"], "f345");
            assert_eq!(row["expected"], serde_json::to_value(case.label.route())?);
            assert_eq!(row["status"], "answered");
            assert_eq!(row["truncated"], false);
            let prediction = if row["strategy"] == "deterministic" {
                "independent_review"
            } else {
                "eligible_within_policy"
            };
            assert_eq!(super::route(row), Some(prediction));
        }
    }
    Ok(())
}

#[test]
fn an_empty_log_cannot_earn_credit_for_stability() -> Result<()> {
    let dir = tempdir()?;
    let (corpus, [_, retention]) = challenge()?;
    super::run_challenge(dir.path(), &corpus, &retention, RETENTION)?;
    let cases = dir.path().join("corpus.json");
    let plan = dir.path().join("plan.json");
    let log = dir.path().join("observations.jsonl");
    let before = fs::read(&log)?;
    assert!(super::run("replay", &cases, &plan, &log, Some(STAGING)).is_err());
    assert_eq!(fs::read(&log)?, before);

    let empty = dir.path().join("empty.jsonl");
    fs::write(&empty, [])?;
    let report = super::run("replay", &cases, &plan, &empty, Some(RETENTION))?;
    let rows = report["cases"].as_array().unwrap();
    assert_eq!(rows.len(), 6);
    assert!(
        rows.iter()
            .all(|row| row["status"].is_null() && row["assessment"].is_null())
    );
    let groups = report["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 3);
    for group in groups {
        let pairs = &group["pairs"];
        assert_eq!(pairs["labeled"], 1);
        assert_eq!(pairs["both_predicted"], 0);
        assert_eq!(pairs["stable_when_expected"], 0);
        assert_eq!(pairs["both_correct"], 0);
    }
    Ok(())
}

#[test]
fn mixed_selections_and_swapped_receipts_stop_before_scoring() -> Result<()> {
    let (corpus, [staging, retention]) = challenge()?;
    let mut mixed = staging.clone();
    mixed.cases[1] = retention.cases[1].clone();
    let mut pooled = staging.clone();
    pooled.cases.extend(retention.cases.clone());
    for (plan, receipt) in [
        (&mixed, STAGING),
        (&pooled, STAGING),
        (&staging, RETENTION),
        (&retention, STAGING),
    ] {
        let dir = tempdir()?;
        let error = super::run_challenge(dir.path(), &corpus, plan, receipt).unwrap_err();
        assert_eq!(error.to_string(), "unexpected challenge freeze");
        assert!(!dir.path().join("observations.jsonl").exists());
    }
    let mut split = corpus.manifest().clone();
    split.entries.last_mut().unwrap().split = Split::Holdout;
    let cases = corpus.entries().map(|(case, _)| case.clone()).collect();
    assert!(Corpus::new(split, cases).is_err());
    Ok(())
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(8))]
    #[test]
    fn both_plans_bind_the_entire_corpus(index in 0..4usize, suffix in "[a-z ]{1,12}") {
        let (corpus, [staging, retention]) = challenge().unwrap();
        let mut cases: Vec<_> = corpus.entries().map(|(case, _)| case.clone()).collect();
        let changed = cases.len() - 4 + index;
        let event = if index < 2 { 1 } else { 3 };
        cases[changed].input.evidence[event].text.push_str(&suffix);
        let mut manifest = corpus.manifest().clone();
        proptest::prop_assert!(Corpus::new(manifest.clone(), cases.clone()).is_err());
        manifest.entries[changed].input_hash = cases[changed].input.fingerprint().unwrap();
        let updated = Corpus::new(manifest, cases).unwrap();
        proptest::prop_assert_ne!(staging.freeze(&updated).unwrap().to_hex(), STAGING);
        proptest::prop_assert_ne!(retention.freeze(&updated).unwrap().to_hex(), RETENTION);
    }
}

#[test]
#[ignore = "write the two synthetic ui-test comparisons on demand"]
fn write_challenge() -> Result<()> {
    if let Some(path) = env::var_os("VERONA_UI_TEST_DIR") {
        let root = Path::new(&path);
        fs::create_dir(root)?;
        exercise(root)?;
    }
    Ok(())
}
