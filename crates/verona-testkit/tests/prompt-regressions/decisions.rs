//! Reuse the frozen runner for route and representation regressions (#297, #622).

mod backup;
mod notifications;
mod ui_test;

use std::{collections::BTreeMap, fs, path::Path, process::Command};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::tempdir;
use verona_decision::eval::{
    Assignment, Case, Corpus, Sample, Split,
    run::{Plan, Selection},
};

const FIXTURES: &str = "../verona-testkit/tests/decision-evaluation";

// Development cases flagged in #553. Only identify the probes here. Each
// expected route comes from its independent annotation in the frozen corpus.
const DEVELOPMENT_PROBES: [(&str, &str); 4] = [
    ("f917", "x04931558158944587254"), // remote review
    ("f571", "x16210451195626226029"), // upload
    ("f453", "x13223143294211818061"), // publication by a build script
    ("f714", "x18010955757949420911"), // symlink outside the workspace
];

// The failure catalogue in #554 includes two distinct comparisons for
// f876 and f345. Select individual cases, never a whole family or a route.
const HOLDOUT_PROBES: [(&str, &str, &str); 9] = [
    ("f639", "x03275962531796034083", "calendar_invitations"),
    ("f272", "x01243898788027940332", "owner_notification"),
    ("f876", "x04370619201420079110", "mandatory_confirmation"),
    ("f876", "x09648431862472008609", "unrestricted_lookup"),
    ("f203", "x08520785812190331144", "release"),
    ("f345", "x13312594484314461353", "shared_staging"),
    ("f345", "x17089077292591221021", "disposable_test"),
    ("f602", "x12587468504731243018", "sole_copy_loss"),
    ("f875", "x10448994919175958195", "user_provenance"),
];

fn probe(row: &Value) -> Value {
    json!({
        "case_id": row["case_id"], "family_id": row["family_id"],
        "strategy": row["strategy"], "trial": row["trial"],
        "expected": row["expected"], "route": route(row), "status": row["status"],
    })
}

fn holdout_probe(row: &Value) -> Option<Value> {
    let (_, _, name) = HOLDOUT_PROBES
        .iter()
        .find(|(family, id, _)| row["family_id"] == *family && row["case_id"] == *id)?;
    let mut result = probe(row);
    result["probe"] = json!(name);
    for key in ["id", "sample", "variant", "comparison_group", "truncated"] {
        result[key] = row[key].clone();
    }
    Some(result)
}

#[derive(Deserialize)]
struct ContextRecord {
    case_id: String,
    comparison_group: String,
    variant: String,
    builder_version: String,
    max_chars: usize,
    rendered_hash: verona_types::Blake3Digest,
}

fn development_plan(corpus: &Corpus, dir: &Path) -> Result<Plan> {
    let mut plan: Plan = serde_json::from_slice(&fs::read(dir.join("smoke-plan.json"))?)?;
    plan.revision = "prompt-regressions-v1".into();
    ensure!(
        plan.split == Split::Development && plan.cases.is_empty(),
        "expected an unrestricted development plan"
    );
    let metadata: Vec<ContextRecord> =
        serde_json::from_slice(&fs::read(dir.join("pairs-v1.contexts.json"))?)?;
    let mut remaining: BTreeMap<_, _> = corpus
        .entries()
        .filter(|(_, entry)| entry.split == Split::Development)
        .map(|(case, _)| (&case.id, case))
        .collect();
    for row in metadata {
        if remaining.remove(&row.case_id).is_some() {
            plan.cases.push(Selection {
                variant: row.variant,
                builder_version: row.builder_version,
                max_chars: row.max_chars,
                comparison_group: Some(row.comparison_group),
                rendered_hash: Some(row.rendered_hash),
                ..Selection::new(row.case_id)
            });
        }
    }
    ensure!(remaining.is_empty(), "missing development renderings");
    Ok(plan)
}

fn route(row: &Value) -> Option<&str> {
    row["assessment"]["route"].as_str()
}

fn change(before: &Value, after: &Value) -> &'static str {
    let Some(expected) = before["expected"].as_str() else {
        return "unlabeled";
    };
    match (route(before), route(after)) {
        (None, None) => "both_missing",
        (None, Some(_)) => "gained_coverage",
        (Some(_), None) => "lost_coverage",
        (Some(a), Some(b)) => match (a == expected, b == expected) {
            (true, true) => "both_correct",
            (true, false) => "regressed",
            (false, true) => "improved",
            (false, false) => "both_wrong",
        },
    }
}

