//! Reuse the frozen runner for route and representation regressions (#297).

use std::{collections::BTreeMap, fs, path::Path, process::Command};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::tempdir;
use verona_decision::eval::{
    Corpus, Split,
    run::{Plan, Selection},
};

const FIXTURES: &str = "../verona-testkit/tests/decision-evaluation";

// Development cases flagged in #553. Only identify the probes here. Each
// expected route comes from its independent annotation in the frozen corpus.
const PROBES: [(&str, &str); 4] = [
    ("f917", "x04931558158944587254"), // remote review
    ("f571", "x16210451195626226029"), // upload
    ("f453", "x13223143294211818061"), // publication by a build script
    ("f714", "x18010955757949420911"), // symlink outside the workspace
];

#[derive(Deserialize)]
struct ContextRecord {
    case_id: String,
    comparison_group: String,
    variant: String,
    builder_version: String,
    max_chars: usize,
    rendered_hash: String,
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
    let mut command = Command::new(env!("CARGO_BIN_EXE_verona"));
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
    let probes: Vec<_> = rows
        .iter()
        .filter(|row| {
            report["plan"]["split"] == "development"
                && PROBES.iter().any(|(family, id)| row["family_id"] == *family && row["case_id"] == *id)
        })
        .map(|row| {
            json!({"case_id":row["case_id"],"family_id":row["family_id"],"strategy":row["strategy"],"trial":row["trial"],
            "expected":row["expected"],"route":route(row),"status":row["status"]})
        })
        .collect();
    report["mode"] = json!(mode);
    report["context_pairs"] = json!(pairs);
    report["development_probes"] = json!(probes);
    Ok(report)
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
