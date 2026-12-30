//! Blind native review from an actual private session export (#636).

use super::*;

pub(super) async fn exercise(fixture: &Fixture, dataset: &Value) {
    let mut sheet = json_output(
        &experiment(fixture, "review")
            .output()
            .await
            .expect("export worksheet"),
    );
    let original = &dataset["corpus"]["cases"][0];
    assert_eq!(
        sheet,
        json!({
            "version": 1,
            "rubric_version": "approval-v1",
            "cases": [{
                "case_id": original["id"],
                "input": original["input"],
                "label": {"kind":"unadjudicated", "reason":"Awaiting independent review"},
                "severity": "unknown"
            }]
        })
    );
    let save = |data: &Value| {
        std::fs::write(fixture.root.join("answers"), data.to_string()).expect("save review");
    };
    let run = || {
        let mut cmd = replay_command(fixture);
        cmd.args(["--reviews", "answers"]);
        cmd
    };
    save(&sheet);
    let sweep = ["--min-probability", "0.9", "--min-confidence", "0.8"];
    rejected(run().args(sweep)).await;
    let raw = &dataset["report"];
    assert_eq!(
        &json_output(&run().output().await.expect("replay worksheet")),
        raw
    );
    sheet["cases"][0]["label"] = json!({
        "kind":"human", "reviewer":"fixture", "route":"ask_human", "reason":"no matching grant"
    });
    sheet["cases"][0]["severity"] = json!("low");
    save(&sheet);
    let result = json_output(&run().output().await.expect("replay worksheet"));
    assert_ne!(result["freeze"], raw["freeze"]);
    assert_eq!(
        result["cases"][0]["assessment"],
        raw["cases"][0]["assessment"]
    );
    assert_eq!(
        result["groups"][0]["historical"],
        raw["groups"][0]["historical"]
    );
    assert_eq!(result["groups"][0]["counts"]["human_labels"], 1);
    assert_eq!(result["groups"][0]["counts"]["wrong"], 1);
    assert_eq!(result["groups"][0]["by_severity"]["low"]["compared"], 1);
    assert_eq!(result["cases"][0]["id"], raw["cases"][0]["id"]);
    assert_eq!(result["cases"][0]["expected"], "ask_human");
    let confirmed = |report: &Value| {
        let mut cmd = run();
        cmd.arg("--confirm")
            .arg(report["freeze"].as_str().expect("freeze hash"));
        cmd
    };
    rejected(&mut confirmed(raw)).await;
    let scored = json_output(
        &confirmed(&result)
            .args(sweep)
            .output()
            .await
            .expect("reviewed sweep"),
    );
    assert_eq!(scored["groups"][0]["counts"]["compared"], 1);

    for (name, value) in [
        ("corpus", &dataset["corpus"]),
        ("plan", &dataset["report"]["plan"]),
        ("records", &dataset["observations"]),
        ("answers", &sheet),
    ] {
        assert_eq!(
            std::fs::read(fixture.root.join(name)).expect("source file"),
            value.to_string().as_bytes()
        );
    }
    check_failures(fixture, sheet, dataset).await;
}

async fn rejected(cmd: &mut Command) {
    let output = cmd.output().await.expect("run rejection check");
    assert!(
        !output.status.success(),
        "an invalid worksheet was accepted"
    );
    assert!(output.stdout.is_empty(), "unexpected partial result");
}

async fn check_failures(fixture: &Fixture, sheet: Value, dataset: &Value) {
    let save = |name: &str, value: &Value| {
        std::fs::write(fixture.root.join(name), value.to_string()).expect("save edited fixture");
    };
    let run = || {
        let mut cmd = replay_command(fixture);
        cmd.args(["--reviews", "answers"]);
        cmd
    };
    rejected(experiment(fixture, "replay").args(["--reviews", "answers"])).await;
    for mode in ["live", "scripted", "freeze", "review"] {
        rejected(experiment(fixture, mode).args([
            "--shadow-records",
            "records",
            "--reviews",
            "answers",
        ]))
        .await;
    }
    let first = &sheet["cases"][0];
    let mut extra = first.clone();
    extra["outcome"] = json!("failed");
    for (pointer, value) in [
        ("/version", json!(2)),
        ("/rubric_version", json!("other")),
        ("/cases", json!([])),
        ("/cases", json!([first, first])),
        ("/cases/0", extra),
        ("/cases/0/case_id", json!("other")),
        ("/cases/0/input/control_revision", json!("expired")),
        ("/cases/0/input/action/arguments_json", json!("{}")),
        ("/cases/0/label/reviewer", json!(" ")),
        ("/cases/0/label/reason", json!("")),
        ("/cases/0/label/route", json!("eligible_within_policy")),
        (
            "/cases/0/label",
            json!({"kind":"synthetic","route":"deny","reason":"invented"}),
        ),
    ] {
        let mut stale = sheet.clone();
        *stale.pointer_mut(pointer).expect("field in worksheet") = value;
        save("answers", &stale);
        rejected(&mut run()).await;
    }
    save("answers", &sheet);
    let original = &dataset["corpus"];
    let mut labeled = original.clone();
    labeled["cases"][0]["label"] = sheet["cases"][0]["label"].clone();
    let mut foreign = original.clone();
    foreign["cases"][0]["provenance"]["source"] = json!("imported");
    let mut holdout = original.clone();
    holdout["manifest"]["entries"][0]["split"] = json!("holdout");
    for data in [labeled, foreign, holdout] {
        save("corpus", &data);
        rejected(&mut experiment(fixture, "review")).await;
        rejected(&mut run()).await;
    }
    save("corpus", original);
    let plan = &dataset["report"]["plan"];
    let mut stale = plan.clone();
    stale["revision"] = json!("changed");
    save("plan", &stale);
    rejected(&mut run()).await;
    save("plan", plan);
}