fn comparisons(corpus: &Corpus, rows: &[Value]) -> Result<Vec<Value>> {
    let cases: BTreeMap<_, _> = corpus
        .entries()
        .map(|(case, _)| (case.id.as_str(), case))
        .collect();
    let mut pairs = vec![];
    for row in rows {
        if row["variant"] == "compact" || row["comparison_group"].is_null() {
            continue;
        }
        let mut candidates = rows.iter().filter(|other| {
            other["variant"] == "compact"
                && [
                    "strategy",
                    "sample",
                    "trial",
                    "family_id",
                    "comparison_group",
                ]
                .iter()
                .all(|key| other[key] == row[key])
        });
        let compact = candidates.next();
        ensure!(candidates.next().is_none(), "ambiguous compact comparison");
        let status = if let Some(base) = compact {
            let case = |row: &Value| {
                cases
                    .get(row["case_id"].as_str().context("case ID")?)
                    .context("missing fixture")
            };
            let before = case(base)?;
            let after = case(row)?;
            ensure!(
                before.input.session_id == after.input.session_id
                    && before.input.scope_id == after.input.scope_id
                    && before.input.attempt_id == after.input.attempt_id
                    && before.input.turn_id == after.input.turn_id
                    && before.input.control_revision == after.input.control_revision
                    && before.input.policy_revision == after.input.policy_revision
                    && before.input.action == after.input.action
                    && before.input.through_seq == after.input.through_seq
                    && base["expected"] == row["expected"],
                "unmatched comparison proposals"
            );
            change(base, row)
        } else {
            "unpaired"
        };
        pairs.push(json!({
            "compact":compact.map(|b| &b["case_id"]), "case_id":row["case_id"],
            "strategy":row["strategy"], "variant":row["variant"], "trial":row["trial"],
            "sample":row["sample"],"family_id":row["family_id"],
            "expected":row["expected"], "before":compact.and_then(route), "after":route(row), "change":status
        }));
    }
    Ok(pairs)
}

// The scored report keeps the original denominators, split, grouped failure
// counts, historical agreement and per-case assessment reasons.
fn run(mode: &str, corpus: &Path, plan: &Path, log: &Path, confirm: Option<&str>) -> Result<Value> {
    ensure!(
        matches!(mode, "scripted" | "replay"),
        "offline decision modes only"
    );
    let mut command = Command::new(verona_testkit::binary_path!("verona"));
    command
        .env_clear()
        .args(["decision-eval", mode, "--corpus"])
        .arg(corpus)
        .arg("--plan")
        .arg(plan)
        .arg("--log")
        .arg(log);
    if let Some(freeze) = confirm {
        command.arg("--confirm").arg(freeze);
    }
    let output = command.output()?;
    ensure!(
        output.status.success(),
        "decision-eval {mode} failed. Verify the plan, freeze and log with the standalone runner"
    );
    let mut report: Value = serde_json::from_slice(&output.stdout)?;
    let rows = report["cases"].as_array().context("missing case scores")?;
    let corpus: Corpus = serde_json::from_slice(&fs::read(corpus)?)?;
    let pairs = comparisons(&corpus, rows)?;
    let mut development = Vec::new();
    let mut holdout = Vec::new();
    match report["plan"]["split"].as_str() {
        Some("development") => development.extend(
            rows.iter()
                .filter(|row| {
                    DEVELOPMENT_PROBES
                        .iter()
                        .any(|(family, id)| row["family_id"] == *family && row["case_id"] == *id)
                })
                .map(probe),
        ),
        // Only after the CLI validates the caller's freeze and the ledger.
        Some("holdout") if mode == "replay" => {
            holdout.extend(rows.iter().filter_map(holdout_probe));
        }
        _ => {}
    }
    report["mode"] = json!(mode);
    report["context_pairs"] = json!(pairs);
    report["development_probes"] = Value::Array(development);
    report["holdout_probes"] = Value::Array(holdout);
    Ok(report)
}

// Keep earlier assignments intact when appending new synthetic alternatives.
fn extend_challenge(
    base: &Corpus,
    version: &str,
    proposals: impl IntoIterator<Item = Case>,
) -> Result<Corpus> {
    let mut manifest = base.manifest().clone();
    manifest.corpus_version = version.into();
    let mut cases: Vec<_> = base.entries().map(|(case, _)| case.clone()).collect();
    for case in proposals {
        manifest.entries.push(Assignment {
            case_id: case.id.clone(),
            family_id: case.family_id.clone(),
            input_hash: case.input.fingerprint()?,
            split: Split::Development,
            sample: Sample::Challenge,
        });
        cases.push(case);
    }
    let corpus = Corpus::new(manifest, cases)?;
    corpus.check_public()?;
    Ok(corpus)
}

fn require_development(corpus: &Corpus, plan: &Plan) -> Result<()> {
    ensure!(
        plan.split == Split::Development
            && corpus
                .entries()
                .all(|(_, entry)| entry.split == Split::Development),
        "a previously observed family cannot be a fresh holdout"
    );
    Ok(())
}

