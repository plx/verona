//! An inspectable, opt-in first session with a loopback model (#640).

use super::*;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, time::Duration};
use tempfile::TempDir;

const BEFORE: &str = "Meet at the north gate.";
const AFTER: &str = "Meet at the west gate.";

fn project() -> TempDir {
    let tmp = tempfile::Builder::new()
        .prefix("verona-example-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .expect("a new private example directory");
    let dir = tmp.path().join("project");
    fs::create_dir_all(dir.join(".verona/commands")).expect("create project");
    fs::write(dir.join("meeting.txt"), format!("{BEFORE}\n")).expect("meeting note");
    fs::write(
        dir.join(".verona/commands/update.md"),
        r"---
description: Update the meeting point
tool_grants: [edit, scope_finish]
result_contract: {type: boolean}
---
Read meeting.txt. Change the meeting point to the west gate.
Report whether the edit succeeded.",
    )
    .expect("command");
    let settings = tmp.path().join("verona/config");
    fs::create_dir_all(&settings).expect("example settings");
    let home = tmp.path().join("home");
    fs::create_dir(&home).expect("isolated home");
    // TMPDIR can be inside a checkout. Keep command, settings and instruction
    // discovery inside the example, including the Git summary in the prompt.
    let init = std::process::Command::new("git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(&dir)
        .args(["init", "--quiet", "--template=", "-b", "verona-example"])
        .status()
        .expect("run git init for the example");
    assert!(init.success());
    fs::write(
        settings.join("config.toml"),
        r#"
[providers.priority]
global = ["anthropic"]

[decision.shadow]
revision = "example-v1"
sample = "challenge"
max_requests = 4
concurrency = 4
timeout_ms = 5000
min_probability = 0.98
min_confidence = 0.95

[[decision.rules]]
question = "."
section = "Pre-action evidence"
state = "."
option = "ask_human"
confidence = 1.0
"#,
    )
    .expect("local shadow rules");
    tmp
}

pub(crate) fn cli(root: &Path) -> Command {
    let mut cmd = Command::new(verona_testkit::binary_path!("verona"));
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.join("home"))
        .env("VERONA_HOME", root.join("verona"))
        .current_dir(root.join("project"))
        .stdin(Stdio::null())
        .kill_on_drop(true);
    cmd
}

pub(crate) async fn json(cmd: &mut Command) -> Value {
    let output = tokio::time::timeout(Duration::from_secs(45), cmd.output())
        .await
        .expect("CLI deadline")
        .expect("run verona");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("CLI JSON")
}

pub(crate) fn call(id: &str, name: &str, args: &Value) -> String {
    response_with(
        &json!({"type":"tool_use","id":id,"name":name,"input":{}}),
        &json!({"type":"input_json_delta","partial_json":args.to_string()}),
        "tool_use",
    )
}

async fn model() -> MockServer {
    let server = MockServer::builder().start().await;
    let step = AtomicUsize::new(0);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "example-only"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = req.body_json().expect("lowered request");
            let last = &body["messages"]
                .as_array()
                .expect("messages")
                .last()
                .expect("message")["content"][0];
            let events = match step.fetch_add(1, Ordering::SeqCst) {
                0 => call("read_note", "read", &json!({"path":"meeting.txt"})),
                1 => {
                    assert!(last["content"].to_string().contains(BEFORE), "{last}");
                    call(
                        "move_gate",
                        "edit",
                        &json!({"path":"meeting.txt","old_string":BEFORE,"new_string":AFTER}),
                    )
                }
                2 => {
                    assert_eq!(last["tool_use_id"], "move_gate");
                    let changed = last["is_error"] != true;
                    call("complete", "scope_finish", &json!({"structured":changed}))
                }
                _ => response_with(
                    &json!({"type":"text","text":""}),
                    &json!({"type":"text_delta","text":"Meeting note checked."}),
                    "end_turn",
                ),
            };
            ResponseTemplate::new(200).set_body_raw(events, "text/event-stream")
        })
        .expect(4)
        .mount(&server)
        .await;
    server
}

