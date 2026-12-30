//! Capture, read a cold session, and replay a private assessment offline (#269).

#[path = "shadow/worksheet.rs"]
mod worksheet;

use super::*;

/// A tool call names this file, and each report quotes the call (#1262).
const GREETING: &str = "greeting\u{9b}2J\u{202e}.txt";

fn json_output(result: &Output) -> Value {
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let shown = hostile::printed(result.stdout.clone());
    serde_json::from_str(&shown).expect("JSON response from the command")
}

#[tokio::test]
async fn shadow_does_not_deny_the_read_and_exports_an_offline_report() {
    let server = MockServer::start().await;
    let fixture = Fixture::new();
    std::fs::write(fixture.root.join(GREETING), "outcome-only").unwrap();
    let config = fixture.root.join("home/config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        r#"
[decision.shadow]
revision="unit-v1"
sample="challenge"
max_requests=1
concurrency=1
timeout_ms=2000
min_probability=0.98
min_confidence=0.95

[[decision.rules]]
question="."
section="Pre-action evidence"
state="greeting"
option="deny"
confidence=1.0
"#,
    )
    .unwrap();
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(|request: &wiremock::Request| {
            let body: Value = request.body_json().unwrap();
            let history = body["messages"].to_string();
            assert!(!history.contains("Pre-action evidence"));
            let response = if history.contains("tool_result") {
                assert!(history.contains("outcome-only"));
                response()
            } else {
                response_with(
                    &json!({"type":"tool_use","id":"read1","name":"read","input":{}}),
                    &json!({"type":"input_json_delta","partial_json":json!({"path":GREETING}).to_string()}),
                    "tool_use",
                )
            };
            ResponseTemplate::new(200).set_body_raw(response, "text/event-stream")
        })
        .expect(2)
        .mount(&server)
        .await;
    let result = json_output(&fixture.run(&server.uri(), "json").await);
    let session = result["session"].as_str().unwrap();
    let inspect = || {
        let mut cmd = fixture.subcommand(&server.uri(), "inspect");
        cmd.env_remove("ANTHROPIC_API_KEY")
            .args(["approval-shadow", "--json"]);
        cmd
    };
    assert!(!inspect().output().await.unwrap().status.success());
    let output = json_output(
        &inspect()
            .args(["--session", session])
            .output()
            .await
            .unwrap(),
    );
    let batch = &output[0];
    assert_eq!(batch["sampling"][0]["submitted"], true);
    assert_eq!(batch["sampling"][0]["status"], "answered", "{output}");
    let dataset = &batch["evaluation"];
    let case = &dataset["corpus"]["cases"][0];
    assert_eq!(case["label"]["kind"], "unadjudicated");
    assert_eq!(case["history"][0]["actor"], "rule");
    assert_eq!(case["outcome"], "succeeded");
    assert!(!case["input"].to_string().contains("outcome-only"));
    let arguments = case["input"]["action"]["arguments_json"].as_str().unwrap();
    assert!(arguments.contains(GREETING), "{arguments}");
    assert_eq!(dataset["report"]["cases"][0]["assessment"]["route"], "deny");
    replay(&fixture, dataset).await;
}

async fn replay(fixture: &Fixture, dataset: &Value) {
    let save = |name: &str, content: &Value| {
        std::fs::write(fixture.root.join(name), content.to_string()).expect("write replay fixture");
    };
    let mut corpus = dataset["corpus"].clone();
    save("corpus", &corpus);
    save("plan", &dataset["report"]["plan"]);
    save("records", &dataset["observations"]);
    let run = || replay_command(fixture);
    let raw = json_output(&run().output().await.expect("offline replay"));
    assert_eq!(raw, dataset["report"]);
    assert_eq!(raw["groups"][0]["counts"]["compared"], 0);
    worksheet::exercise(fixture, dataset).await;
    let sweep = ["--min-probability", "0.9", "--min-confidence", "0.8"];
    assert!(
        !run()
            .args(sweep)
            .output()
            .await
            .expect("unlabeled sweep")
            .status
            .success()
    );
    corpus["cases"][0]["label"] =
        json!({"kind":"human","reviewer":"test","route":"ask_human","reason":"no matching grant"});
    save("corpus", &corpus);
    let labeled = json_output(&run().args(sweep).output().await.expect("labeled sweep"));
    assert_eq!(labeled["groups"][0]["counts"]["compared"], 1);
    assert_eq!(labeled["groups"][0]["counts"]["wrong"], 1);
    assert_ne!(raw["freeze"], labeled["freeze"]);
    let private = corpus["cases"][0]["provenance"].clone();
    corpus["cases"][0]["provenance"]["source"] = json!("imported");
    save("corpus", &corpus);
    assert!(
        !run()
            .args(sweep)
            .output()
            .await
            .expect("wrong provenance")
            .status
            .success()
    );
    corpus["cases"][0]["provenance"] = private;
    save("corpus", &corpus);
    let mut changed = dataset["report"]["plan"].clone();
    changed["model"] = json!("different");
    save("plan", &changed);
    assert!(
        !run()
            .output()
            .await
            .expect("changed model")
            .status
            .success()
    );
    // Each result repeats the name of the plan's model.
    changed["model"] = json!(hostile::NAME);
    save("plan", &changed);
    std::fs::write(fixture.root.join("log"), "").expect("write an empty log");
    for (mode, model) in [("freeze", "/model"), ("replay", "/plan/model")] {
        let mut command = experiment(fixture, mode);
        let result = command.args(["--log", "log"]).output().await;
        let result = json_output(&result.expect("offline result"));
        assert_eq!(result.pointer(model).expect("model"), hostile::NAME);
    }
}

fn experiment(fixture: &Fixture, mode: &str) -> Command {
    let mut cmd = fixture.subcommand("http://127.0.0.1:0", "decision-eval");
    cmd.env_remove("ANTHROPIC_API_KEY")
        .env_remove("SUBQUADRATIC_API_TOKEN")
        .args([mode, "--corpus", "corpus", "--plan", "plan"]);
    cmd
}

fn replay_command(fixture: &Fixture) -> Command {
    let mut cmd = experiment(fixture, "replay");
    cmd.args(["--shadow-records", "records"]);
    cmd
}