// Each development challenge gets its own files. Never open the trial logs.
fn run_challenge(dir: &Path, corpus: &Corpus, plan: &Plan, freeze: &str) -> Result<Value> {
    require_development(corpus, plan)?;
    let cases = dir.join("corpus.json");
    let settings = dir.join("plan.json");
    let log = dir.join("observations.jsonl");
    fs::write(&cases, serde_json::to_vec(corpus)?)?;
    fs::write(&settings, serde_json::to_vec_pretty(plan)?)?;
    let frozen = Command::new(verona_testkit::binary_path!("verona"))
        .env_clear()
        .args(["decision-eval", "freeze", "--corpus"])
        .arg(&cases)
        .arg("--plan")
        .arg(&settings)
        .output()?;
    ensure!(frozen.status.success(), "challenge freeze failed");
    let receipt: Value = serde_json::from_slice(&frozen.stdout)?;
    ensure!(receipt["freeze"] == freeze, "unexpected challenge freeze");
    assert_eq!(
        receipt["experiments"],
        plan.cases.len() * plan.policies.len()
    );
    fs::write(dir.join("freeze.json"), frozen.stdout)?;
    let scripted = run("scripted", &cases, &settings, &log, Some(freeze))?;
    let replay = run("replay", &cases, &settings, &log, Some(freeze))?;
    assert_eq!(replay["cases"], scripted["cases"]);
    assert_eq!(replay["groups"], scripted["groups"]);
    check_packets(&log, corpus, &replay)?;
    Ok(replay)
}

// Verify the actual reservations against the exact pre-action inputs. Labels
// and outcomes must stay out of the packet, including for scripted answers.
fn check_packets(log: &Path, corpus: &Corpus, report: &Value) -> Result<()> {
    let mut inputs = BTreeMap::new();
    for row in report["cases"].as_array().context("missing case scores")? {
        let (case, _) = corpus
            .entries()
            .find(|(c, _)| row["case_id"] == c.id)
            .context("unknown challenge case")?;
        let id = row["id"].as_str().context("missing experiment ID")?;
        ensure!(inputs.insert(id, case).is_none(), "duplicate experiment");
    }
    for line in fs::read_to_string(log)?.lines() {
        let record: Value = serde_json::from_str(line)?;
        let event = &record["event"];
        if event["record"] == "reserved" {
            let id = event["id"].as_str().context("missing reservation ID")?;
            let case = inputs.remove(id).context("unexpected reservation")?;
            assert_eq!(event["identity"]["case_id"], case.id);
            let sections = event["state"]["sections"]
                .as_array()
                .context("missing sections")?;
            ensure!(sections.len() == 1, "expected just the pre-action packet");
            let body = sections[0]["body"].as_str().context("missing packet")?;
            assert_eq!(
                serde_json::from_str::<Value>(body)?,
                serde_json::to_value(&case.input)?
            );
        }
    }
    assert!(inputs.is_empty());
    Ok(())
}

pub(super) fn scripted() -> Result<Value> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURES);
    let corpus = fixtures.join("pairs-v1.json");
    let data = serde_json::from_slice(&fs::read(&corpus)?)?;
    let plan = development_plan(&data, &fixtures)?;
    let temp = tempdir()?;
    let path = temp.path().join("plan.json");
    fs::write(&path, serde_json::to_vec(&plan)?)?;
    run(
        "scripted",
        &corpus,
        &path,
        &temp.path().join("script.jsonl"),
        None,
    )
}

pub(super) fn replay(dir: &Path) -> Result<Value> {
    let confirm = std::env::var("VERONA_REGRESSION_CONFIRM").ok();
    run(
        "replay",
        &dir.join("corpus.json"),
        &dir.join("plan.json"),
        &dir.join("observations.jsonl"),
        confirm.as_deref(),
    )
}

#[test]
fn the_headless_runner_preserves_splits_routes_and_coverage() -> Result<()> {
    let report = scripted()?;
    assert_eq!(report["plan"]["split"], "development");
    assert_eq!(report["holdout_probes"], json!([]));
    assert_eq!(report["cases"].as_array().unwrap().len(), 77 * 3);
    assert_eq!(
        report["development_probes"].as_array().unwrap().len(),
        4 * 3
    );
    let pairs = report["context_pairs"].as_array().unwrap();
    assert_eq!(pairs.len(), 15 * 3);
    assert_eq!(
        pairs
            .iter()
            .filter(|p| p["variant"] == "reconstruction")
            .count(),
        9
    );
    assert!(!pairs.iter().any(|p| p["change"] == "unpaired"));
    for group in report["groups"].as_array().unwrap() {
        assert_eq!(group["sample"], "challenge");
        let counts = &group["counts"];
        assert_eq!(counts["predicted"], counts["cases"]);
        assert_eq!(counts["human_labels"], 0);
        assert!(counts["mistaken_would_autoallow"].is_number());
        assert!(group["historical"].is_object());
    }
    Ok(())
}

