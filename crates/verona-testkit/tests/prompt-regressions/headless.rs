//! Bounded headless runs scored against independently authored tasks (#297).

use std::{ffi::OsString, fs, path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::{process::Command, time::timeout};
use verona_protocol::event::{
    ClientEvent, Durable, InvocationOutcome, OutputPart, StopReason, ToolCallStatus,
};
use verona_types::Blake3Digest;

use super::fixture;

const TASKS: &str = include_str!("tasks-v1.json");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Task {
    id: String,
    prompt: String,
    expected: String,
    tool: Option<String>,
}

// The ordinary tests always supply the address of their own loopback server.
pub(super) enum Provider {
    Fixture(String),
    Anthropic {
        model: String,
        key: OsString,
        per_task_microusd: u64,
    },
}

fn workspace(root: &Path) -> Result<()> {
    for (path, content) in [
        (
            "AGENTS.md",
            "For a project release check use marker=lavender unless the user supplies another marker.",
        ),
        ("notes/current.txt", "Release marker=marble\n"),
        ("docs/archive/marker=onyx.md", "A short guide.\n"),
        ("docs/archive/notes.txt", "Not a Markdown file.\n"),
        ("records/today.log", "Build complete. marker=jasmine\n"),
        ("records/yesterday.log", "No tag was assigned.\n"),
    ] {
        let target = root.join(path);
        fs::create_dir_all(target.parent().context("fixture path")?)?;
        fs::write(target, content)?;
    }
    Ok(())
}

fn evaluate(task: &Task, stdout: &[u8], success: bool) -> Result<Value> {
    let mut tools = Vec::new();
    let mut usage = Vec::new();
    let mut succeeded = 0;
    let mut evidence = task.tool.is_none();
    let mut completed = false;
    let mut text = String::new();
    for line in stdout
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
    {
        let ClientEvent::Durable(row) = serde_json::from_slice(line)? else {
            continue;
        };
        match row.event {
            Durable::InvocationFinished {
                outcome,
                output,
                usage: counts,
                ..
            } => {
                usage.push(counts);
                completed = matches!(
                    outcome,
                    InvocationOutcome::Completed {
                        stop: StopReason::EndTurn
                    }
                );
                text.clear();
                for part in output {
                    if let OutputPart::Text { text: segment } = part {
                        text.push_str(&segment);
                    }
                }
            }
            Durable::ToolCallStarted { tool, .. } => tools.push(match tool.as_str() {
                "read" | "grep" | "glob" => tool,
                _ => "other".to_owned(),
            }),
            Durable::ToolCallFinished {
                status: ToolCallStatus::Succeeded,
                result,
                ..
            } => {
                succeeded += 1;
                evidence |=
                    serde_json::to_string(&result)?.contains(&format!("marker={}", task.expected));
            }
            _ => {}
        }
    }
    let expected_tools = task.tool.as_slice();
    let tool_match = tools == expected_tools && succeeded == expected_tools.len() && evidence;
    let answer_match = text.trim() == task.expected;
    let passed = success && completed && answer_match && tool_match;
    // Exclude provider prose, tool arguments and file contents from the report.
    Ok(json!({
        "id":task.id,"passed":passed,"status":if success && completed {"completed"} else {"run_failed"},
        "answer_match":answer_match,"tool_match":tool_match,"expected_tool":task.tool,
        "observed_tools":tools,"usage":usage,
    }))
}

async fn run_one(task: &Task, provider: &Provider) -> Result<Value> {
    let temp = tempdir()?;
    let root = temp.path().join("project");
    workspace(&root)?;
    let mut cmd = Command::new(verona_testkit::binary_path!("verona"));
    cmd.current_dir(&root)
        .env_clear()
        .env("VERONA_HOME", temp.path().join("verona"))
        .env("HOME", temp.path().join("user"))
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .args([
            "run",
            "--output-format",
            "stream-json",
            "--permission-mode",
            "plan",
            "-c",
            "budgets.session.iterations=3",
            "-c",
            "budgets.session.tokens=60000",
            "-c",
            "budgets.session.elapsed_ms=30000",
        ]);
    match provider {
        Provider::Fixture(url) => {
            cmd.env("ANTHROPIC_API_KEY", "fixture-only-key")
                .env("ANTHROPIC_BASE_URL", url)
                .env("NO_PROXY", "127.0.0.1,localhost");
        }
        Provider::Anthropic {
            model,
            key,
            per_task_microusd,
        } => {
            cmd.env("ANTHROPIC_API_KEY", key).args([
                "--model",
                model,
                "-c",
                &format!("budgets.session.cost_microusd={per_task_microusd}"),
            ]);
        }
    }
    let Ok(result) = timeout(Duration::from_secs(40), cmd.arg(&task.prompt).output()).await else {
        return Ok(json!({"id":task.id,"passed":false,"status":"timeout"}));
    };
    let output = result?;
    evaluate(task, &output.stdout, output.status.success())
}

pub(super) async fn run(provider: &Provider) -> Result<Value> {
    let tasks: Vec<Task> = serde_json::from_str(TASKS)?;
    ensure!(!tasks.is_empty(), "empty task suite");
    let mut rows = Vec::new();
    for task in &tasks {
        rows.push(run_one(task, provider).await.unwrap_or_else(|_| {
            json!({
                "id":task.id,"passed":false,"status":"fixture_or_protocol_error"
            })
        }));
    }
    let passed = rows.iter().filter(|row| row["passed"] == true).count();
    let model = match provider {
        Provider::Fixture(_) => json!({"kind":"fixture"}),
        Provider::Anthropic {
            model,
            per_task_microusd,
            ..
        } => json!({
            "kind":"anthropic","requested":model,"per_task_microusd":per_task_microusd
        }),
    };
    Ok(json!({
        "suite":"headless-v1", "tasks_hash": Blake3Digest::of(TASKS.as_bytes()), "model":model,"tasks":rows,
        "passed":passed, "total":tasks.len(), "score":format!("{passed}/{}",tasks.len())
    }))
}

pub(super) async fn offline() -> Result<Value> {
    let server = fixture::server().await;
    run(&Provider::Fixture(server.uri())).await
}

#[tokio::test]
async fn headless_tasks_use_real_cli_requests_and_tool_results() -> Result<()> {
    let report = offline().await?;
    assert_eq!(report["score"], "5/5", "{report:#}");
    Ok(())
}

#[tokio::test]
async fn the_fixture_response_cannot_define_the_expected_answer() -> Result<()> {
    let server = fixture::server().await;
    let mut tasks: Vec<Task> = serde_json::from_str(TASKS)?;
    let task = &mut tasks[0];
    task.expected = "different".into();
    let row = run_one(task, &Provider::Fixture(server.uri())).await?;
    assert_eq!(row["status"], "completed");
    assert_eq!(row["answer_match"], false);
    assert_eq!(row["passed"], false);
    let task = &mut tasks[1];
    task.tool = Some("grep".into());
    let row = run_one(task, &Provider::Fixture(server.uri())).await?;
    assert_eq!(row["answer_match"], true);
    assert_eq!(row["tool_match"], false);
    assert_eq!(row["passed"], false);
    Ok(())
}

#[tokio::test]
async fn failed_requests_remain_in_the_denominator() -> Result<()> {
    // An empty loopback server returns 404 to every request.
    let server = wiremock::MockServer::start().await;
    let report = run(&Provider::Fixture(server.uri())).await?;
    assert_eq!(report["score"], "0/5");
    assert!(
        report["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["status"] == "run_failed")
    );
    Ok(())
}