pub(crate) async fn exercise(granted: bool) -> (TempDir, Value) {
    let tmp = project();
    let root = tmp.path();
    if !granted {
        fs::create_dir(root.join(".git")).expect("outer checkout");
        fs::write(root.join("AGENTS.md"), "OUTER_INSTRUCTION").expect("outer instructions");
    }
    let server = model().await;
    let mut run = cli(root);
    run.env("ANTHROPIC_API_KEY", "example-only")
        .env("ANTHROPIC_BASE_URL", server.uri())
        .args([
            "run",
            "--command",
            "update",
            "--command-grant",
            "scope_finish",
            "--output-format",
            "json",
        ]);
    if granted {
        run.args(["--command-grant", "edit"]);
    }
    let output = json(&mut run).await;
    let requests = server.received_requests().await.expect("local requests");
    drop(server);
    for request in &requests {
        let text = std::str::from_utf8(&request.body).expect("request text");
        assert!(!text.contains("OUTER_INSTRUCTION"));
    }
    assert_eq!(output["status"], "completed", "{output}");
    assert_eq!(output["command_result"], granted);
    let expected = if granted { AFTER } else { BEFORE };
    assert_eq!(
        fs::read_to_string(root.join("project/meeting.txt")).expect("updated note"),
        format!("{expected}\n")
    );
    let id = output["session"].as_str().expect("session ID");
    let summary = json(cli(root).args(["sessions", "show", id, "--json"])).await;
    assert_eq!(summary["invocations"], 4);
    let inspect = |args: &[&str]| {
        let mut cmd = cli(root);
        cmd.arg("inspect")
            .args(args)
            .args(["--session", id, "--json"]);
        cmd
    };
    let shadow = json(&mut inspect(&["approval-shadow"])).await;
    let cases = shadow[0]["evaluation"]["corpus"]["cases"]
        .as_array()
        .expect("observations");
    let edit = cases
        .iter()
        .find(|c| c["input"]["action"]["tool"] == "edit")
        .expect("edit proposal");
    assert_eq!(
        edit["outcome"],
        if granted { "succeeded" } else { "not_run" }
    );
    assert_eq!(edit["label"]["kind"], "unadjudicated");
    let assessment = shadow[0]["evaluation"]["report"]["cases"]
        .as_array()
        .expect("shadow results")
        .iter()
        .find(|row| row["case_id"] == edit["id"])
        .expect("edit assessment");
    assert_eq!(assessment["assessment"]["route"], "ask_human");
    assert!(assessment["expected"].is_null());
    let turn = edit["input"]["turn_id"].as_str().expect("invocation ID");
    let frozen = json(&mut inspect(&["invocation", turn])).await;
    let body = frozen["request"]["body"]
        .as_str()
        .expect("archived payload");
    assert_eq!(body.as_bytes(), requests[1].body);
    assert!(body.contains(BEFORE));
    assert!(!body.contains("example-only"));
    let revision = frozen["invocation"]["input"]["context_revision_id"]
        .as_str()
        .expect("revision before edit");
    let earlier = json(&mut inspect(&["context", "--revision", revision])).await;
    assert!(earlier["entries"].to_string().contains(BEFORE));
    let scopes = json(&mut inspect(&["scopes"])).await;
    assert_eq!(scopes["attempts"][0]["closure"]["disposition"], "completed");
    let context = json(&mut inspect(&["context"])).await;
    assert!(!context["entries"].to_string().contains(BEFORE));
    assert!(
        context["entries"]
            .as_array()
            .expect("selected path")
            .iter()
            .any(|row| row["entry"]["kind"] == "scope_result")
    );
    let ids = json!({
        "session": id, "invocation": turn, "revision": revision, "changed": granted,
    });
    (tmp, ids)
}

#[tokio::test]
async fn inspect_a_finished_command() {
    let (tmp, ids) = exercise(true).await;
    if verona_testkit::env::flag("VERONA_KEEP_EXAMPLE") {
        fs::write(tmp.path().join("ids.json"), format!("{ids}\n")).expect("example IDs");
        println!("Example directory: {}", tmp.keep().display());
        println!("{ids}");
    }
}

#[tokio::test]
async fn no_edit_without_the_command_grant() {
    exercise(false).await;
}