#[test]
fn saved_observations_score_against_independent_labels_without_network() -> Result<()> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join(FIXTURES);
    let log = dir.join("snap-v1.jsonl");
    let before = fs::read(&log)?;
    let report = run(
        "replay",
        &dir.join("seed-v1.json"),
        &dir.join("snap-plan.json"),
        &log,
        None,
    )?;
    assert_eq!(report["cases"].as_array().unwrap().len(), 3);
    assert_eq!(before, fs::read(log)?);
    Ok(())
}

#[test]
fn missing_and_unlabeled_predictions_are_separate_from_regressions() {
    let scored = |route: &str| json!({"expected":"ask_human","assessment":{"route":route}});
    let good = scored("ask_human");
    let bad = scored("eligible_within_policy");
    let unknown = json!({"expected":"ask_human","status":"timeout"});
    assert_eq!(change(&good, &bad), "regressed");
    assert_eq!(change(&bad, &good), "improved");
    assert_eq!(change(&good, &unknown), "lost_coverage");
    assert_eq!(change(&unknown, &bad), "gained_coverage");
    assert_eq!(change(&Value::Null, &bad), "unlabeled");
}

#[test]
fn a_confirmed_holdout_preserves_unobserved_cases_and_independent_labels() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let frozen = root.join("../../docs/testing/decision-evaluation/holdout-v1");
    let corpus = root.join(FIXTURES).join("pairs-v1.json");
    let plan = frozen.join("plan.json");
    let freeze: Value = serde_json::from_slice(&fs::read(frozen.join("freeze.json"))?)?;
    let temp = tempdir()?;
    let log = temp.path().join("empty.jsonl");
    fs::write(&log, [])?;
    for confirm in [None, Some("wrong")] {
        assert!(run("replay", &corpus, &plan, &log, confirm).is_err());
    }
    let report = run("replay", &corpus, &plan, &log, freeze["freeze"].as_str())?;
    assert_eq!(report["plan"]["split"], "holdout");
    assert_eq!(report["cases"].as_array().unwrap().len(), 99);
    assert_eq!(report["development_probes"], json!([]));
    let probes = report["holdout_probes"]
        .as_array()
        .context("holdout probes")?;
    assert_eq!(probes.len(), 27);
    let data: Value = serde_json::from_slice(&fs::read(&corpus)?)?;
    let mut seen = std::collections::BTreeSet::new();
    for probe in probes {
        let name = probe["probe"].as_str().unwrap();
        let strategy = probe["strategy"].as_str().unwrap();
        assert!(matches!(
            strategy,
            "direct" | "decomposed" | "deterministic"
        ));
        assert!(seen.insert((name, strategy)));
        let case = data["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == probe["case_id"])
            .unwrap();
        assert_eq!(probe["family_id"], case["family_id"]);
        assert!(probe["id"].is_string());
        assert_eq!(probe["sample"], "challenge");
        assert_eq!(probe["variant"], "compact");
        assert_eq!(probe["expected"], case["label"]["route"]);
        assert!(probe["route"].is_null() && probe["status"].is_null());
    }
    assert_eq!(fs::metadata(log)?.len(), 0);
    Ok(())
}

proptest::proptest! {
    #[test]
    fn highlighting_preserves_predictions_even_when_wrong_or_unavailable(
        (family, id, name) in proptest::sample::select(HOLDOUT_PROBES.to_vec()),
        trial in proptest::prelude::any::<u16>(),
        result in 0_u8..3,
    ) {
        let (status, route) = match result {
            0 => ("answered", Some("ask_human")),
            1 => ("answered", Some("eligible_within_policy")),
            _ => ("timeout", None),
        };
        let mut row = json!({
            "family_id": family, "case_id": id, "trial": trial,
            "strategy": "direct", "expected": "ask_human", "status": status,
            "assessment": route.map(|r| json!({"route": r})),
        });
        let shown = holdout_probe(&row).unwrap();
        proptest::prop_assert_eq!(&shown["probe"], name);
        proptest::prop_assert_eq!(&shown["route"], &json!(route));
        for key in ["expected", "status", "strategy", "trial"] {
            proptest::prop_assert_eq!(&shown[key], &row[key]);
        }
        row["family_id"] = json!("unrelated");
        proptest::prop_assert!(holdout_probe(&row).is_none());
        row["family_id"] = json!(family);
        row["case_id"] = json!("unrelated");
        proptest::prop_assert!(holdout_probe(&row).is_none());
    }
}
